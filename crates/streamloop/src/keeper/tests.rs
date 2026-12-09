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
    /// Has exited by the time the old keeper first looks, after its report when it reports.
    exits: bool,
    /// Writes a report holding another control process, as a stale record would read.
    reports_another_control: bool,
    fails_to_start: bool,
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
        if does.fails_to_start {
            self.stage.note("a keeper could not be started".into());
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        let pid = 7001 + self.started.fetch_add(1, Ordering::SeqCst);
        self.stage.note(format!("keeper {pid} started for {control_pid}"));
        if does.reports {
            report(pid, control_pid).write(&self.layout.keeper_record).unwrap();
        }
        if does.reports_another_control {
            report(pid, control_pid + 1000).write(&self.layout.keeper_record).unwrap();
        }
        if let Some(code) = does.control_exits {
            self.stage.exit_with(Some(code));
        }
        let late = does.reports_as_ended;
        Ok(Box::new(NewKeeper { pid, control_pid, late, exited: does.exits, layout: self.layout.clone(), stage: self.stage.clone() }))
    }
}

struct NewKeeper {
    pid: u32,
    control_pid: u32,
    late: bool,
    exited: bool,
    layout: Layout,
    stage: Stage,
}

impl Successor for NewKeeper {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn running(&mut self) -> bool {
        !self.exited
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

/// A supervisor port where nothing answers.
struct NoSupervisor;

impl SupervisorPort for NoSupervisor {
    fn answers(&self) -> bool {
        false
    }

    fn shut_down(&self) -> io::Result<()> {
        panic!("nothing answered, so nothing is asked to shut down")
    }
}

/// A supervisor that answers until the keeper has slept `stops_after` since its shutdown, or never.
struct ScriptedSupervisor {
    stops_after: Option<Duration>,
    slept_since_shutdown: Mutex<Option<Duration>>,
    /// The exe each shutdown found in place, so a test can tell whether it came before the swap.
    shutdowns: Mutex<Vec<Option<String>>>,
    exe: PathBuf,
}

impl ScriptedSupervisor {
    fn new(l: &Layout, stops_after: Option<Duration>) -> ScriptedSupervisor {
        ScriptedSupervisor { stops_after, slept_since_shutdown: Mutex::new(None), shutdowns: Mutex::new(Vec::new()), exe: l.exe.clone() }
    }

    fn slept(&self, d: Duration) {
        if let Some(slept) = self.slept_since_shutdown.lock().unwrap().as_mut() {
            *slept += d;
        }
    }
}

impl SupervisorPort for ScriptedSupervisor {
    fn answers(&self) -> bool {
        match (*self.slept_since_shutdown.lock().unwrap(), self.stops_after) {
            (Some(slept), Some(after)) => slept < after,
            _ => true,
        }
    }

