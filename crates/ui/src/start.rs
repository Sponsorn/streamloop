//! The app's start: when it starts the keeper, and what Connecting says until StreamLoop answers.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use streamloop_common::{
    instance::{NamedMutex, names},
    keeper_record::{KeeperAction, KeeperRecord},
    paths::Layout,
    procs,
};

pub const STARTING: &str = "Starting StreamLoop...";
pub const RETRYING: &str = "Can't reach StreamLoop. Retrying...";
pub const DID_NOT_START: &str = "StreamLoop did not start.";
pub const PORT_TAKEN: &str =
    "Another StreamLoop is already running on this PC. Quit it, then start this one again.";
pub const SHOW_WHAT_HAPPENED: &str = "Show what happened";
/// How long with no answer before Connecting adds its hint and the app starts a keeper again.
pub const HINT_AFTER: Duration = Duration::from_secs(30);

/// Whether a keeper of this install holds its mutex.
pub fn keeper_running(root: &Path) -> bool {
    NamedMutex::exists(&names(Some(root)).keeper)
}

/// Whether the keeper's record says it ended because another StreamLoop holds the port, with no keeper running and
/// the record newer than `since_ms`, when this app last started a keeper.
pub fn port_taken_since(root: &Path, since_ms: i64) -> bool {
    let Some(exit) = read_record(root).and_then(|r| r.last_exit) else {
        return false;
    };
    exit.action == KeeperAction::PortTaken
        && chrono::DateTime::parse_from_rfc3339(&exit.at).is_ok_and(|at| at.timestamp_millis() > since_ms)
        && !keeper_running(root)
}

/// `None` for a missing or unreadable record, which counts as no deliberate end.
pub fn read_record(root: &Path) -> Option<KeeperRecord> {
    KeeperRecord::read(&Layout::new(root).keeper_record)
}

/// At the app's own start: nothing answers and no keeper runs. Later: nothing has answered for 30 s, no keeper runs
/// and the record does not say the keeper ended on purpose.
pub fn should_start_keeper(
    at_app_start: bool,
    answered: bool,
    silent_for: Duration,
    keeper_running: bool,
    record: Option<&KeeperRecord>,
) -> bool {
    if at_app_start {
        return !answered && !keeper_running;
    }
    !answered
        && silent_for >= HINT_AFTER
        && !keeper_running
        && !record.is_some_and(KeeperRecord::deliberate_end)
}

/// Starts a keeper at the app's start when nothing answers; true when it started.
pub fn start_if_needed(root: Option<&Path>, answered: bool) -> bool {
    let Some(root) = root else {
        return false;
    };
    should_start_keeper(true, answered, Duration::ZERO, keeper_running(root), None) && start_keeper(root)
}

/// Starts a keeper when nothing has answered for `silent_for`; true when it started.
pub fn start_if_silent(root: &Path, silent_for: Duration) -> bool {
    let record = read_record(root);
    should_start_keeper(false, false, silent_for, keeper_running(root), record.as_ref()) && start_keeper(root)
}

/// `ROOT\streamloop.exe detach keeper --root ROOT`, its output on NUL.
pub fn keeper_command(root: &Path) -> Command {
    let mut c = procs::command(Layout::new(root).exe);
    c.args(["detach", "keeper", "--root"])
        .arg(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

/// Runs `detach keeper`, which exits once the keeper runs; a thread of its own reaps it.
pub fn start_keeper(root: &Path) -> bool {
    match keeper_command(root).spawn() {
        Ok(mut detach) => {
            std::thread::spawn(move || detach.wait());
            true
        }
        Err(_) => false,
    }
}

/// The newest `keeper-DATE.log` in `logs`; the dates sort as text.
pub fn newest_keeper_log(logs: &Path) -> Option<PathBuf> {
    std::fs::read_dir(logs)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("keeper-") && name.ends_with(".log")
        })
        .max_by_key(|e| e.file_name())
        .map(|e| e.path())
}

pub(crate) fn system_tool(name: &str) -> PathBuf {
    let system = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    system.join(name)
}

/// The newest keeper log in Notepad; with no keeper log yet, the logs folder in Explorer. Both by full path.
pub fn what_happened_command(root: &Path) -> Command {
    let logs = Layout::new(root).app_logs;
    match newest_keeper_log(&logs) {
        Some(log) => {
            let mut c = procs::command(system_tool("notepad.exe"));
            c.arg(log);
            c
        }
        None => {
            let mut c = procs::command(system_tool("explorer.exe"));
            c.arg(logs);
            c
        }
    }
}

/// Opens what `what_happened_command` names; a thread of its own reaps it.
pub fn show_what_happened(root: &Path) {
    if let Ok(mut child) = what_happened_command(root).spawn() {
        std::thread::spawn(move || child.wait());
    }
}

/// This app started the keeper in `root` at `at_ms`, wall-clock milliseconds since the epoch.
#[derive(Clone, Debug, PartialEq)]
pub struct StartedKeeper {
    pub root: PathBuf,
    pub at_ms: i64,
}

