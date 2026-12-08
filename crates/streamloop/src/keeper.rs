//! `streamloop.exe keeper`: runs the control process and starts it again after it exits, as `START.bat` did, in a
//! process of its own with no console. After a crash it puts back an update that was not confirmed yet. Once an update
//! is confirmed it hands the running control process over to a keeper started from the new exe, since a landing
//! renamed its own exe to `streamloop.exe.old`.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use streamloop_common::instance::{self, NamedMutex};
use streamloop_common::keeper_record::{KeeperAction, KeeperRecord, LastExit};
use streamloop_common::paths::{install_root, Layout};
use streamloop_common::update_files::{self, Fs, LandedRecord, RealFs};
use streamloop_common::version::VERSION;
use streamloop_common::{procs, start_bat, time};

use crate::process_watch;

const USAGE: &str = "Usage: streamloop.exe keeper [--root DIR] [--adopt PID | --after PID]";
const EXIT_USAGE: i32 = 64;
const EXIT_FAILED: i32 = 1;
const EXIT_PORT_TAKEN: i32 = 2;
/// The wait before every restart, as `START.bat`'s.
const RESTART_AFTER: Duration = Duration::from_secs(10);
const LOG_PREFIX: &str = "keeper-";
const LOG_DAYS: u64 = 7;
/// While a hand-over is pending, how often the keeper looks whether it is due.
const HANDOVER_CHECK_EVERY: Duration = Duration::from_secs(2);
/// How long the new keeper has to report that it holds the control process.
const REPORT_WITHIN: Duration = Duration::from_secs(10);
const REPORT_CHECK_EVERY: Duration = Duration::from_millis(250);
/// The wait after a hand-over that did not finish. A keeper left on `streamloop.exe.old` makes every later landing
/// fail, so it cannot wait for the next update's confirmation to try again.
const HANDOVER_RETRY_AFTER: Duration = Duration::from_secs(600);
/// How long a new keeper waits for the old one to let go of the install's mutex: longer than the old keeper's wait for
/// the report plus its exit.
const MUTEX_WAIT: Duration = Duration::from_secs(30);
const MUTEX_CHECK_EVERY: Duration = Duration::from_millis(250);

#[derive(Debug, PartialEq, Eq)]
pub struct KeeperArgs {
    pub root: Option<PathBuf>,
    pub adopt: Option<u32>,
    pub after: Option<u32>,
}

/// `--root DIR` and one of `--adopt PID` or `--after PID`, in any order; anything else is the usage line.
pub fn parse_keeper(args: &[String]) -> Result<KeeperArgs, String> {
    let mut parsed = KeeperArgs { root: None, adopt: None, after: None };
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let mut value = || rest.next().ok_or_else(|| USAGE.to_string());
        let pid = |v: &String| v.parse::<u32>().ok().filter(|&p| p != 0).ok_or_else(|| USAGE.to_string());
        match flag.as_str() {
            "--root" => parsed.root = Some(PathBuf::from(value()?)),
            "--adopt" => parsed.adopt = Some(pid(value()?)?),
            "--after" => parsed.after = Some(pid(value()?)?),
            _ => return Err(USAGE.into()),
        }
    }
    if parsed.adopt.is_some() && parsed.after.is_some() {
        return Err(USAGE.into());
    }
    Ok(parsed)
}

/// `STREAMLOOP_START` for the control process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartWord {
    First,
    Restart,
    Rollback,
}

impl StartWord {
    pub fn as_str(self) -> &'static str {
        match self {
            StartWord::First => "first",
            StartWord::Restart => "restart",
            StartWord::Rollback => "rollback",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    End(KeeperAction),
    Restart { check_rollback: bool },
}

/// `START.bat`'s exit-code rules: 0 ends the keeper, 2 (another StreamLoop holds the port) ends it too, 75 (a landed
/// update, a rollback) restarts with no rollback check, and anything else is a crash.
pub fn after_exit(code: Option<i32>) -> Next {
    match code {
        Some(0) => Next::End(KeeperAction::Ended),
        Some(2) => Next::End(KeeperAction::PortTaken),
        Some(75) => Next::Restart { check_rollback: false },
        _ => Next::Restart { check_rollback: true },
    }
}

pub trait ControlStarter {
    fn start(&self, word: StartWord) -> io::Result<Box<dyn Running>>;
}

/// A control process the keeper waits on.
pub trait Running: Send {
    fn pid(&self) -> u32;
    /// Blocks until the process exits; `None` when its exit code cannot be read.
    fn wait(&mut self) -> Option<i32>;
    /// Waits at most `timeout`: `None` while the process still runs, else what `wait` gives.
    fn wait_for(&mut self, timeout: Duration) -> Option<Option<i32>>;
}

/// Starts the keeper that takes the control process over after an update.
pub trait SuccessorStarter {
    fn start(&self, control_pid: u32) -> io::Result<Box<dyn Successor>>;
}

/// A keeper the hand-over started.
pub trait Successor {
    fn pid(&self) -> u32;
    /// Ends it if it still runs, and waits until it has.
    fn end(&mut self);
}

/// What the loop works with, so tests can answer instead of the disk, the clock, the control process and the keeper a
/// hand-over starts.
pub struct Keeper<'a> {
    pub layout: &'a Layout,
    pub starter: &'a dyn ControlStarter,
    pub successor: &'a dyn SuccessorStarter,
    pub fs: &'a dyn Fs,
    pub sleep: &'a dyn Fn(Duration),
    pub now: &'a dyn Fn() -> SystemTime,
}

/// How the keeper came to run.
pub enum Entry {
    /// Plain `keeper`: stands down beside a running `START.bat`, else starts the control process with `first`.
    Fresh,
    /// `--after PID`: waits for that control process to end, then starts one with `restart`. `None` when it has ended
    /// already or the PID names another program now. It skips the `START.bat` check, since it takes over from the
    /// `START.bat` that ran that control process.
    After(Option<Box<dyn Running>>),
    /// `--adopt PID`: the control process an old keeper hands over after an update.
    Adopt(Box<dyn Running>),
}

/// 0 once the control process ended on purpose, another keeper runs the install or this keeper handed it over, 2 when
/// another StreamLoop holds the port, 1 with no install root or when the process `--adopt` names cannot be opened, 64
/// for bad arguments.
pub fn keeper_main(args: Vec<String>) -> i32 {
    let parsed = match parse_keeper(&args) {
        Ok(parsed) => parsed,
        Err(usage) => {
            eprintln!("{usage}");
            return EXIT_USAGE;
        }
    };
    let exe_dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)).unwrap_or_default();
    let env_root = std::env::var_os("STREAMLOOP_ROOT").filter(|v| !v.is_empty()).map(PathBuf::from);
    let root = match install_root(parsed.root.as_deref(), &exe_dir, env_root.as_deref()) {
        Ok(root) => root,
        Err(why) => {
            eprintln!("{why}");
            return EXIT_FAILED;
        }
    };
    // The app hashes this same full path into the install's lock names.
    let dir = crate::ui_mode::full_path(root.dir);
    let layout = Layout::new(&dir);
    let starter = ControlExe { exe: layout.exe.clone(), dev_root: dev_root(&dir, root.from_exe, &exe_dir) };
    let successor = NewExeKeeper { exe: layout.exe.clone(), root: dir.clone() };
    let keeper = Keeper {
        layout: &layout,
        starter: &starter,
        successor: &successor,
        fs: &RealFs,
        sleep: &std::thread::sleep,
        now: &SystemTime::now,
    };
    let entry = match (parsed.adopt, parsed.after) {
        (Some(pid), _) => match process_watch::open_process(pid, &layout.exe) {
            Ok(control) => Entry::Adopt(Box::new(control)),
            Err(e) => {
                log(&keeper, &format!("Could not take over StreamLoop (process {pid}): {e}."));
                return EXIT_FAILED;
            }
        },
        (None, Some(pid)) => Entry::After(process_watch::open_process(pid, &layout.exe).ok().map(|p| Box::new(p) as Box<dyn Running>)),
        (None, None) => Entry::Fresh,
    };
    keep(&keeper, entry, &start_bat::running)
}

/// The root to pass the control process as `--root`, which puts it in dev mode: one that did not come from this exe's
/// own folder. `detach keeper` and the hand-over name the install's own folder with `--root`, which is the install.
pub fn dev_root(dir: &Path, from_exe: bool, exe_dir: &Path) -> Option<PathBuf> {
    let own_install = from_exe || (streamloop_control::autostart_store::same_path(dir, exe_dir) && dir.join("app").is_dir());
    (!own_install).then(|| dir.to_path_buf())
}