    fn shut_down(&self) -> io::Result<()> {
        self.shutdowns.lock().unwrap().push(text(&self.exe));
        *self.slept_since_shutdown.lock().unwrap() = Some(Duration::ZERO);
        Ok(())
    }
}

/// Runs `f` on a keeper of `l` with `script` and `fs`, the clock stopped at `at()`; also returns the waits.
fn with_keeper<R>(l: &Layout, script: &Script, fs: &dyn Fs, f: impl FnOnce(&Keeper<'_>) -> R) -> (R, Vec<Duration>) {
    with_supervisor(l, script, fs, &NoSupervisor, &|_| {}, f)
}

/// `with_keeper` with `supervisor` on the supervisor's port; `on_sleep` hears every wait.
fn with_supervisor<R>(
    l: &Layout,
    script: &Script,
    fs: &dyn Fs,
    supervisor: &dyn SupervisorPort,
    on_sleep: &dyn Fn(Duration),
    f: impl FnOnce(&Keeper<'_>) -> R,
) -> (R, Vec<Duration>) {
    let slept = Mutex::new(Vec::new());
    let sleep = |d: Duration| {
        slept.lock().unwrap().push(d);
        on_sleep(d);
    };
    let k = Keeper { layout: l, starter: script, successor: Some(&NoSuccessor), fs, supervisor, sleep: &sleep, now: &at };
    let out = f(&k);
    (out, slept.into_inner().unwrap())
}

/// Runs `f` on a keeper of `l` with `script` and `successors`, on the script's stage clock; also returns the waits.
fn with_stage<R>(l: &Layout, script: &Script, successors: Option<&dyn SuccessorStarter>, f: impl FnOnce(&Keeper<'_>) -> R) -> (R, Vec<Duration>) {
    let stage = script.stage.clone();
    let slept = Mutex::new(Vec::new());
    let sleep = |d: Duration| {
        slept.lock().unwrap().push(d);
        stage.advance(d);
    };
    let now = || stage.now();
    let k = Keeper { layout: l, starter: script, successor: successors, fs: &RealFs, supervisor: &NoSupervisor, sleep: &sleep, now: &now };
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

/// Holds `path` open without delete sharing, so Windows refuses to rename it, as an ffmpeg airing the slate does.
#[cfg(windows)]
fn hold(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path).unwrap()
}

/// What a supervisor on a local port was asked: the head of its shutdown request, and the exe in place when it came.
#[derive(Default)]
struct Asked {
    request: Option<String>,
    exe: Option<String>,
}

/// A supervisor on `listener` that holds `held` open until `POST /shutdown` arrives, then lets go of the file and of
/// its port and answers 200. Connections that only look whether it answers are let go. It gives up after 30 s.
#[cfg(windows)]
fn supervisor_holding(listener: std::net::TcpListener, held: std::fs::File, exe: PathBuf, asked: Arc<Mutex<Asked>>) {
    use std::io::Read;
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < until {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 512];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            if !request.starts_with("POST /shutdown ") {
                continue;
            }
            *asked.lock().unwrap() = Asked { request: Some(request), exe: text(&exe) };
            drop(held);
            drop(listener);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"accepted\":true}");
            return;
        }
    });
}

#[cfg(windows)]
#[test]
fn a_crash_rollback_shuts_the_supervisor_down_before_it_puts_back_a_part_the_supervisor_holds() {
    // Arrange: the new version's supervisor answers on a local port and holds the new part open until it is shut down
    let (_dir, l) = install();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = Arc::new(Mutex::new(Asked::default()));
    let seen = asked.clone();
    let crash = move |l: &Layout| supervisor_holding(listener, hold(&l.part(PART)), l.exe.clone(), seen);
    let script = Script::new(&l, vec![exits_after(75, land), exits_after(1, crash), exits(0)]);

    // Act
    let (ended, _) = with_supervisor(&l, &script, &RealFs, &LocalSupervisor(port), &|_| {}, run_loop);

    // Assert: asked as the control process asks, before the swap, and every file is back
    assert_eq!(ended, 0);
    assert_eq!(script.words(), [StartWord::First, StartWord::Restart, StartWord::Rollback]);
    let asked = asked.lock().unwrap();
    let request = asked.request.clone().expect("the supervisor was asked to shut down");
    assert!(request.contains(&format!("\r\nHost: 127.0.0.1:{port}\r\n")), "{request}");
    assert!(!request.to_ascii_lowercase().contains("\r\norigin:"), "{request}");
    assert_eq!(asked.exe.as_deref(), Some("new exe"), "asked before the swap");
    assert_eq!(text(&l.exe).as_deref(), Some("old exe"));
    assert_eq!(text(&l.part(PART)).as_deref(), Some("old part"));
    assert_eq!(text(&Layout::bad_of(&l.part(PART))).as_deref(), Some("new part"));
    assert_eq!(LandedRecord::read(&l.rolled_back), Some(landed(false)));
    let log = log_of(&l);
    for line in [STOPPING_THE_STREAM, "The stream has stopped.", "[RECOVER]"] {
        assert!(log.contains(line), "{line} is missing from:\n{log}");
    }
}

#[test]
fn a_crash_rollback_waits_for_the_stream_to_stop_before_the_swap() {
    // Arrange: the new version's supervisor lets go of its port 1.5 s after the shutdown
    let (_dir, l) = install();
    let sup = ScriptedSupervisor::new(&l, Some(Duration::from_millis(1500)));
    let script = Script::new(&l, vec![exits_after(75, land), exits(1), exits(0)]);

    // Act
    let (ended, slept) = with_supervisor(&l, &script, &RealFs, &sup, &|d| sup.slept(d), run_loop);

    // Assert
    assert_eq!(ended, 0);
    assert_eq!(script.words(), [StartWord::First, StartWord::Restart, StartWord::Rollback]);
    assert_eq!(*sup.shutdowns.lock().unwrap(), [Some("new exe".to_string())], "asked once, before the swap");
    assert_eq!(slept, [RESTART_AFTER, SUPERVISOR_CHECK_EVERY, SUPERVISOR_CHECK_EVERY, SUPERVISOR_CHECK_EVERY, RESTART_AFTER]);
    assert_eq!(text(&l.exe).as_deref(), Some("old exe"));
    assert!(log_of(&l).contains("The stream has stopped."), "{}", log_of(&l));
}

#[test]
fn a_stream_still_up_20_s_after_the_shutdown_is_left_and_the_rollback_goes_on() {
    // Arrange: the new version's supervisor never lets go of its port
    let (_dir, l) = install();
    let sup = ScriptedSupervisor::new(&l, None);
    let script = Script::new(&l, vec![exits_after(75, land), exits(1), exits(0)]);

    // Act
    let (ended, slept) = with_supervisor(&l, &script, &RealFs, &sup, &|d| sup.slept(d), run_loop);

    // Assert
    assert_eq!(ended, 0);
    assert_eq!(script.words(), [StartWord::First, StartWord::Restart, StartWord::Rollback]);
    assert_eq!(slept.iter().filter(|d| **d == SUPERVISOR_CHECK_EVERY).count(), 40, "{slept:?}");
    assert_eq!(text(&l.exe).as_deref(), Some("old exe"));
    let log = log_of(&l);
    assert!(log.contains("[WARN] The stream was still running 20 seconds later, so the previous version is put back anyway."), "{log}");
    assert!(log.contains("[RECOVER]"), "{log}");
}

#[test]
fn a_crash_with_nothing_on_the_supervisors_port_rolls_back_without_a_wait() {
    // Arrange
    let (_dir, l) = install();
    let script = Script::new(&l, vec![exits_after(75, land), exits(1), exits(0)]);

    // Act: NoSupervisor panics on a shutdown
    let (ended, slept) = with_keeper(&l, &script, &RealFs, run_loop);

    // Assert
    assert_eq!(ended, 0);
    assert_eq!(slept, [RESTART_AFTER, RESTART_AFTER]);
    assert!(!log_of(&l).contains(STOPPING_THE_STREAM), "{}", log_of(&l));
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
    let k = Keeper { layout: &l, starter: &starter, successor: Some(&NoSuccessor), fs: &RealFs, supervisor: &NoSupervisor, sleep: &sleep, now: &at };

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
    let (ended, _) = with_stage(&l, &script, Some(&successors), run_loop);

    // Assert: handed over once `landed` was gone, and the new keeper's report left as it wrote it
    assert_eq!(ended, 0);
    assert_eq!(stage.lines(), ["control first", "control restart", "keeper 7001 started for 5002"]);
    let confirmed = stage.when("control restart") + CONFIRM;
    let began = stage.when("keeper 7001 started for 5002");
    assert!(began >= confirmed && began <= confirmed + HANDOVER_CHECK_EVERY, "{began:?} against {confirmed:?}");
    assert_eq!(KeeperRecord::read(&l.keeper_record), Some(report(7001, 5002)));
    let log = log_of(&l);
    assert!(log.contains("StreamLoop (process 5002) is running again after its restart, so a new keeper (process 7001) started from the current streamloop.exe takes it over."), "{log}");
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
    let (ended, _) = with_stage(&l, &script, Some(&successors), run_loop);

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
    let (ended, _) = with_stage(&l, &script, Some(&successors), run_loop);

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
    let (ended, _) = with_stage(&l, &script, Some(&successors), run_loop);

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
    let (ended, _) = with_stage(&l, &script, Some(&successors), run_loop);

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
    let (ended, _) = with_stage(&l, &script, Some(&NoSuccessor), run_loop);

    // Assert
    assert_eq!(ended, 0);
    assert_eq!(stage.lines(), ["control first"]);
}

#[test]
fn a_keeper_on_a_dev_root_never_hands_over() {
    // Arrange: the test hook's exit 75, and the restarted control process closed 5 minutes into its run
    let (_dir, l) = install();
    let stage = Stage::default();
    let closes = Plan::Held(Box::new(|stage: &Stage| stage.after(Duration::from_secs(300), |_, s| s.exit_with(Some(0)))));
    let script = Script::staged(&l, &stage, vec![exits(75), closes]);
    let successors = Successors::new(&l, &stage, vec![Does { reports: true, ..Default::default() }]);
    let dev_root = l.root.clone();

    // Act
    let (ended, _) = with_stage(&l, &script, successor_for(Some(&dev_root), &successors), run_loop);

    // Assert
    assert_eq!(ended, 0);
    assert_eq!(stage.lines(), ["control first", "control restart"]);
    assert!(successor_for(None, &successors).is_some(), "an install's keeper hands over");
}

#[test]
fn a_report_from_a_new_keeper_that_has_exited_is_not_taken() {
    // Arrange: the first new keeper reports and exits before it takes the mutex, the second stays
    let (_dir, l) = install();
    let stage = Stage::default();
    let notes_the_record = held(|stage| {
        stage.after(Duration::from_secs(120), |l, s| {
            let keeper = KeeperRecord::read(&l.keeper_record).map(|r| r.keeper_pid);
            s.note(format!("the record names keeper {keeper:?}"));
        });
    });
    let script = Script::staged(&l, &stage, vec![exits_after(75, land), notes_the_record]);
    let successors = Successors::new(&l, &stage, vec![Does { reports: true, exits: true, ..Default::default() }, Does { reports: true, ..Default::default() }]);

    // Act
    let (ended, _) = with_stage(&l, &script, Some(&successors), run_loop);

    // Assert: this keeper's record back after the first try, and the second try handed over 10 minutes later
    assert_eq!(ended, 0);
    let record_line = format!("the record names keeper Some({})", std::process::id());
    assert_eq!(
        stage.lines(),
        ["control first", "control restart", "keeper 7001 started for 5002", record_line.as_str(), "keeper 7002 started for 5002"]
    );
    let gap = stage.when("keeper 7002 started for 5002") - stage.when("keeper 7001 started for 5002");
    assert!(gap >= HANDOVER_RETRY_AFTER && gap <= HANDOVER_RETRY_AFTER + HANDOVER_CHECK_EVERY, "{gap:?}");
    assert_eq!(KeeperRecord::read(&l.keeper_record), Some(report(7002, 5002)));
    let retry = clock_time(at() + stage.when("keeper 7001 started for 5002") + HANDOVER_RETRY_AFTER);
    let log = log_of(&l);
    assert!(log.contains(&format!("The new keeper stopped before it took over StreamLoop, so this keeper keeps StreamLoop and tries again at {retry}.")), "{log}");
}

#[test]
fn a_new_keeper_that_exits_without_a_report_ends_the_attempt_at_once() {
    // Arrange: the first new keeper exits at once without a report, the second reports
    let (_dir, l) = install();
    let stage = Stage::default();
    let script = Script::staged(&l, &stage, vec![exits_after(75, land), confirming()]);
    let successors = Successors::new(&l, &stage, vec![Does { exits: true, ..Default::default() }, Does { reports: true, ..Default::default() }]);

    // Act
    let (ended, _) = with_stage(&l, &script, Some(&successors), run_loop);

    // Assert: no 10 s wait and no end of a keeper that is gone, and the retry 10 minutes after the first start
    assert_eq!(ended, 0);
    assert_eq!(stage.lines(), ["control first", "control restart", "keeper 7001 started for 5002", "keeper 7002 started for 5002"]);
    let gap = stage.when("keeper 7002 started for 5002") - stage.when("keeper 7001 started for 5002");
    assert!(gap >= HANDOVER_RETRY_AFTER && gap <= HANDOVER_RETRY_AFTER + HANDOVER_CHECK_EVERY, "{gap:?}");
    let log = log_of(&l);
    assert!(log.contains("The new keeper stopped before it took over StreamLoop, so this keeper keeps StreamLoop and tries again at "), "{log}");
}

#[test]
fn a_stale_record_naming_another_control_process_is_not_taken_as_a_report() {
    // Arrange: the first new keeper's record holds another control process, the second one reports
    let (_dir, l) = install();
    let stage = Stage::default();
    let script = Script::staged(&l, &stage, vec![exits_after(75, land), confirming()]);
    let successors = Successors::new(&l, &stage, vec![Does { reports_another_control: true, ..Default::default() }, Does { reports: true, ..Default::default() }]);

    // Act
    let (ended, _) = with_stage(&l, &script, Some(&successors), run_loop);

    // Assert: the first one ended after the full 10 s, the second handed over to
    assert_eq!(ended, 0);
    assert_eq!(
        stage.lines(),
        ["control first", "control restart", "keeper 7001 started for 5002", "keeper 7001 ended", "keeper 7002 started for 5002"]
    );
    let waited = stage.when("keeper 7001 ended") - stage.when("keeper 7001 started for 5002");
    assert!(waited >= REPORT_WITHIN && waited <= REPORT_WITHIN + REPORT_CHECK_EVERY, "{waited:?}");
    assert_eq!(KeeperRecord::read(&l.keeper_record), Some(report(7002, 5002)));
}

#[test]
fn a_new_keeper_that_cannot_be_started_is_tried_again_10_minutes_later() {
    // Arrange: the first start of a new keeper fails, the second one reports
    let (_dir, l) = install();
    let stage = Stage::default();
    let script = Script::staged(&l, &stage, vec![exits_after(75, land), confirming()]);
    let successors = Successors::new(&l, &stage, vec![Does { fails_to_start: true, ..Default::default() }, Does { reports: true, ..Default::default() }]);

    // Act
    let (ended, _) = with_stage(&l, &script, Some(&successors), run_loop);

    // Assert
    assert_eq!(ended, 0);
    assert_eq!(stage.lines(), ["control first", "control restart", "a keeper could not be started", "keeper 7001 started for 5002"]);
    let gap = stage.when("keeper 7001 started for 5002") - stage.when("a keeper could not be started");
    assert!(gap >= HANDOVER_RETRY_AFTER && gap <= HANDOVER_RETRY_AFTER + HANDOVER_CHECK_EVERY, "{gap:?}");
    let retry = clock_time(at() + stage.when("a keeper could not be started") + HANDOVER_RETRY_AFTER);
    let log = log_of(&l);
    assert!(log.contains("The new keeper could not be started ("), "{log}");
    assert!(log.contains(&format!("), so this keeper keeps StreamLoop and tries again at {retry}.")), "{log}");
}

#[test]
fn adopt_that_cannot_open_the_pid_writes_no_record_and_exits_1() {
    // Arrange: an install, and a PID that is this test's own, which runs no `ROOT\streamloop.exe`
    let (_dir, l) = install();
    let pid = std::process::id().to_string();
    let root = l.root.to_string_lossy().into_owned();

    // Act
    let code = keeper_main(args(&["--root", &root, "--adopt", &pid]));

    // Assert
    assert_eq!(code, EXIT_FAILED);
    assert!(!l.keeper_record.exists());
    let log = log_of(&l);
    assert!(log.contains(&format!("Could not take over StreamLoop (process {pid}): ")), "{log}");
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
    let k = Keeper { layout: &l, starter: &script, successor: Some(&NoSuccessor), fs: &RealFs, supervisor: &NoSupervisor, sleep: &sleep, now: &at };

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
fn after_a_first_exit_2_is_a_crash_and_the_control_process_starts_again_10_s_later() {
    // Arrange: the control process `START.bat` ran still held the port when this keeper's first one started
    let (_dir, l) = install();
    let script = Script::new(&l, vec![exits(2), exits(0)]);

    // Act
    let (code, slept) = with_keeper(&l, &script, &RealFs, |k| keep(k, Entry::After(None), &|_| true));

    // Assert
    assert_eq!(code, 0);
    assert_eq!(script.words(), [StartWord::Restart, StartWord::Restart]);
    assert_eq!(slept, [RESTART_AFTER]);
    let at_the_second_start = script.seen()[1].record.clone();
    assert_eq!(exit_of(at_the_second_start.as_ref()), Some((Some(2), KeeperAction::Restarted)));
    assert!(!at_the_second_start.unwrap().deliberate_end());
}

#[test]
fn after_a_later_exit_2_ends_the_keeper_as_usual() {
    // Arrange
    let (_dir, l) = install();
    let script = Script::new(&l, vec![exits(2), exits(2)]);

    // Act
    let (code, slept) = with_keeper(&l, &script, &RealFs, |k| keep(k, Entry::After(None), &|_| true));

    // Assert
    assert_eq!(code, 2);
    assert_eq!(script.words(), [StartWord::Restart, StartWord::Restart]);
    assert_eq!(slept, [RESTART_AFTER]);
    let record = KeeperRecord::read(&l.keeper_record).expect("the record");
    assert_eq!(exit_of(Some(&record)), Some((Some(2), KeeperAction::PortTaken)));
}

#[test]
fn a_plain_keeper_still_ends_on_a_first_exit_2() {
    // Arrange
    let (_dir, l) = install();
    let script = Script::new(&l, vec![exits(2)]);

    // Act
    let (code, slept) = with_keeper(&l, &script, &RealFs, |k| keep(k, Entry::Fresh, &|_| false));

    // Assert
    assert_eq!(code, 2);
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
    let k = Keeper { layout: &l, starter: &script, successor: Some(&NoSuccessor), fs: &RealFs, supervisor: &NoSupervisor, sleep: &|_| {}, now: &now };

    // Act
    run_loop(&k);

    // Assert
    assert!(!keeper_log.exists());
    assert!(control_log.exists());
}