/// Connecting's hint once it is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    DidNotStart,
    PortTaken,
}

impl Hint {
    pub fn text(self) -> &'static str {
        match self {
            Hint::DidNotStart => DID_NOT_START,
            Hint::PortTaken => PORT_TAKEN,
        }
    }

    /// Only a keeper that did not start has a log to show.
    pub fn has_link(self) -> bool {
        self == Hint::DidNotStart
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Connecting {
    /// This app started the keeper at its start and nothing has answered yet.
    Starting { hint: Option<Hint> },
    Retrying { hint: Option<Hint> },
}

impl Connecting {
    pub fn title(&self) -> &'static str {
        match self {
            Connecting::Starting { .. } => STARTING,
            Connecting::Retrying { .. } => RETRYING,
        }
    }

    pub fn hint(&self) -> Option<Hint> {
        match self {
            Connecting::Starting { hint } | Connecting::Retrying { hint } => *hint,
        }
    }
}

/// Starting while this app started the keeper at its own start; Retrying otherwise.
pub fn connecting(started_at_start: bool, hint: Option<Hint>) -> Connecting {
    if started_at_start { Connecting::Starting { hint } } else { Connecting::Retrying { hint } }
}

#[cfg(test)]
mod tests {
    use super::*;
    use streamloop_common::keeper_record::LastExit;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("sl-ui-start-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("app").join("logs")).unwrap();
        root
    }

    fn record(action: Option<KeeperAction>, stood_down: bool) -> KeeperRecord {
        KeeperRecord {
            keeper_pid: 4100,
            version: "3.3.0".into(),
            stood_down_for_start_bat: stood_down,
            last_exit: action.map(|action| LastExit { code: Some(0), at: "2026-12-08T10:00:00.000Z".into(), action }),
            ..KeeperRecord::default()
        }
    }

    const SILENT: Duration = Duration::from_secs(30);

    #[test]
    fn the_app_starts_a_keeper_at_its_start_when_nothing_answers() {
        // Act
        let cold = should_start_keeper(true, false, Duration::ZERO, false, None);
        let answered = should_start_keeper(true, true, Duration::ZERO, false, None);
        let one_runs = should_start_keeper(true, false, Duration::ZERO, true, None);
        let ignores_the_record =
            should_start_keeper(true, false, Duration::ZERO, false, Some(&record(Some(KeeperAction::Ended), false)));

        // Assert
        assert!(cold);
        assert!(!answered);
        assert!(!one_runs);
        assert!(ignores_the_record, "the app's own start is the user's choice, whatever the last run ended with");
    }

    #[test]
    fn a_running_app_starts_a_keeper_after_30_s_without_an_answer() {
        // Act
        let at_29 = should_start_keeper(false, false, Duration::from_secs(29), false, None);
        let at_30 = should_start_keeper(false, false, SILENT, false, None);
        let killed = should_start_keeper(false, false, SILENT, false, Some(&record(Some(KeeperAction::Restarted), false)));
        let one_runs = should_start_keeper(false, false, SILENT, true, None);
        let answered = should_start_keeper(false, true, SILENT, false, None);

        // Assert
        assert!(!at_29);
        assert!(at_30);
        assert!(killed, "a restart is no deliberate end");
        assert!(!one_runs);
        assert!(!answered);
    }

    #[test]
    fn it_does_not_after_a_deliberate_end() {
        // Arrange
        let ended = record(Some(KeeperAction::Ended), false);
        let port_taken = record(Some(KeeperAction::PortTaken), false);
        let stood_down = record(None, true);

        // Act
        let starts: Vec<bool> = [&ended, &port_taken, &stood_down]
            .into_iter()
            .map(|r| should_start_keeper(false, false, Duration::from_secs(600), false, Some(r)))
            .collect();

        // Assert
        assert_eq!(starts, [false, false, false]);
    }

    #[test]
    fn an_unreadable_keeper_record_counts_as_no_deliberate_end() {
        // Arrange: a write cut off by a power loss
        let root = temp_root("unreadable");
        std::fs::write(Layout::new(&root).keeper_record, r#"{"keeperPid":4100,"version":"3.3"#).unwrap();
        let missing = temp_root("missing");

        // Act
        let cut_off = read_record(&root);
        let none = read_record(&missing);
        let starts = [&cut_off, &none].map(|r| should_start_keeper(false, false, SILENT, false, r.as_ref()));

        // Assert
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&missing);
        assert_eq!((cut_off, none), (None, None));
        assert_eq!(starts, [true, true]);
    }

