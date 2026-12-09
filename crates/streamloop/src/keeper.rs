//! `streamloop.exe keeper`: runs the control process and starts it again after it exits, as `START.bat` did, in a
//! process of its own with no console. After a crash it puts back an update that was not confirmed yet. Once an update
//! is confirmed it hands the running control process over to a keeper started from the new exe, since a landing
//! renamed its own exe to `streamloop.exe.old`.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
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
const SUPERVISOR_PORT: u16 = 4417;
/// How long the supervisor gets to let go of its port after the shutdown, as in the control process's landing.
const SUPERVISOR_STOP_WAIT: Duration = Duration::from_secs(20);
const SUPERVISOR_CHECK_EVERY: Duration = Duration::from_millis(500);
const SUPERVISOR_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const SUPERVISOR_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const STOPPING_THE_STREAM: &str = "Stopping the stream of the updated StreamLoop, so the previous version's files can be put back.";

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
    fn running(&mut self) -> bool;
    /// Ends it if it still runs, and waits until it has.
    fn end(&mut self);
}

/// Whatever answers on the supervisor's port, which the rollback after a crash stops first.
pub trait SupervisorPort {
    fn answers(&self) -> bool;
    /// Asks it to shut down, as the control process does.
    fn shut_down(&self) -> io::Result<()>;
}

/// What the loop works with, so tests can answer instead of the disk, the clock, the control process, the keeper a
/// hand-over starts and the supervisor.
pub struct Keeper<'a> {
    pub layout: &'a Layout,
    pub starter: &'a dyn ControlStarter,
    /// `None` on a dev root, where the keeper never hands over (see `successor_for`).
    pub successor: Option<&'a dyn SuccessorStarter>,
    pub fs: &'a dyn Fs,
    pub supervisor: &'a dyn SupervisorPort,
    pub sleep: &'a dyn Fn(Duration),
    pub now: &'a dyn Fn() -> SystemTime,
}

/// How the keeper came to run.
pub enum Entry {
    /// Plain `keeper`: stands down beside a running `START.bat`, else starts the control process with `first`.
    Fresh,
    /// `--after PID`: waits for that control process to end, then starts one with `restart`. `None` when it has ended
    /// already or the PID names another program now. It skips the `START.bat` check, since it takes over from the
    /// `START.bat` that ran that control process. An exit 2 of its first control process counts as a crash: the one it
    /// could not wait on may still hold the port, and once that one ends nothing else would start StreamLoop.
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
        successor: successor_for(starter.dev_root.as_deref(), &successor),
        fs: &RealFs,
        supervisor: &LocalSupervisor(SUPERVISOR_PORT),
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
    let own_install = from_exe || (streamloop_common::paths::same_path(dir, exe_dir) && dir.join("app").is_dir());
    (!own_install).then(|| dir.to_path_buf())
}

/// The keeper a hand-over starts, or none on a dev root, whose keeper runs from no file in the root.
pub fn successor_for<'a>(dev_root: Option<&Path>, successor: &'a dyn SuccessorStarter) -> Option<&'a dyn SuccessorStarter> {
    dev_root.is_none().then_some(successor)
}