/// One keeper per install: a second one exits 0 at once and leaves the record alone. Beside a running `START.bat` a
/// fresh keeper records that it stood down and exits 0. Otherwise it runs the loop; an adopting keeper first waits for
/// the old one to let go of the install (see `adopt`).
pub fn keep(k: &Keeper<'_>, entry: Entry, start_bat_running: &dyn Fn(&Path) -> bool) -> i32 {
    let mutex = instance::names(Some(&k.layout.root)).keeper;
    let previous = match entry {
        Entry::Adopt(control) => return adopt(k, &mutex, control),
        Entry::After(previous) => Some(previous),
        Entry::Fresh => None,
    };
    let Some(_held) = NamedMutex::take(&mutex) else {
        return 0;
    };
    match previous {
        Some(previous) => {
            if let Some(mut previous) = previous {
                log(k, &format!("Waiting for StreamLoop (process {}) to close before starting it again.", previous.pid()));
                previous.wait();
            }
            run_from(k, Run::Start(StartWord::Restart))
        }
        None if start_bat_running(&k.layout.root) => {
            save(k, &KeeperRecord { stood_down_for_start_bat: true, ..fresh_record() });
            log(k, "START.bat is already running StreamLoop from this folder, so it was not started a second time.");
            0
        }
        None => run_loop(k),
    }
}

/// The keeper a hand-over started: its record is the report the old keeper waits for, then it waits up to 30 s for the
/// install's mutex. It waits on the control process only once it holds the mutex, so one keeper at a time acts on its
/// exit; its handle keeps the exit code of a control process that exits meanwhile.
fn adopt(k: &Keeper<'_>, mutex: &str, control: Box<dyn Running>) -> i32 {
    save(k, &KeeperRecord { control_pid: Some(control.pid()), holds_control: true, ..fresh_record() });
    let mut waited = Duration::ZERO;
    loop {
        if let Some(_held) = NamedMutex::take(mutex) {
            return run_from(k, Run::Adopt(control));
        }
        if waited >= MUTEX_WAIT {
            log(k, "The previous keeper did not stop within 30 seconds, so this one stops and leaves StreamLoop to it.");
            return 0;
        }
        (k.sleep)(MUTEX_CHECK_EVERY);
        waited += MUTEX_CHECK_EVERY;
    }
}

/// Whether to hand the control process over to a keeper started from `ROOT\streamloop.exe` as it is now: a hand-over is
/// pending (from an exit 75 until one succeeds), `_update\landed` is gone, so the update is confirmed or rolled back,
/// and the control process still runs.
pub fn handover_due(landed_exists: bool, control_running: bool, restarted_after_75: bool) -> bool {
    restarted_after_75 && !landed_exists && control_running
}

/// Starts the control process, waits for it and starts it again, until it ends on purpose: 0 then, or 2 when another
/// StreamLoop holds the port. 0 also once it handed the control process over to a new keeper.
pub fn run_loop(k: &Keeper<'_>) -> i32 {
    run_from(k, Run::Start(StartWord::First))
}

/// A run of the loop: a control process to start, or the one an old keeper handed over.
enum Run {
    Start(StartWord),
    Adopt(Box<dyn Running>),
}

fn run_from(k: &Keeper<'_>, first: Run) -> i32 {
    let mut record = fresh_record();
    let mut handover = Handover::default();
    let mut run = first;
    loop {
        let control = match run {
            Run::Adopt(control) => Ok((control, None)),
            Run::Start(word) => {
                if update_files::restore_cut_off_exe(k.fs, k.layout) {
                    log(k, "[RECOVER] An update was cut off before it finished, so the previous version is back.");
                }
                k.starter.start(word).map(|control| (control, Some(word)))
            }
        };
        let code = match control {
            Ok((mut control, word)) => {
                let pid = control.pid();
                record.control_pid = Some(pid);
                record.holds_control = true;
                save(k, &record);
                log(k, &word.map_or_else(|| format!("Took over StreamLoop (process {pid}) from the previous keeper."), |word| started_line(word, pid)));
                let code = match watch(k, &mut *control, &record, &mut handover) {
                    Outcome::HandedOver => return 0,
                    Outcome::Exited(code) => code,
                };
                log(k, &exit_line(code));
                code
            }
            Err(e) => {
                log(k, &format!("StreamLoop could not be started ({e})."));
                None
            }
        };
        if code == Some(75) {
            handover = Handover { pending: true, next_try: None };
        }
        record.control_pid = None;
        record.holds_control = false;
        let action = match after_exit(code) {
            Next::End(action) => action,
            Next::Restart { check_rollback: true } if roll_back_after_crash(k) => KeeperAction::RolledBack,
            Next::Restart { .. } => KeeperAction::Restarted,
        };
        record.last_exit = Some(LastExit { code, at: iso((k.now)()), action });
        save(k, &record);
        run = Run::Start(match action {
            KeeperAction::Ended => return 0,
            KeeperAction::PortTaken => return EXIT_PORT_TAKEN,
            KeeperAction::RolledBack => StartWord::Rollback,
            KeeperAction::Restarted => StartWord::Restart,
        });
        log(k, "Starting StreamLoop again in 10 seconds.");
        (k.sleep)(RESTART_AFTER);
    }
}

/// A hand-over is pending from an exit 75 until one succeeds. After one that did not, the next try waits 10 minutes.
#[derive(Default)]
struct Handover {
    pending: bool,
    next_try: Option<SystemTime>,
}

enum Outcome {
    Exited(Option<i32>),
    HandedOver,
}

/// Waits for the control process to exit. While a hand-over is pending it looks every 2 s whether it is due, and hands
/// the control process over when it is.
fn watch(k: &Keeper<'_>, control: &mut dyn Running, record: &KeeperRecord, handover: &mut Handover) -> Outcome {
    if !handover.pending {
        return Outcome::Exited(control.wait());
    }
    loop {
        if let Some(code) = control.wait_for(HANDOVER_CHECK_EVERY) {
            return Outcome::Exited(code);
        }
        let landed = k.fs.exists(&k.layout.landed);
        if !handover_due(landed, true, handover.pending) || handover.next_try.is_some_and(|at| (k.now)() < at) {
            continue;
        }
        match hand_over(k, control, record) {
            Attempt::Done => return Outcome::HandedOver,
            Attempt::ControlExited(code) => return Outcome::Exited(code),
            Attempt::Failed(why) => {
                let at = (k.now)() + HANDOVER_RETRY_AFTER;
                handover.next_try = Some(at);
                log(k, &format!("{why}, so this keeper keeps StreamLoop and tries again at {}.", clock_time(at)));
            }
        }
    }
}

enum Attempt {
    Done,
    ControlExited(Option<i32>),
    /// Why, as the start of a log line.
    Failed(String),
}

/// Starts a keeper from `ROOT\streamloop.exe` with `--adopt`, gives it 10 s to report in `data\keeper.json` that it
/// holds the control process, then reads the record once more. Once the report is read this keeper writes nothing more.
/// A control process that exits before then is this keeper's to act on, after it ends the new one, which cannot have
/// acted without the mutex.
fn hand_over(k: &Keeper<'_>, control: &mut dyn Running, record: &KeeperRecord) -> Attempt {
    let pid = control.pid();
    let mut next = match k.successor.start(pid) {
        Ok(next) => next,
        Err(e) => return Attempt::Failed(format!("The new keeper could not be started ({e})")),
    };
    let next_pid = next.pid();
    log(k, &format!("StreamLoop (process {pid}) runs after an update, so a new keeper (process {next_pid}) started from the current streamloop.exe takes it over."));
    let deadline = (k.now)() + REPORT_WITHIN;
    loop {
        if reported(k, next_pid, pid) {
            log(k, &format!("The new keeper (process {next_pid}) took over StreamLoop, so this one stops."));
            return Attempt::Done;
        }
        if (k.now)() >= deadline {
            next.end();
            // A report that came between the last look and the end would name a keeper that is gone.
            save(k, record);
            return Attempt::Failed("The new keeper did not take over StreamLoop within 10 seconds".into());
        }
        if let Some(code) = control.wait_for(REPORT_CHECK_EVERY) {
            next.end();
            log(k, "StreamLoop stopped before the new keeper took it over, so this keeper keeps it.");
            return Attempt::ControlExited(code);
        }
    }
}

/// The new keeper's report: the record names it, holding this control process.
fn reported(k: &Keeper<'_>, keeper_pid: u32, control_pid: u32) -> bool {
    KeeperRecord::read(&k.layout.keeper_record).is_some_and(|r| r.keeper_pid == keeper_pid && r.holds_control && r.control_pid == Some(control_pid))
}

fn fresh_record() -> KeeperRecord {
    KeeperRecord { keeper_pid: std::process::id(), version: VERSION.into(), ..Default::default() }
}

fn started_line(word: StartWord, pid: u32) -> String {
    match word {
        StartWord::First => format!("Started StreamLoop (process {pid})."),
        StartWord::Restart => format!("Started StreamLoop again (process {pid})."),
        StartWord::Rollback => format!("Started the previous version of StreamLoop (process {pid})."),
    }
}

fn exit_line(code: Option<i32>) -> String {
    match code {
        Some(0) => "StreamLoop was closed (exit code 0), so it is not started again.".into(),
        Some(2) => "Another StreamLoop is already running on this PC, so this one stopped (exit code 2).".into(),
        Some(75) => "StreamLoop stopped to restart after an update or a rollback (exit code 75).".into(),
        Some(code) => format!("StreamLoop stopped unexpectedly (exit code {code})."),
        None => "StreamLoop stopped unexpectedly.".into(),
    }
}

