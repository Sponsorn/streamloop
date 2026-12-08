//! `streamloop.exe keeper`: runs the control process and starts it again after it exits, as `START.bat` did, in a
//! process of its own with no console. After a crash it puts back an update that was not confirmed yet.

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

const USAGE: &str = "Usage: streamloop.exe keeper [--root DIR]";
const EXIT_USAGE: i32 = 64;
const EXIT_NO_ROOT: i32 = 1;
const EXIT_PORT_TAKEN: i32 = 2;
/// The wait before every restart, as `START.bat`'s.
const RESTART_AFTER: Duration = Duration::from_secs(10);
const LOG_PREFIX: &str = "keeper-";
const LOG_DAYS: u64 = 7;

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
}

/// What the loop works with, so tests can answer instead of the disk, the clock and the control process.
pub struct Keeper<'a> {
    pub layout: &'a Layout,
    pub starter: &'a dyn ControlStarter,
    pub fs: &'a dyn Fs,
    pub sleep: &'a dyn Fn(Duration),
    pub now: &'a dyn Fn() -> SystemTime,
}

/// 0 once the control process ended on purpose or another keeper runs the install, 2 when another StreamLoop holds
/// the port, 1 with no install root, 64 for bad arguments; `--adopt` and `--after` count as bad arguments.
pub fn keeper_main(args: Vec<String>) -> i32 {
    let parsed = match parse_keeper(&args) {
        Ok(parsed) if parsed.adopt.is_none() && parsed.after.is_none() => parsed,
        _ => {
            eprintln!("{USAGE}");
            return EXIT_USAGE;
        }
    };
    let exe_dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)).unwrap_or_default();
    let env_root = std::env::var_os("STREAMLOOP_ROOT").filter(|v| !v.is_empty()).map(PathBuf::from);
    let root = match install_root(parsed.root.as_deref(), &exe_dir, env_root.as_deref()) {
        Ok(root) => root,
        Err(why) => {
            eprintln!("{why}");
            return EXIT_NO_ROOT;
        }
    };
    // The app hashes this same full path into the install's lock names.
    let dir = crate::ui_mode::full_path(root.dir);
    let layout = Layout::new(&dir);
    let starter = ControlExe { exe: layout.exe.clone(), dev_root: (!root.from_exe).then(|| dir.clone()) };
    let keeper = Keeper { layout: &layout, starter: &starter, fs: &RealFs, sleep: &std::thread::sleep, now: &SystemTime::now };
    keep(&keeper, &start_bat::running)
}

/// One keeper per install: a second one exits 0 at once and leaves the record alone. Beside a running `START.bat` the
/// keeper records that it stood down and exits 0. Otherwise it runs the loop.
pub fn keep(k: &Keeper<'_>, start_bat_running: &dyn Fn(&Path) -> bool) -> i32 {
    let Some(_held) = NamedMutex::take(&instance::names(Some(&k.layout.root)).keeper) else {
        return 0;
    };
    if start_bat_running(&k.layout.root) {
        save(k, &KeeperRecord { stood_down_for_start_bat: true, ..fresh_record() });
        log(k, "START.bat is already running StreamLoop from this folder, so it was not started a second time.");
        return 0;
    }
    run_loop(k)
}