/// One keeper per install: a second one exits 0 at once and leaves the record alone. Beside a running `START.bat` a
/// fresh keeper records that it stood down and exits 0. Otherwise it runs the loop; an adopting keeper first waits for
/// the old one to let go of the install (see `adopt`).
pub fn keep(k: &Keeper<'_>, entry: Entry, start_bat_running: &dyn Fn(&Path) -> bool) -> i32 {
    let mutex = instance::names(Some(&k.layout.root)).keeper;
    match entry {
        Entry::Adopt(control) => adopt(k, &mutex, control),
        Entry::After(previous) => {
            let Some(_held) = NamedMutex::take(&mutex) else {
                return 0;
            };
            if let Some(mut previous) = previous {
                log(k, &format!("Waiting for StreamLoop (process {}) to close before starting it again.", previous.pid()));
                previous.wait();
            }
            run_from(k, Run::Start(StartWord::Restart), true)
        }
        Entry::Fresh => {
            let Some(_held) = NamedMutex::take(&mutex) else {
                return 0;
            };
            if start_bat_running(&k.layout.root) {
                save(k, &KeeperRecord { stood_down_for_start_bat: true, ..fresh_record() });
                log(k, "START.bat is already running StreamLoop from this folder, so it was not started a second time.");
                return 0;
            }
            run_loop(k)
        }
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
            return run_from(k, Run::Adopt(control), false);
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
    run_from(k, Run::Start(StartWord::First), false)
}

/// A run of the loop: a control process to start, or the one an old keeper handed over.
enum Run {
    Start(StartWord),
    Adopt(Box<dyn Running>),
}

/// `first_exit_2_is_a_crash`: see `Entry::After`.
fn run_from(k: &Keeper<'_>, first: Run, first_exit_2_is_a_crash: bool) -> i32 {
    let mut record = fresh_record();
    let mut handover = Handover::default();
    let mut run = first;
    let mut exit_2_is_a_crash = first_exit_2_is_a_crash;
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
        let next = match after_exit(code) {
            Next::End(KeeperAction::PortTaken) if exit_2_is_a_crash => Next::Restart { check_rollback: true },
            next => next,
        };
        exit_2_is_a_crash = false;
        let action = match next {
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
    let Some(successor) = k.successor.filter(|_| handover.pending) else {
        return Outcome::Exited(control.wait());
    };
    loop {
        if let Some(code) = control.wait_for(HANDOVER_CHECK_EVERY) {
            return Outcome::Exited(code);
        }
        let landed = k.fs.exists(&k.layout.landed);
        if !handover_due(landed, true, handover.pending) || handover.next_try.is_some_and(|at| (k.now)() < at) {
            continue;
        }
        match hand_over(k, successor, control, record) {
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
/// A new keeper that exits ends the attempt at once. A control process that exits first is this keeper's to act on,
/// after it ends the new one, which cannot have acted without the mutex.
fn hand_over(k: &Keeper<'_>, successor: &dyn SuccessorStarter, control: &mut dyn Running, record: &KeeperRecord) -> Attempt {
    let pid = control.pid();
    let mut next = match successor.start(pid) {
        Ok(next) => next,
        Err(e) => return Attempt::Failed(format!("The new keeper could not be started ({e})")),
    };
    let next_pid = next.pid();
    log(k, &format!("StreamLoop (process {pid}) is running again after its restart, so a new keeper (process {next_pid}) started from the current streamloop.exe takes it over."));
    let deadline = (k.now)() + REPORT_WITHIN;
    loop {
        let report = reported(k, next_pid, pid);
        // Asked after the read, so a report counts only from a keeper still there to take the mutex.
        if !next.running() {
            save(k, record);
            return Attempt::Failed("The new keeper stopped before it took over StreamLoop".into());
        }
        if report {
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
    stop_supervisor(k);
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

/// The new version's supervisor may still run and hold a part open (a feeder airing the slate), and Windows refuses to
/// rename a file held open. It is asked to shut down and gets 20 s to let go of its port; one still up is left, since a
/// rename it refuses is undone and the next crash tries again.
fn stop_supervisor(k: &Keeper<'_>) {
    if !k.supervisor.answers() {
        return;
    }
    log(k, STOPPING_THE_STREAM);
    if let Err(e) = k.supervisor.shut_down() {
        log(k, &format!("[WARN] The stream could not be asked to stop ({e}), so the previous version is put back anyway."));
        return;
    }
    let mut waited = Duration::ZERO;
    while k.supervisor.answers() {
        if waited >= SUPERVISOR_STOP_WAIT {
            log(k, "[WARN] The stream was still running 20 seconds later, so the previous version is put back anyway.");
            return;
        }
        (k.sleep)(SUPERVISOR_CHECK_EVERY);
        waited += SUPERVISOR_CHECK_EVERY;
    }
    log(k, "The stream has stopped.");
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

    fn running(&mut self) -> bool {
        matches!(self.try_wait(), Ok(None))
    }

    fn end(&mut self) {
        let _ = self.kill();
        let _ = self.wait();
    }
}

/// The supervisor on `127.0.0.1:PORT`, asked as the control process asks it: its own loopback address as Host and no
/// Origin, either of which it would refuse.
pub struct LocalSupervisor(pub u16);

impl LocalSupervisor {
    fn connect(&self) -> io::Result<TcpStream> {
        TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.0)), SUPERVISOR_CONNECT_TIMEOUT)
    }
}

impl SupervisorPort for LocalSupervisor {
    fn answers(&self) -> bool {
        self.connect().is_ok()
    }

    fn shut_down(&self) -> io::Result<()> {
        let mut stream = self.connect()?;
        stream.set_read_timeout(Some(SUPERVISOR_REPLY_TIMEOUT))?;
        stream.set_write_timeout(Some(SUPERVISOR_REPLY_TIMEOUT))?;
        let port = self.0;
        write!(stream, "POST /shutdown HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}")?;
        let mut reply = Vec::new();
        let mut chunk = [0u8; 256];
        while !reply.windows(2).any(|w| w == b"\r\n") {
            match stream.read(&mut chunk)? {
                0 => break,
                n => reply.extend_from_slice(&chunk[..n]),
            }
        }
        let status = String::from_utf8_lossy(&reply).lines().next().unwrap_or_default().to_string();
        if status.split_whitespace().nth(1) == Some("200") {
            Ok(())
        } else {
            Err(io::Error::other(format!("it answered {status:?}")))
        }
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
mod tests;