/// Beside `_update\landed` and `streamloop.exe.old`, puts the files the record names back by the control process's own
/// rollback; true when it did. A marked record is the control process's to put back, a cut-off exe the preflight's.
fn roll_back_after_crash(k: &Keeper<'_>) -> bool {
    let l = k.layout;
    if !k.fs.exists(&l.landed) || !k.fs.exists(&l.exe_old) || !k.fs.exists(&l.exe) {
        return false;
    }
    // Still staged, the landing never swapped the exe: the `.old` beside it is stale and the record is the control
    // process's to put back.
    if k.fs.exists(&l.staged_exe) {
        return false;
    }
    let record = LandedRecord::read(&l.landed);
    if record.as_ref().is_some_and(|r| r.undo_failed) {
        return false;
    }
    // A record that does not read names no parts, so only the exe goes back, as `START.bat` did.
    let record = record.unwrap_or_default();
    match update_files::swap_back(k.fs, l, &record) {
        Ok(()) => {
            update_files::keep_rolled_back(k.fs, l, &record);
            log(k, "[RECOVER] The updated StreamLoop stopped before it was confirmed, so the previous version is back.");
            true
        }
        Err(reason) => {
            log(k, &format!("[WARN] The updated StreamLoop stopped before it was confirmed, and the previous version could not be put back yet: {reason} StreamLoop tries again the next time it stops."));
            false
        }
    }
}

fn save(k: &Keeper<'_>, record: &KeeperRecord) {
    let _ = std::fs::create_dir_all(&k.layout.data);
    let _ = record.write(&k.layout.keeper_record);
}

fn iso(t: SystemTime) -> String {
    time::iso(t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64))
}

/// `HH:MM` in local time, for a log line.
fn clock_time(t: SystemTime) -> String {
    let (_, _, _, h, mi, _) = time::local_parts(t);
    format!("{h:02}:{mi:02}")
}

/// One line in `app\logs\keeper-DATE.log`, in local time; files older than 7 days go.
fn log(k: &Keeper<'_>, text: &str) {
    let now = (k.now)();
    let dir = &k.layout.app_logs;
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    streamloop_control::logging::cleanup_old_files(dir, LOG_PREFIX, ".log", LOG_DAYS, now);
    let (y, mo, d, h, mi, s) = time::local_parts(now);
    let path = dir.join(format!("{LOG_PREFIX}{y:04}-{mo:02}-{d:02}.log"));
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}] {text}");
    }
}

/// `ROOT\streamloop.exe control`, or with `--root` for a dev root.
struct ControlExe {
    exe: PathBuf,
    dev_root: Option<PathBuf>,
}

impl ControlStarter for ControlExe {
    fn start(&self, word: StartWord) -> io::Result<Box<dyn Running>> {
        let child = control_command(&self.exe, self.dev_root.as_deref(), word).spawn()?;
        Ok(Box::new(Child(child)))
    }
}

struct Child(std::process::Child);

impl Running for Child {
    fn pid(&self) -> u32 {
        self.0.id()
    }

    fn wait(&mut self) -> Option<i32> {
        self.0.wait().ok().and_then(|status| status.code())
    }

    #[cfg(windows)]
    fn wait_for(&mut self, timeout: Duration) -> Option<Option<i32>> {
        use std::os::windows::io::AsRawHandle;
        process_watch::ended_within(self.0.as_raw_handle(), timeout).then(|| self.wait())
    }

    #[cfg(not(windows))]
    fn wait_for(&mut self, timeout: Duration) -> Option<Option<i32>> {
        std::thread::sleep(timeout);
        match self.0.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => Some(status.code()),
            Err(_) => Some(None),
        }
    }
}

/// The keeper a hand-over starts, from the exe the landing put in place.
struct NewExeKeeper {
    exe: PathBuf,
    root: PathBuf,
}

impl SuccessorStarter for NewExeKeeper {
    fn start(&self, control_pid: u32) -> io::Result<Box<dyn Successor>> {
        Ok(Box::new(successor_command(&self.exe, &self.root, control_pid).spawn()?))
    }
}

impl Successor for std::process::Child {
    fn pid(&self) -> u32 {
        self.id()
    }

    fn end(&mut self) {
        let _ = self.kill();
        let _ = self.wait();
    }
}

/// `ROOT\streamloop.exe keeper --root ROOT --adopt PID`, its output on NUL.
pub fn successor_command(exe: &Path, root: &Path, control_pid: u32) -> Command {
    let mut c = procs::command(exe);
    c.arg("keeper").arg("--root").arg(root).arg("--adopt").arg(control_pid.to_string());
    c.stdout(Stdio::null()).stderr(Stdio::null());
    c
}