    #[test]
    fn starts_the_keeper_through_the_installs_own_exe() {
        // Arrange
        let root = Path::new(r"C:\Temp\sl4 Ö (x)");

        // Act
        let c = keeper_command(root);

        // Assert
        assert_eq!(c.get_program(), r"C:\Temp\sl4 Ö (x)\streamloop.exe");
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["detach", "keeper", "--root", r"C:\Temp\sl4 Ö (x)"]);
        assert_eq!(c.get_current_dir(), Some(std::env::temp_dir().as_path()));
    }

    #[test]
    fn never_starts_a_keeper_without_a_root() {
        // Act and Assert
        assert!(!start_if_needed(None, false));
    }

    #[test]
    fn show_what_happened_opens_the_newest_keeper_log_in_notepad() {
        // Arrange
        let root = temp_root("log");
        let logs = Layout::new(&root).app_logs;
        for name in ["keeper-2026-12-06.log", "keeper-2026-12-08.log", "keeper-2026-12-07.log", "streamloop-2026-12-09.log"] {
            std::fs::write(logs.join(name), "x").unwrap();
        }

        // Act
        let c = what_happened_command(&root);

        // Assert
        let program = c.get_program().to_string_lossy().to_lowercase();
        let args: Vec<_> = c.get_args().map(PathBuf::from).collect();
        let _ = std::fs::remove_dir_all(&root);
        assert!(Path::new(&program).is_absolute() && program.ends_with("notepad.exe"), "{program}");
        assert_eq!(args, [logs.join("keeper-2026-12-08.log")]);
    }

    #[test]
    fn show_what_happened_opens_the_logs_folder_when_there_is_no_keeper_log() {
        // Arrange
        let root = temp_root("nolog");
        let logs = Layout::new(&root).app_logs;

        // Act
        let c = what_happened_command(&root);

        // Assert
        let program = c.get_program().to_string_lossy().to_lowercase();
        let args: Vec<_> = c.get_args().map(PathBuf::from).collect();
        let _ = std::fs::remove_dir_all(&root);
        assert!(Path::new(&program).is_absolute() && program.ends_with("explorer.exe"), "{program}");
        assert_eq!(args, [logs]);
    }

    #[test]
    fn connecting_carries_the_hint_under_either_title() {
        // Act
        let none = connecting(true, None);
        let starting = connecting(true, Some(Hint::DidNotStart));
        let by_the_rule = connecting(false, Some(Hint::DidNotStart));

        // Assert
        assert_eq!(none, Connecting::Starting { hint: None });
        assert_eq!(starting, Connecting::Starting { hint: Some(Hint::DidNotStart) });
        assert_eq!(by_the_rule, Connecting::Retrying { hint: Some(Hint::DidNotStart) });
        assert_eq!(Hint::DidNotStart.text(), "StreamLoop did not start.");
        assert!(Hint::DidNotStart.has_link() && !Hint::PortTaken.has_link());
    }

    #[test]
    fn connecting_retries_with_no_hint_when_this_app_started_no_keeper() {
        // Act
        let state = connecting(false, None);

        // Assert
        assert_eq!(state, Connecting::Retrying { hint: None });
    }

    #[test]
    fn connecting_says_port_taken_whatever_it_started() {
        // Act
        let retrying = connecting(false, Some(Hint::PortTaken));
        let starting = connecting(true, Some(Hint::PortTaken));

        // Assert
        assert_eq!(retrying.hint(), Some(Hint::PortTaken));
        assert_eq!(starting.hint(), Some(Hint::PortTaken));
        assert_eq!(
            Hint::PortTaken.text(),
            "Another StreamLoop is already running on this PC. Quit it, then start this one again."
        );
    }

    #[test]
    fn a_port_taken_record_counts_only_when_newer_than_the_last_keeper_start() {
        // Arrange: the record is stamped 2026-12-08T10:00:00Z
        let root = temp_root("port");
        record(Some(KeeperAction::PortTaken), false).write(&Layout::new(&root).keeper_record).unwrap();
        let other = temp_root("port-other");
        record(Some(KeeperAction::Restarted), false).write(&Layout::new(&other).keeper_record).unwrap();
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-08T10:00:00.000Z").unwrap().timestamp_millis();

        // Act
        let newer = port_taken_since(&root, at - 1);
        let older = port_taken_since(&root, at + 1);
        let never_started = port_taken_since(&root, 0);
        let restarted = port_taken_since(&other, 0);
        let none = port_taken_since(&temp_root("port-none"), 0);

        // Assert
        for r in [&root, &other, &temp_root("port-none")] {
            let _ = std::fs::remove_dir_all(r);
        }
        assert_eq!((newer, older, never_started, restarted, none), (true, false, true, false, false));
    }

    #[cfg(windows)]
    #[test]
    fn keeper_running_follows_the_installs_keeper_mutex() {
        // Arrange
        let root = temp_root("running");
        let before = keeper_running(&root);

        // Act
        let held = NamedMutex::take(&names(Some(&root)).keeper);
        let while_held = keeper_running(&root);
        let other_install = keeper_running(&temp_root("running-other"));
        drop(held);
        let after = keeper_running(&root);

        // Assert
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(temp_root("running-other"));
        assert_eq!((before, while_held, other_install, after), (false, true, false, false));
    }
}