/// Starts the control process, waits for it and starts it again, until it ends on purpose: 0 then, or 2 when another
/// StreamLoop holds the port.
pub fn run_loop(k: &Keeper<'_>) -> i32 {
    let mut record = fresh_record();
    let mut word = StartWord::First;
    loop {
        if update_files::restore_cut_off_exe(k.fs, k.layout) {
            log(k, "[RECOVER] An update was cut off before it finished, so the previous version is back.");
        }
        let code = match k.starter.start(word) {
            Ok(mut control) => {
                let pid = control.pid();
                record.control_pid = Some(pid);
                record.holds_control = true;
                save(k, &record);
                log(k, &started_line(word, pid));
                let code = control.wait();
                log(k, &exit_line(code));
                code
            }
            Err(e) => {
                log(k, &format!("StreamLoop could not be started ({e})."));
                None
            }
        };
        record.control_pid = None;
        record.holds_control = false;
        let action = match after_exit(code) {
            Next::End(action) => action,
            Next::Restart { check_rollback: true } if roll_back_after_crash(k) => KeeperAction::RolledBack,
            Next::Restart { .. } => KeeperAction::Restarted,
        };
        record.last_exit = Some(LastExit { code, at: iso((k.now)()), action });
        save(k, &record);
        word = match action {
            KeeperAction::Ended => return 0,
            KeeperAction::PortTaken => return EXIT_PORT_TAKEN,
            KeeperAction::RolledBack => StartWord::Rollback,
            KeeperAction::Restarted => StartWord::Restart,
        };
        log(k, "Starting StreamLoop again in 10 seconds.");
        (k.sleep)(RESTART_AFTER);
    }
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
    use std::sync::atomic::{AtomicBool, Ordering};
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

    /// What the keeper's install looked like when it started the control process, and while it ran.
    #[derive(Debug, Clone)]
    struct Seen {
        word: StartWord,
        exe: Option<String>,
        landed: bool,
        record: Option<KeeperRecord>,
        running: Option<KeeperRecord>,
    }

    /// Control processes that each do something to the install while they run and then exit with their code.
    struct Script {
        layout: Layout,
        runs: Mutex<VecDeque<(Option<i32>, During)>>,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Script {
        fn new(l: &Layout, runs: Vec<(Option<i32>, During)>) -> Script {
            Script { layout: l.clone(), runs: Mutex::new(runs.into()), seen: Arc::default() }
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }

        fn words(&self) -> Vec<StartWord> {
            self.seen().iter().map(|s| s.word).collect()
        }
    }

    fn exits(code: i32) -> (Option<i32>, During) {
        (Some(code), Box::new(|_| {}))
    }

    fn exits_after(code: i32, during: impl FnOnce(&Layout) + Send + 'static) -> (Option<i32>, During) {
        (Some(code), Box::new(during))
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
    }

    impl ControlStarter for Script {
        fn start(&self, word: StartWord) -> io::Result<Box<dyn Running>> {
            let l = &self.layout;
            let mut seen = self.seen.lock().unwrap();
            seen.push(Seen { word, exe: text(&l.exe), landed: l.landed.exists(), record: KeeperRecord::read(&l.keeper_record), running: None });
            let pid = 5000 + seen.len() as u32;
            drop(seen);
            let (code, during) = self.runs.lock().unwrap().pop_front().expect("a start past the end of the script");
            Ok(Box::new(Scripted { pid, code, during: Some(during), layout: l.clone(), seen: self.seen.clone() }))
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
        let k = Keeper { layout: l, starter: script, fs, sleep: &sleep, now: &at };
        let out = f(&k);
        (out, slept.into_inner().unwrap())
    }

    fn log_of(l: &Layout) -> String {
        text(&l.app_logs.join(format!("keeper-{}.log", time::local_date(at())))).unwrap_or_default()
    }

    fn last_exit(code: i32, action: KeeperAction) -> Option<LastExit> {
        Some(LastExit { code: Some(code), at: time::iso(1_796_000_000_000), action })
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
        let k = Keeper { layout: &l, starter: &starter, fs: &RealFs, sleep: &sleep, now: &at };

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
        let (code, slept) = with_keeper(&l, &script, &RealFs, |k| keep(k, &|_| panic!("a second keeper looked for START.bat")));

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
            keep(k, &|root| {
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
    fn keeper_main_refuses_adopt_and_after_with_64() {
        // Act
        let codes = [args(&["--adopt", "4200"]), args(&["--after", "4200"]), args(&["--bogus"])].map(keeper_main);

        // Assert
        assert_eq!(codes, [EXIT_USAGE; 3]);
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
        let k = Keeper { layout: &l, starter: &script, fs: &RealFs, sleep: &|_| {}, now: &now };

        // Act
        run_loop(&k);

        // Assert
        assert!(!keeper_log.exists());
        assert!(control_log.exists());
    }
}