/// A dev root goes along as `--root`, so the control process stays in dev mode with the keeper.
pub fn control_command(exe: &Path, dev_root: Option<&Path>, word: StartWord) -> Command {
    let mut c = procs::command(exe);
    c.arg("control");
    if let Some(root) = dev_root {
        c.arg("--root").arg(root);
    }
    c.env("STREAMLOOP_START", word.as_str()).env("STREAMLOOP_KEEPER", "1").stdout(Stdio::null()).stderr(Stdio::null());
    c
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    fn at() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_796_000_000)
    }

    fn put(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn text(p: &Path) -> Option<String> {
        std::fs::read_to_string(p).ok()
    }

    const PART: &str = "ffmpeg/ffmpeg.exe";

    /// An install running the old version, with `app\` beside the exe.
    fn install() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::Builder::new().prefix("sl-keeper-").tempdir().unwrap();
        let l = Layout::new(dir.path());
        put(&l.exe, "old exe");
        put(&l.part(PART), "old part");
        std::fs::create_dir_all(&l.app_dir).unwrap();
        (dir, l)
    }

    fn landed(undo_failed: bool) -> LandedRecord {
        LandedRecord { from: "3.3.0".into(), to: "3.3.1".into(), on_air: true, undo_failed, parts: vec![PART.into()], ..Default::default() }
    }

    /// What a landing of 3.3.1 leaves until it is confirmed: the new exe and part, the old ones as `.old`, the record.
    fn land(l: &Layout) {
        for live in [l.exe.clone(), l.part(PART)] {
            std::fs::rename(&live, Layout::old_of(&live)).unwrap();
        }
        put(&l.exe, "new exe");
        put(&l.part(PART), "new part");
        std::fs::create_dir_all(&l.update_dir).unwrap();
        put(&l.update_dir.join("staged.json"), "{}");
        landed(false).write(&l.landed).unwrap();
    }

    type During = Box<dyn FnOnce(&Layout) + Send>;
    /// Something done to the install once the stage's clock gets to it.
    type Cue = Box<dyn FnOnce(&Layout, &Stage) + Send>;

    /// The clock of a scripted run, which every wait of the keeper and of a held control process moves on; the cues
    /// due at times on it; the exit code a held control process is to exit with next; and a journal of what happened
    /// when.
    #[derive(Clone, Default)]
    struct Stage {
        ms: Arc<AtomicU64>,
        cues: Arc<Mutex<Vec<(u64, Cue)>>>,
        exit: Arc<Mutex<Option<Option<i32>>>>,
        journal: Arc<Mutex<Vec<(Duration, String)>>>,
    }

    impl Stage {
        fn elapsed(&self) -> Duration {
            Duration::from_millis(self.ms.load(Ordering::SeqCst))
        }

        fn now(&self) -> SystemTime {
            at() + self.elapsed()
        }

        fn advance(&self, d: Duration) {
            self.ms.fetch_add(d.as_millis() as u64, Ordering::SeqCst);
        }

        fn after(&self, d: Duration, cue: impl FnOnce(&Layout, &Stage) + Send + 'static) {
            let due = (self.elapsed() + d).as_millis() as u64;
            self.cues.lock().unwrap().push((due, Box::new(cue)));
        }

        fn play_due(&self, l: &Layout) {
            let now = self.ms.load(Ordering::SeqCst);
            let due: Vec<(u64, Cue)> = {
                let mut cues = self.cues.lock().unwrap();
                let (due, later) = std::mem::take(&mut *cues).into_iter().partition(|cue| cue.0 <= now);
                *cues = later;
                due
            };
            for (_, cue) in due {
                cue(l, self);
            }
        }

        fn exit_with(&self, code: Option<i32>) {
            *self.exit.lock().unwrap() = Some(code);
        }

        fn take_exit(&self) -> Option<Option<i32>> {
            self.exit.lock().unwrap().take()
        }

        fn note(&self, line: String) {
            let at = self.elapsed();
            self.journal.lock().unwrap().push((at, line));
        }

        fn lines(&self) -> Vec<String> {
            self.journal.lock().unwrap().iter().map(|(_, line)| line.clone()).collect()
        }

        fn when(&self, line: &str) -> Duration {
            let journal = self.journal.lock().unwrap();
            journal.iter().find(|(_, l)| l == line).map(|(at, _)| *at).unwrap_or_else(|| panic!("no {line:?} in {journal:?}"))
        }
    }

    /// What the keeper's install looked like when it started the control process, and while it ran.
    #[derive(Debug, Clone)]
    struct Seen {
        word: StartWord,
        exe: Option<String>,
        landed: bool,
        record: Option<KeeperRecord>,
        running: Option<KeeperRecord>,
    }

    /// What a scripted control process does.
    enum Plan {
        /// Exits at once with its code, after doing something to the install.
        Exits(Option<i32>, During),
        /// Runs until the stage gives it an exit code; what it does meanwhile is cued as it starts.
        Held(Box<dyn FnOnce(&Stage) + Send>),
    }

    fn exits(code: i32) -> Plan {
        Plan::Exits(Some(code), Box::new(|_| {}))
    }

    fn exits_after(code: i32, during: impl FnOnce(&Layout) + Send + 'static) -> Plan {
        Plan::Exits(Some(code), Box::new(during))
    }

    /// How long into its run the new version confirms the update it was started for.
    const CONFIRM: Duration = Duration::from_secs(30);

    /// A control process of the new version: it confirms the update 30 s after it starts and runs on.
    fn confirming() -> Plan {
        held(|_| {})
    }

    /// `confirming`, with `more` cued as it starts.
    fn held(more: impl FnOnce(&Stage) + Send + 'static) -> Plan {
        Plan::Held(Box::new(|stage: &Stage| {
            stage.after(CONFIRM, |l, _| std::fs::remove_dir_all(&l.update_dir).unwrap());
            more(stage);
        }))
    }

    /// Control processes started one after the other, each by its plan.
    struct Script {
        layout: Layout,
        stage: Stage,
        runs: Mutex<VecDeque<Plan>>,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Script {
        fn new(l: &Layout, runs: Vec<Plan>) -> Script {
            Script::staged(l, &Stage::default(), runs)
        }

        fn staged(l: &Layout, stage: &Stage, runs: Vec<Plan>) -> Script {
            Script { layout: l.clone(), stage: stage.clone(), runs: Mutex::new(runs.into()), seen: Arc::default() }
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }

        fn words(&self) -> Vec<StartWord> {
            self.seen().iter().map(|s| s.word).collect()
        }
    }

    impl ControlStarter for Script {
        fn start(&self, word: StartWord) -> io::Result<Box<dyn Running>> {
            let l = &self.layout;
            let mut seen = self.seen.lock().unwrap();
            seen.push(Seen { word, exe: text(&l.exe), landed: l.landed.exists(), record: KeeperRecord::read(&l.keeper_record), running: None });
            let pid = 5000 + seen.len() as u32;
            drop(seen);
            self.stage.note(format!("control {}", word.as_str()));
            let plan = self.runs.lock().unwrap().pop_front().expect("a start past the end of the script");
            Ok(match plan {
                Plan::Exits(code, during) => Box::new(Scripted { pid, code, during: Some(during), layout: l.clone(), seen: self.seen.clone() }),
                Plan::Held(cue) => {
                    cue(&self.stage);
                    Box::new(HeldRun { pid, stage: self.stage.clone(), layout: l.clone() })
                }
            })
        }
    }

    struct Scripted {
        pid: u32,
        code: Option<i32>,
        during: Option<During>,
        layout: Layout,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Running for Scripted {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn wait(&mut self) -> Option<i32> {
            if let Some(last) = self.seen.lock().unwrap().last_mut() {
                last.running = KeeperRecord::read(&self.layout.keeper_record);
            }
            if let Some(during) = self.during.take() {
                during(&self.layout);
            }
            self.code
        }

        fn wait_for(&mut self, _timeout: Duration) -> Option<Option<i32>> {
            Some(self.wait())
        }
    }

    /// A control process that runs until the stage gives it an exit code; each wait moves the stage's clock on by its
    /// timeout and plays the cues that came due.
    struct HeldRun {
        pid: u32,
        stage: Stage,
        layout: Layout,
    }

    impl Running for HeldRun {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn wait(&mut self) -> Option<i32> {
            loop {
                if let Some(code) = self.wait_for(Duration::from_secs(1)) {
                    return code;
                }
            }
        }

        fn wait_for(&mut self, timeout: Duration) -> Option<Option<i32>> {
            let stage = &self.stage;
            assert!(stage.elapsed() < Duration::from_secs(7200), "control process {} never exited: {:?}", self.pid, stage.lines());
            if let Some(code) = stage.take_exit() {
                return Some(code);
            }
            stage.advance(timeout);
            stage.play_due(&self.layout);
            stage.take_exit()
        }
    }

    /// A control process this keeper did not start: the old keeper's for `--adopt`, `START.bat`'s for `--after`. It
    /// exits with its code when waited on, and notes on the stage whether this keeper held the install's mutex then.
    struct Adopted {
        pid: u32,
        code: Option<i32>,
        layout: Layout,
        stage: Stage,
        record: Arc<Mutex<Option<KeeperRecord>>>,
    }

    /// The process, and where it keeps the record it read when it was waited on.
    fn adopted(l: &Layout, stage: &Stage, pid: u32, code: Option<i32>) -> (Adopted, Arc<Mutex<Option<KeeperRecord>>>) {
        let record = Arc::default();
        (Adopted { pid, code, layout: l.clone(), stage: stage.clone(), record: Arc::clone(&record) }, record)
    }

    impl Running for Adopted {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn wait(&mut self) -> Option<i32> {
            *self.record.lock().unwrap() = KeeperRecord::read(&self.layout.keeper_record);
            let held = NamedMutex::take(&instance::names(Some(&self.layout.root)).keeper).is_none();
            self.stage.note(format!("waited on {} with the mutex {}", self.pid, if held { "held" } else { "free" }));
            self.code
        }

        fn wait_for(&mut self, _timeout: Duration) -> Option<Option<i32>> {
            Some(self.wait())
        }
    }

    /// What a keeper started for a hand-over does.
    #[derive(Clone, Copy, Default)]
    struct Does {
        /// Reports, as it starts, that it holds the control process.
        reports: bool,
        /// Reports only as it is ended, after the old keeper's last look.
        reports_as_ended: bool,
        /// Makes the control process exit with this code as it starts.
        control_exits: Option<i32>,
    }

    /// The report of new keeper `keeper_pid`, version 3.3.1, holding control process `control_pid`.
    fn report(keeper_pid: u32, control_pid: u32) -> KeeperRecord {
        KeeperRecord { keeper_pid, version: "3.3.1".into(), control_pid: Some(control_pid), holds_control: true, ..Default::default() }
    }

    /// New keepers started one after the other, numbered from 7001, each by its plan.
    struct Successors {
        layout: Layout,
        stage: Stage,
        plans: Mutex<VecDeque<Does>>,
        started: AtomicU32,
    }

    impl Successors {
        fn new(l: &Layout, stage: &Stage, plans: Vec<Does>) -> Successors {
            Successors { layout: l.clone(), stage: stage.clone(), plans: Mutex::new(plans.into()), started: AtomicU32::new(0) }
        }
    }

    impl SuccessorStarter for Successors {
        fn start(&self, control_pid: u32) -> io::Result<Box<dyn Successor>> {
            let does = self.plans.lock().unwrap().pop_front().expect("a hand-over past the end of the plan");
            let pid = 7001 + self.started.fetch_add(1, Ordering::SeqCst);
            self.stage.note(format!("keeper {pid} started for {control_pid}"));
            if does.reports {
                report(pid, control_pid).write(&self.layout.keeper_record).unwrap();
            }
            if let Some(code) = does.control_exits {
                self.stage.exit_with(Some(code));
            }
            let late = does.reports_as_ended;
            Ok(Box::new(NewKeeper { pid, control_pid, late, layout: self.layout.clone(), stage: self.stage.clone() }))
        }
    }

    struct NewKeeper {
        pid: u32,
        control_pid: u32,
        late: bool,
        layout: Layout,
        stage: Stage,
    }

    impl Successor for NewKeeper {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn end(&mut self) {
            if self.late {
                report(self.pid, self.control_pid).write(&self.layout.keeper_record).unwrap();
            }
            self.stage.note(format!("keeper {} ended", self.pid));
        }
    }

    /// For runs that must never hand over.
    struct NoSuccessor;

    impl SuccessorStarter for NoSuccessor {
        fn start(&self, control_pid: u32) -> io::Result<Box<dyn Successor>> {
            panic!("a hand-over of control process {control_pid} began");
        }
    }

    /// Refuses one rename once, as an antivirus scan holding the file would.
    struct RefusesOnce {
        from: PathBuf,
        to: PathBuf,
        refused: AtomicBool,
    }

    impl Fs for RefusesOnce {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if from == self.from && to == self.to && !self.refused.swap(true, Ordering::SeqCst) {
                return Err(io::Error::from_raw_os_error(5));
            }
            RealFs.rename(from, to)
        }

        fn exists(&self, p: &Path) -> bool {
            RealFs.exists(p)
        }

        fn remove(&self, p: &Path) -> io::Result<()> {
            RealFs.remove(p)
        }
    }

    /// Runs `f` on a keeper of `l` with `script` and `fs`, the clock stopped at `at()`; also returns the waits.
    fn with_keeper<R>(l: &Layout, script: &Script, fs: &dyn Fs, f: impl FnOnce(&Keeper<'_>) -> R) -> (R, Vec<Duration>) {
        let slept = Mutex::new(Vec::new());
        let sleep = |d: Duration| slept.lock().unwrap().push(d);
        let k = Keeper { layout: l, starter: script, successor: &NoSuccessor, fs, sleep: &sleep, now: &at };
        let out = f(&k);
        (out, slept.into_inner().unwrap())
    }

    /// Runs `f` on a keeper of `l` with `script` and `successors`, on the script's stage clock; also returns the waits.
    fn with_stage<R>(l: &Layout, script: &Script, successors: &dyn SuccessorStarter, f: impl FnOnce(&Keeper<'_>) -> R) -> (R, Vec<Duration>) {
        let stage = script.stage.clone();
        let slept = Mutex::new(Vec::new());
        let sleep = |d: Duration| {
            slept.lock().unwrap().push(d);
            stage.advance(d);
        };
        let now = || stage.now();
        let k = Keeper { layout: l, starter: script, successor: successors, fs: &RealFs, sleep: &sleep, now: &now };
        let out = f(&k);
        (out, slept.into_inner().unwrap())
    }

    /// Every keeper log of the install, oldest first.
    fn log_of(l: &Layout) -> String {
        let Ok(entries) = std::fs::read_dir(&l.app_logs) else {
            return String::new();
        };
        let mut logs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(LOG_PREFIX))).collect();
        logs.sort();
        logs.iter().filter_map(|p| text(p)).collect()
    }

    fn last_exit(code: i32, action: KeeperAction) -> Option<LastExit> {
        Some(LastExit { code: Some(code), at: time::iso(1_796_000_000_000), action })
    }

    fn exit_of(record: Option<&KeeperRecord>) -> Option<(Option<i32>, KeeperAction)> {
        record.and_then(|r| r.last_exit.as_ref()).map(|e| (e.code, e.action))
    }

    fn panics_on_start_bat_check(_: &Path) -> bool {
        panic!("this keeper looked for START.bat")
    }

    #[test]
    fn after_exit_maps_0_2_75_and_a_crash() {
        // Act
        let next = [Some(0), Some(2), Some(75), Some(1), Some(-1_073_741_819), None].map(after_exit);

        // Assert
        assert_eq!(
            next,
            [
                Next::End(KeeperAction::Ended),
                Next::End(KeeperAction::PortTaken),
                Next::Restart { check_rollback: false },
                Next::Restart { check_rollback: true },
                Next::Restart { check_rollback: true },
                Next::Restart { check_rollback: true },
            ]
        );
    }

    #[test]
    fn exit_0_and_2_end_the_keeper_and_are_deliberate_ends() {
        for (code, action) in [(0, KeeperAction::Ended), (2, KeeperAction::PortTaken)] {
            // Arrange
            let (_dir, l) = install();
            let script = Script::new(&l, vec![exits(code)]);

            // Act
            let (ended, slept) = with_keeper(&l, &script, &RealFs, run_loop);

            // Assert
            assert_eq!(ended, code);
            assert!(slept.is_empty(), "{code}");
            assert_eq!(script.words(), [StartWord::First]);
            let record = KeeperRecord::read(&l.keeper_record).expect("the record");
            assert_eq!(
                record,
                KeeperRecord {
                    keeper_pid: std::process::id(),
                    version: VERSION.into(),
                    control_pid: None,
                    holds_control: false,
                    stood_down_for_start_bat: false,
                    last_exit: last_exit(code, action),
                }
            );
            assert!(record.deliberate_end(), "{code}");
        }
    }

    #[test]
    fn a_crash_without_landed_restarts_with_restart() {
        // Arrange
        let (_dir, l) = install();
        let script = Script::new(&l, vec![exits(1), exits(0)]);

        // Act
        let (ended, slept) = with_keeper(&l, &script, &RealFs, run_loop);

        // Assert
        assert_eq!(ended, 0);
        assert_eq!(script.words(), [StartWord::First, StartWord::Restart]);
        assert_eq!(slept, [RESTART_AFTER]);
        let seen = script.seen();
        let running = seen[0].running.clone().expect("the record while the first control process runs");
        assert_eq!((running.control_pid, running.holds_control), (Some(5001), true));
        assert_eq!(seen[1].record.as_ref().and_then(|r| r.last_exit.clone()), last_exit(1, KeeperAction::Restarted));
        assert!(!seen[1].record.as_ref().unwrap().deliberate_end());
        let log = log_of(&l);
        assert!(log.contains("StreamLoop stopped unexpectedly (exit code 1)."), "{log}");
        assert!(log.contains("Starting StreamLoop again in 10 seconds."), "{log}");
    }

    #[test]
    fn exit_75_restarts_after_10_s_without_the_rollback_check() {
        // Arrange: the first control process lands an update and exits 75
        let (_dir, l) = install();
        let script = Script::new(&l, vec![exits_after(75, land), exits(0)]);

        // Act
        let (ended, slept) = with_keeper(&l, &script, &RealFs, run_loop);

        // Assert
        assert_eq!(ended, 0);
        assert_eq!(script.words(), [StartWord::First, StartWord::Restart]);
        assert_eq!(slept, [RESTART_AFTER]);
        assert_eq!(script.seen()[1].exe.as_deref(), Some("new exe"));
        assert!(script.seen()[1].landed);
        assert!(!l.exe_bad.exists());
    }

    #[test]
    fn a_crash_with_landed_and_old_rolls_back_and_restarts_with_rollback() {
        // Arrange: an update lands, and the new control process crashes before it confirms it
        let (_dir, l) = install();
        let script = Script::new(&l, vec![exits_after(75, land), exits(1), exits(0)]);

        // Act
        let (ended, slept) = with_keeper(&l, &script, &RealFs, run_loop);

        // Assert
        assert_eq!(ended, 0);
        assert_eq!(script.words(), [StartWord::First, StartWord::Restart, StartWord::Rollback]);
        assert_eq!(slept, [RESTART_AFTER, RESTART_AFTER]);
        let seen = script.seen();
        assert_eq!(seen[2].exe.as_deref(), Some("old exe"));
        assert_eq!(seen[2].record.as_ref().and_then(|r| r.last_exit.clone()), last_exit(1, KeeperAction::RolledBack));
        let part = l.part(PART);
        assert_eq!(text(&part).as_deref(), Some("old part"));
        assert_eq!(text(&l.exe_bad).as_deref(), Some("new exe"));
        assert_eq!(text(&Layout::bad_of(&part)).as_deref(), Some("new part"));
        assert!(!l.exe_old.exists() && !Layout::old_of(&part).exists());
        assert!(!l.landed.exists() && !l.update_dir.exists());
        assert_eq!(LandedRecord::read(&l.rolled_back), Some(landed(false)));
        let log = log_of(&l);
        assert!(log.contains("[RECOVER] The updated StreamLoop stopped before it was confirmed, so the previous version is back."), "{log}");
    }

    #[test]
    fn a_failed_rollback_rename_keeps_landed_for_the_next_crash() {
        // Arrange: the old exe's way back is refused once
        let (_dir, l) = install();
        let fs = RefusesOnce { from: l.exe_old.clone(), to: l.exe.clone(), refused: AtomicBool::new(false) };
        let script = Script::new(&l, vec![exits_after(75, land), exits(1), exits(1), exits(0)]);

        // Act
        let (ended, _) = with_keeper(&l, &script, &fs, run_loop);

        // Assert: the first rollback is undone and the record stays, so the second crash rolls back
        assert_eq!(ended, 0);
        assert_eq!(script.words(), [StartWord::First, StartWord::Restart, StartWord::Restart, StartWord::Rollback]);
        let seen = script.seen();
        assert_eq!(seen[2].exe.as_deref(), Some("new exe"));
        assert!(seen[2].landed);
        assert_eq!(seen[2].record.as_ref().and_then(|r| r.last_exit.clone()), last_exit(1, KeeperAction::Restarted));
        assert_eq!(seen[3].exe.as_deref(), Some("old exe"));
        assert_eq!(text(&l.part(PART)).as_deref(), Some("old part"));
        assert_eq!(LandedRecord::read(&l.rolled_back), Some(landed(false)));
        let log = log_of(&l);
        assert!(log.contains("[WARN] The updated StreamLoop stopped before it was confirmed, and the previous version could not be put back yet:"), "{log}");
        assert!(log.contains("[RECOVER]"), "{log}");
    }

    #[test]
    fn a_cut_off_update_only_renames_old_back() {
        // Arrange: a landing renamed the exe to `.old` and was cut off before the new one moved in
        let (_dir, l) = install();
        let cut_off = |l: &Layout| {
            std::fs::rename(&l.exe, &l.exe_old).unwrap();
            std::fs::create_dir_all(&l.update_dir).unwrap();
            LandedRecord { parts: Vec::new(), ..landed(false) }.write(&l.landed).unwrap();
        };
        let script = Script::new(&l, vec![exits_after(1, cut_off), exits(0)]);

        // Act
        let (ended, _) = with_keeper(&l, &script, &RealFs, run_loop);

        // Assert
        assert_eq!(ended, 0);
        assert_eq!(script.words(), [StartWord::First, StartWord::Restart]);
        assert_eq!(script.seen()[1].exe.as_deref(), Some("old exe"));
        assert!(script.seen()[1].landed, "the record stays for the control process");
        assert!(!l.exe_old.exists() && !l.exe_bad.exists() && !l.rolled_back.exists());
        let log = log_of(&l);
        assert!(log.contains("[RECOVER] An update was cut off before it finished, so the previous version is back."), "{log}");
    }

    #[test]
    fn a_missing_exe_is_renamed_back_from_old_before_the_first_run() {
        // Arrange
        let (_dir, l) = install();
        std::fs::rename(&l.exe, &l.exe_old).unwrap();
        let script = Script::new(&l, vec![exits(0)]);

        // Act
        with_keeper(&l, &script, &RealFs, run_loop);

        // Assert
        assert_eq!(script.words(), [StartWord::First]);
        assert_eq!(script.seen()[0].exe.as_deref(), Some("old exe"));
        assert!(!l.exe_old.exists());
    }

    #[test]
    fn a_crash_before_the_exe_swap_beside_a_stale_old_restarts_without_a_rollback() {
        // Arrange: a stale exe `.old`, and a landing that wrote its record but swapped nothing before the crash
        let (_dir, l) = install();
        let landing_began = |l: &Layout| {
            put(&l.exe_old, "older exe");
            put(&l.staged_exe, "new exe");
            put(&l.staged_part(PART), "new part");
            landed(false).write(&l.landed).unwrap();
        };
        let script = Script::new(&l, vec![exits_after(1, landing_began), exits(0)]);

        // Act
        let (ended, _) = with_keeper(&l, &script, &RealFs, run_loop);

        // Assert: nothing renamed, the record left for the control process's put-back
        assert_eq!(ended, 0);
        assert_eq!(script.words(), [StartWord::First, StartWord::Restart]);
        assert_eq!(script.seen()[1].exe.as_deref(), Some("old exe"));
        assert_eq!(text(&l.part(PART)).as_deref(), Some("old part"));
        assert_eq!(text(&l.exe_old).as_deref(), Some("older exe"));
        assert!(!l.exe_bad.exists() && !Layout::bad_of(&l.part(PART)).exists() && !l.rolled_back.exists());
        assert_eq!(LandedRecord::read(&l.landed), Some(landed(false)));
    }

    #[test]
    fn a_crash_beside_a_marked_landed_record_restarts_without_a_rollback() {
        // Arrange: a landing whose undo failed left the part half put back and a stale exe `.old`
        let (_dir, l) = install();
        let marked = |l: &Layout| {
            put(&l.exe_old, "older exe");
            put(&Layout::old_of(&l.part(PART)), "old part");
            put(&l.part(PART), "new part");
            std::fs::create_dir_all(&l.update_dir).unwrap();
            landed(true).write(&l.landed).unwrap();
        };
        let script = Script::new(&l, vec![exits_after(1, marked), exits(0)]);

        // Act
        let (ended, _) = with_keeper(&l, &script, &RealFs, run_loop);

        // Assert: nothing renamed, the record left for the control process's put-back
        assert_eq!(ended, 0);
        assert_eq!(script.words(), [StartWord::First, StartWord::Restart]);
        assert_eq!(script.seen()[1].exe.as_deref(), Some("old exe"));
        assert_eq!(text(&l.exe_old).as_deref(), Some("older exe"));
        assert_eq!(text(&l.part(PART)).as_deref(), Some("new part"));
        assert!(!l.exe_bad.exists() && !Layout::bad_of(&l.part(PART)).exists() && !l.rolled_back.exists());
        assert_eq!(LandedRecord::read(&l.landed), Some(landed(true)));
    }

    #[test]
    fn a_crash_beside_a_marked_record_with_only_old_left_renames_old_back_without_a_rollback() {
        // Arrange: the exe's own undo rename failed, so only `streamloop.exe.old` is left beside the marked record
        let (_dir, l) = install();
        let marked = |l: &Layout| {
            std::fs::rename(&l.exe, &l.exe_old).unwrap();
            std::fs::create_dir_all(&l.update_dir).unwrap();
            landed(true).write(&l.landed).unwrap();
        };
        let script = Script::new(&l, vec![exits_after(1, marked), exits(0)]);

        // Act
        let (ended, _) = with_keeper(&l, &script, &RealFs, run_loop);

        // Assert
        assert_eq!(ended, 0);
        assert_eq!(script.words(), [StartWord::First, StartWord::Restart]);
        assert_eq!(script.seen()[1].exe.as_deref(), Some("old exe"));
        assert!(!l.exe_old.exists() && !l.exe_bad.exists() && !l.rolled_back.exists());
        assert_eq!(LandedRecord::read(&l.landed), Some(landed(true)));
    }

    #[test]
    fn a_control_process_that_cannot_be_started_counts_as_a_crash() {
        // Arrange: the first start fails, the second runs a control process that exits 0
        struct FailsFirst(Script, AtomicBool);
        impl ControlStarter for FailsFirst {
            fn start(&self, word: StartWord) -> io::Result<Box<dyn Running>> {
                if !self.1.swap(true, Ordering::SeqCst) {
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                }
                self.0.start(word)
            }
        }
        let (_dir, l) = install();
        let starter = FailsFirst(Script::new(&l, vec![exits(0)]), AtomicBool::new(false));
        let slept = Mutex::new(Vec::new());
        let sleep = |d: Duration| slept.lock().unwrap().push(d);
        let k = Keeper { layout: &l, starter: &starter, successor: &NoSuccessor, fs: &RealFs, sleep: &sleep, now: &at };

        // Act
        let ended = run_loop(&k);

        // Assert
        assert_eq!(ended, 0);
        assert_eq!(slept.into_inner().unwrap(), [RESTART_AFTER]);
        let seen = starter.0.seen();
        assert_eq!(seen.iter().map(|s| s.word).collect::<Vec<_>>(), [StartWord::Restart]);
        let failed = seen[0].record.as_ref().and_then(|r| r.last_exit.clone()).map(|e| (e.code, e.action));
        assert_eq!(failed, Some((None, KeeperAction::Restarted)));
        assert!(log_of(&l).contains("StreamLoop could not be started ("), "{}", log_of(&l));
    }

    #[test]
    fn a_second_keeper_of_the_install_exits_0() {
        // Arrange: the first keeper holds the install's mutex
        let (_dir, l) = install();
        let _first = NamedMutex::take(&instance::names(Some(&l.root)).keeper).expect("the first keeper's mutex");
        let script = Script::new(&l, vec![]);

        // Act
        let (code, slept) = with_keeper(&l, &script, &RealFs, |k| keep(k, Entry::Fresh, &panics_on_start_bat_check));

        // Assert
        assert_eq!(code, 0);
        assert!(script.words().is_empty() && slept.is_empty());
        assert!(!l.keeper_record.exists(), "the first keeper's record is left alone");
    }

    #[test]
    fn a_keeper_finding_start_bat_running_stands_down_and_records_it() {
        // Arrange
        let (_dir, l) = install();
        let script = Script::new(&l, vec![]);
        let asked = Mutex::new(None);

        // Act
        let (code, _) = with_keeper(&l, &script, &RealFs, |k| {
            keep(k, Entry::Fresh, &|root| {
                *asked.lock().unwrap() = Some(root.to_path_buf());
                true
            })
        });

        // Assert
        assert_eq!(code, 0);
        assert!(script.words().is_empty());
        assert_eq!(asked.into_inner().unwrap(), Some(l.root.clone()));
        let record = KeeperRecord::read(&l.keeper_record).expect("the record");
        assert!(record.stood_down_for_start_bat && record.deliberate_end());
        assert_eq!((record.keeper_pid, record.control_pid, record.last_exit), (std::process::id(), None, None));
        assert!(!log_of(&l).is_empty());
    }

    #[test]
    fn handover_is_due_only_after_a_75_once_landed_is_gone() {
        // Act
        let due = [
            (false, true, true),
            (true, true, true),
            (false, false, true),
            (false, true, false),
            (true, false, false),
        ]
        .map(|(landed_exists, control_running, restarted_after_75)| handover_due(landed_exists, control_running, restarted_after_75));

        // Assert
        assert_eq!(due, [true, false, false, false, false]);
    }

    #[test]
    fn the_old_keeper_exits_once_the_new_one_reports_holding_the_control_process() {
        // Arrange: an update lands, and the new version confirms it 30 s into its run
        let (_dir, l) = install();
        let stage = Stage::default();
        let script = Script::staged(&l, &stage, vec![exits_after(75, land), confirming()]);
        let successors = Successors::new(&l, &stage, vec![Does { reports: true, ..Default::default() }]);

        // Act
        let (ended, _) = with_stage(&l, &script, &successors, run_loop);

        // Assert: handed over once `landed` was gone, and the new keeper's report left as it wrote it
        assert_eq!(ended, 0);
        assert_eq!(stage.lines(), ["control first", "control restart", "keeper 7001 started for 5002"]);
        let confirmed = stage.when("control restart") + CONFIRM;
        let began = stage.when("keeper 7001 started for 5002");
        assert!(began >= confirmed && began <= confirmed + HANDOVER_CHECK_EVERY, "{began:?} against {confirmed:?}");
        assert_eq!(KeeperRecord::read(&l.keeper_record), Some(report(7001, 5002)));
        let log = log_of(&l);
        assert!(log.contains("StreamLoop (process 5002) runs after an update, so a new keeper (process 7001) started from the current streamloop.exe takes it over."), "{log}");
        assert!(log.contains("The new keeper (process 7001) took over StreamLoop, so this one stops."), "{log}");
    }

    #[test]
    fn the_old_keeper_keeps_going_when_no_report_comes_within_10_s() {
        // Arrange: the new keeper's report comes only as it is ended, after the old keeper's last look; the control
        // process is closed 5 minutes into its run
        let (_dir, l) = install();
        let stage = Stage::default();
        let closes = held(|stage| {
            stage.after(Duration::from_secs(120), |l, s| {
                let keeper = KeeperRecord::read(&l.keeper_record).map(|r| r.keeper_pid);
                s.note(format!("the record names keeper {keeper:?}"));
            });
            stage.after(Duration::from_secs(300), |_, s| s.exit_with(Some(0)));
        });
        let script = Script::staged(&l, &stage, vec![exits_after(75, land), closes]);
        let successors = Successors::new(&l, &stage, vec![Does { reports_as_ended: true, ..Default::default() }]);

        // Act
        let (ended, _) = with_stage(&l, &script, &successors, run_loop);

        // Assert: the new keeper ended after 10 s, this keeper's record back, and the close acted on by this keeper
        assert_eq!(ended, 0);
        let me = std::process::id();
        let record_line = format!("the record names keeper Some({me})");
        assert_eq!(stage.lines(), ["control first", "control restart", "keeper 7001 started for 5002", "keeper 7001 ended", record_line.as_str()]);
        let waited = stage.when("keeper 7001 ended") - stage.when("keeper 7001 started for 5002");
        assert!(waited >= REPORT_WITHIN && waited <= REPORT_WITHIN + REPORT_CHECK_EVERY, "{waited:?}");
        let record = KeeperRecord::read(&l.keeper_record).expect("the record");
        assert_eq!((record.keeper_pid, exit_of(Some(&record))), (me, Some((Some(0), KeeperAction::Ended))));
        let retry = clock_time(at() + stage.when("keeper 7001 ended") + HANDOVER_RETRY_AFTER);
        let log = log_of(&l);
        assert!(log.contains(&format!("The new keeper did not take over StreamLoop within 10 seconds, so this keeper keeps StreamLoop and tries again at {retry}.")), "{log}");
    }

    #[test]
    fn a_failed_hand_over_is_tried_again_10_minutes_later() {
        // Arrange: the first new keeper never reports, the second does
        let (_dir, l) = install();
        let stage = Stage::default();
        let script = Script::staged(&l, &stage, vec![exits_after(75, land), confirming()]);
        let successors = Successors::new(&l, &stage, vec![Does::default(), Does { reports: true, ..Default::default() }]);

        // Act
        let (ended, _) = with_stage(&l, &script, &successors, run_loop);

        // Assert
        assert_eq!(ended, 0);
        assert_eq!(
            stage.lines(),
            ["control first", "control restart", "keeper 7001 started for 5002", "keeper 7001 ended", "keeper 7002 started for 5002"]
        );
        let gap = stage.when("keeper 7002 started for 5002") - stage.when("keeper 7001 ended");
        assert!(gap >= HANDOVER_RETRY_AFTER && gap <= HANDOVER_RETRY_AFTER + HANDOVER_CHECK_EVERY, "{gap:?}");
        assert_eq!(KeeperRecord::read(&l.keeper_record), Some(report(7002, 5002)));
    }

    #[test]
    fn a_control_process_exiting_before_the_report_is_acted_on_by_the_old_keeper_alone() {
        // Arrange: the control process crashes as the new keeper starts, before any report
        let (_dir, l) = install();
        let stage = Stage::default();
        let script = Script::staged(&l, &stage, vec![exits_after(75, land), confirming(), exits(0)]);
        let successors = Successors::new(&l, &stage, vec![Does { control_exits: Some(1), ..Default::default() }]);

        // Act
        let (ended, _) = with_stage(&l, &script, &successors, run_loop);

        // Assert: the new keeper ended before this one started the control process again
        assert_eq!(ended, 0);
        assert_eq!(
            stage.lines(),
            ["control first", "control restart", "keeper 7001 started for 5002", "keeper 7001 ended", "control restart"]
        );
        assert_eq!(exit_of(script.seen()[2].record.as_ref()), Some((Some(1), KeeperAction::Restarted)));
        let record = KeeperRecord::read(&l.keeper_record).expect("the record");
        assert_eq!((record.keeper_pid, exit_of(Some(&record))), (std::process::id(), Some((Some(0), KeeperAction::Ended))));
        let log = log_of(&l);
        assert!(log.contains("StreamLoop stopped before the new keeper took it over, so this keeper keeps it."), "{log}");
    }

    #[test]
    fn a_control_process_exiting_once_the_report_is_read_is_left_to_the_new_keeper() {
        // Arrange: the new keeper reports, and the control process exits at the same moment
        let (_dir, l) = install();
        let stage = Stage::default();
        let script = Script::staged(&l, &stage, vec![exits_after(75, land), confirming()]);
        let successors = Successors::new(&l, &stage, vec![Does { reports: true, control_exits: Some(1), ..Default::default() }]);

        // Act
        let (ended, _) = with_stage(&l, &script, &successors, run_loop);

        // Assert: no restart, the new keeper not ended, and its report left as it wrote it
        assert_eq!(ended, 0);
        assert_eq!(stage.lines(), ["control first", "control restart", "keeper 7001 started for 5002"]);
        assert_eq!(KeeperRecord::read(&l.keeper_record), Some(report(7001, 5002)));
    }

    #[test]
    fn a_keeper_with_no_exit_75_behind_it_never_hands_over() {
        // Arrange: a first run with no update behind it, closed a minute in
        let (_dir, l) = install();
        let stage = Stage::default();
        let closes = Plan::Held(Box::new(|stage: &Stage| stage.after(Duration::from_secs(60), |_, s| s.exit_with(Some(0)))));
        let script = Script::staged(&l, &stage, vec![closes]);

        // Act
        let (ended, _) = with_stage(&l, &script, &NoSuccessor, run_loop);

        // Assert
        assert_eq!(ended, 0);
        assert_eq!(stage.lines(), ["control first"]);
    }

    #[test]
    fn an_adopting_keeper_waits_on_the_adopted_process_and_restarts_it_after_a_crash() {
        // Arrange: the control process the old keeper hands over, which crashes
        let (_dir, l) = install();
        let stage = Stage::default();
        let (control, record) = adopted(&l, &stage, 4242, Some(1));
        let script = Script::staged(&l, &stage, vec![exits(0)]);

        // Act
        let (code, slept) = with_keeper(&l, &script, &RealFs, |k| keep(k, Entry::Adopt(Box::new(control)), &panics_on_start_bat_check));

        // Assert
        assert_eq!(code, 0);
        assert_eq!(stage.lines(), ["waited on 4242 with the mutex held", "control restart"]);
        assert_eq!(slept, [RESTART_AFTER]);
        let holding = KeeperRecord { control_pid: Some(4242), holds_control: true, ..fresh_record() };
        assert_eq!(*record.lock().unwrap(), Some(holding));
        assert_eq!(script.seen()[0].record.as_ref().and_then(|r| r.last_exit.clone()), last_exit(1, KeeperAction::Restarted));
        let log = log_of(&l);
        assert!(log.contains("Took over StreamLoop (process 4242) from the previous keeper."), "{log}");
        assert!(log.contains("StreamLoop stopped unexpectedly (exit code 1)."), "{log}");
    }

    #[test]
    fn an_adopting_keeper_waits_on_the_control_process_only_once_it_holds_the_mutex() {
        // Arrange: the old keeper lets go of the mutex at the new one's third look, and the control process has
        // exited meanwhile
        let (_dir, l) = install();
        let stage = Stage::default();
        let old = Mutex::new(NamedMutex::take(&instance::names(Some(&l.root)).keeper));
        let (control, _) = adopted(&l, &stage, 4242, Some(1));
        let script = Script::staged(&l, &stage, vec![exits(0)]);
        let looks = AtomicU32::new(0);
        let sleep = |d: Duration| {
            if d != MUTEX_CHECK_EVERY {
                return;
            }
            let record = KeeperRecord::read(&l.keeper_record).expect("the report");
            stage.note(format!("looked for the mutex, the record holding {:?}: {}", record.control_pid, record.holds_control));
            if looks.fetch_add(1, Ordering::SeqCst) == 2 {
                old.lock().unwrap().take();
            }
        };
        let k = Keeper { layout: &l, starter: &script, successor: &NoSuccessor, fs: &RealFs, sleep: &sleep, now: &at };

        // Act
        let code = keep(&k, Entry::Adopt(Box::new(control)), &panics_on_start_bat_check);

        // Assert: it reported before it held the mutex, waited on the control process only after, and acted on the
        // exit at once
        assert_eq!(code, 0);
        let looked = "looked for the mutex, the record holding Some(4242): true";
        assert_eq!(stage.lines(), [looked, looked, looked, "waited on 4242 with the mutex held", "control restart"]);
    }

    #[test]
    fn an_adopting_keeper_that_never_gets_the_mutex_leaves_the_control_process_alone() {
        // Arrange: the old keeper never lets go
        let (_dir, l) = install();
        let stage = Stage::default();
        let _old = NamedMutex::take(&instance::names(Some(&l.root)).keeper).expect("the old keeper's mutex");
        let (control, _) = adopted(&l, &stage, 4242, Some(1));
        let script = Script::staged(&l, &stage, vec![]);

        // Act
        let (code, slept) = with_keeper(&l, &script, &RealFs, |k| keep(k, Entry::Adopt(Box::new(control)), &panics_on_start_bat_check));

        // Assert
        assert_eq!(code, 0);
        assert_eq!(slept.iter().sum::<Duration>(), MUTEX_WAIT);
        assert!(stage.lines().is_empty(), "{:?}", stage.lines());
        let log = log_of(&l);
        assert!(log.contains("The previous keeper did not stop within 30 seconds, so this one stops and leaves StreamLoop to it."), "{log}");
    }

    #[test]
    fn after_waits_for_the_pid_then_starts_with_restart_and_skips_the_start_bat_check() {
        // Arrange: the control process `START.bat` ran is still closing, and `START.bat` itself still runs
        let (_dir, l) = install();
        let stage = Stage::default();
        let (previous, _) = adopted(&l, &stage, 4300, Some(0));
        let script = Script::staged(&l, &stage, vec![exits(0)]);

        // Act
        let (code, slept) = with_keeper(&l, &script, &RealFs, |k| keep(k, Entry::After(Some(Box::new(previous))), &|_| true));

        // Assert
        assert_eq!(code, 0);
        assert_eq!(stage.lines(), ["waited on 4300 with the mutex held", "control restart"]);
        assert!(slept.is_empty());
        let record = KeeperRecord::read(&l.keeper_record).expect("the record");
        assert!(!record.stood_down_for_start_bat);
        assert!(log_of(&l).contains("Waiting for StreamLoop (process 4300) to close before starting it again."), "{}", log_of(&l));
    }

    #[test]
    fn after_a_pid_that_ended_or_names_another_program_starts_with_restart_at_once() {
        // Arrange
        let (_dir, l) = install();
        let script = Script::new(&l, vec![exits(0)]);

        // Act
        let (code, slept) = with_keeper(&l, &script, &RealFs, |k| keep(k, Entry::After(None), &|_| true));

        // Assert
        assert_eq!(code, 0);
        assert_eq!(script.words(), [StartWord::Restart]);
        assert!(slept.is_empty());
    }

    #[test]
    fn the_keeper_takes_root_and_one_of_adopt_or_after() {
        // Act
        let plain = parse_keeper(&args(&[]));
        let adopt = parse_keeper(&args(&["--adopt", "4200", "--root", r"C:\SL"]));
        let after = parse_keeper(&args(&["--root", r"C:\SL", "--after", "4300"]));

        // Assert
        assert_eq!(plain, Ok(KeeperArgs { root: None, adopt: None, after: None }));
        assert_eq!(adopt, Ok(KeeperArgs { root: Some(r"C:\SL".into()), adopt: Some(4200), after: None }));
        assert_eq!(after, Ok(KeeperArgs { root: Some(r"C:\SL".into()), adopt: None, after: Some(4300) }));
    }

    #[test]
    fn the_keeper_refuses_unknown_flags_bad_pids_and_both_adopt_and_after() {
        for bad in [
            &["--bogus"][..],
            &["--root"],
            &["--adopt"],
            &["--adopt", "0"],
            &["--after", "abc"],
            &["--after", "-5"],
            &["--adopt", "1", "--after", "2"],
            &["4200"],
        ] {
            // Act
            let parsed = parse_keeper(&args(bad));

            // Assert
            assert_eq!(parsed, Err(USAGE.to_string()), "{bad:?}");
        }
    }

    #[test]
    fn keeper_main_refuses_bad_arguments_with_64() {
        // Act
        let codes = [args(&["--adopt", "1", "--after", "2"]), args(&["--after", "x"]), args(&["--bogus"])].map(keeper_main);

        // Assert
        assert_eq!(codes, [EXIT_USAGE; 3]);
    }

    #[test]
    fn a_root_naming_the_keepers_own_install_folder_is_not_a_dev_root() {
        // Arrange: an install with `app\`, a folder without it, and another install
        let install = tempfile::Builder::new().prefix("sl-keeper-root-").tempdir().unwrap();
        std::fs::create_dir(install.path().join("app")).unwrap();
        let bare = tempfile::Builder::new().prefix("sl-keeper-bare-").tempdir().unwrap();
        let other = tempfile::Builder::new().prefix("sl-keeper-other-").tempdir().unwrap();
        std::fs::create_dir(other.path().join("app")).unwrap();
        let shouted = PathBuf::from(install.path().to_string_lossy().to_uppercase());

        // Act
        let from_exe = dev_root(install.path(), true, install.path());
        let own = dev_root(install.path(), false, &shouted);
        let own_without_app = dev_root(bare.path(), false, bare.path());
        let elsewhere = dev_root(other.path(), false, install.path());

        // Assert
        assert_eq!(from_exe, None);
        assert_eq!(own, None);
        assert_eq!(own_without_app.as_deref(), Some(bare.path()));
        assert_eq!(elsewhere.as_deref(), Some(other.path()));
    }

    #[test]
    fn the_control_process_gets_its_word_the_keeper_flag_and_the_temp_folder() {
        // Arrange
        let exe = Path::new(r"C:\Temp\sl4 Ö (x)\streamloop.exe");

        // Act
        let install = control_command(exe, None, StartWord::Rollback);
        let dev = control_command(exe, Some(Path::new(r"D:\dev root")), StartWord::First);

        // Assert
        let argv = |c: &Command| c.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let env = |c: &Command, key: &str| c.get_envs().find(|(k, _)| *k == key).and_then(|(_, v)| v).map(|v| v.to_string_lossy().into_owned());
        assert_eq!(install.get_program(), exe.as_os_str());
        assert_eq!(argv(&install), ["control"]);
        assert_eq!(argv(&dev), ["control", "--root", r"D:\dev root"]);
        assert_eq!(env(&install, "STREAMLOOP_START").as_deref(), Some("rollback"));
        assert_eq!(env(&dev, "STREAMLOOP_START").as_deref(), Some("first"));
        assert_eq!(env(&install, "STREAMLOOP_KEEPER").as_deref(), Some("1"));
        assert_eq!(env(&install, "STREAMLOOP_FROM_APP"), None);
        assert_eq!(install.get_current_dir(), Some(std::env::temp_dir().as_path()));
    }

    #[test]
    fn the_new_keeper_is_started_from_the_installs_exe_with_root_and_adopt() {
        // Arrange
        let root = Path::new(r"C:\Temp\sl4 Ö (x)");

        // Act
        let c = successor_command(&root.join("streamloop.exe"), root, 5002);

        // Assert
        assert_eq!(c.get_program(), root.join("streamloop.exe").as_os_str());
        let argv: Vec<_> = c.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(argv, ["keeper", "--root", r"C:\Temp\sl4 Ö (x)", "--adopt", "5002"]);
        assert_eq!(c.get_current_dir(), Some(std::env::temp_dir().as_path()));
    }

    #[cfg(windows)]
    #[test]
    fn a_started_process_is_waited_on_for_at_most_the_timeout() {
        // Arrange: cmd.exe that exits 75 after about a second
        use std::os::windows::process::CommandExt;
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("cmd.exe");
        let mut c = procs::command(cmd);
        c.raw_arg("/d /c \"ping -n 2 127.0.0.1 >nul & exit 75\"").stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = Child(c.spawn().unwrap());

        // Act
        let early = child.wait_for(Duration::from_millis(50));
        let late = child.wait_for(Duration::from_secs(30));

        // Assert
        assert_eq!((early, late), (None, Some(Some(75))));
    }

    #[test]
    fn keeper_logs_older_than_7_days_are_removed() {
        // Arrange: a keeper log and the control process's log, both 8 days old
        let (_dir, l) = install();
        let old = SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
        let keeper_log = l.app_logs.join("keeper-2026-11-30.log");
        let control_log = l.app_logs.join("streamloop-2026-11-30.log");
        for file in [&keeper_log, &control_log] {
            put(file, "old");
            std::fs::File::options().write(true).open(file).unwrap().set_modified(old).unwrap();
        }
        let script = Script::new(&l, vec![exits(0)]);
        let now = SystemTime::now;
        let k = Keeper { layout: &l, starter: &script, successor: &NoSuccessor, fs: &RealFs, sleep: &|_| {}, now: &now };

        // Act
        run_loop(&k);

        // Assert
        assert!(!keeper_log.exists());
        assert!(control_log.exists());
    }
}
