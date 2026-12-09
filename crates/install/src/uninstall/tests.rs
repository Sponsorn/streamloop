use super::*;
use std::process::{Child, Stdio};
use std::sync::Mutex;
use std::time::Instant;

use streamloop_common::paths::Layout;
use streamloop_common::procs;

use crate::autostart::{run_command, FakeAutostart};
use crate::install::check_folder;
use crate::registration::{register, registered_root};
use crate::testing::TestTargets;

const EXE: &[u8] = b"the installed streamloop.exe";
const CONFIG: &[u8] = br#"{ "port": 7655, "playlists": [{ "id": "PLkept" }] }"#;
const AUTH: &[u8] = br#"{"channel":{"login":"kept"}}"#;
const UPDATE_RUNNING: &str = "An update is running. Try again when it is done.";
const DID_NOT_STOP: &str = "It was still running a minute later. Quit StreamLoop from its tray icon, then try again.";

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Every file under `dir`, relative to it, with `/` between names; links are listed, never followed.
fn files_under(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, top: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() && !meta.file_type().is_symlink() {
                walk(&path, top, out);
            } else {
                out.push(path.strip_prefix(top).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// An install as one runs: its exe, a part, its settings, a sign-in, a log, a video and the keeper's record.
fn installed(root: &Path) {
    let l = Layout::new(root);
    write(&l.exe, EXE);
    write(&l.ffmpeg, b"ffmpeg");
    write(&l.config, CONFIG);
    write(&l.twitch_auth, AUTH);
    write(&l.app_logs.join("streamloop-2026-12-09.log"), b"a line");
    write(&l.data.join("cache").join("abc.mp4"), b"a video");
    write(&l.keeper_record, b"{}");
}

/// Windows in memory: a test key and Start menu folder, a fake Run value, a temp folder of the test's own.
struct FakeMachine {
    targets: TestTargets,
    autostart: FakeAutostart,
    quit_answer: Result<(), String>,
    /// For each quit: the root, and whether the install was still registered then.
    quits: Mutex<Vec<(PathBuf, bool)>>,
    temp: PathBuf,
    self_exe: PathBuf,
    protected: Vec<PathBuf>,
    start_fails: bool,
    started: Mutex<Vec<(PathBuf, Vec<OsString>)>>,
}

impl UninstallEnv for FakeMachine {
    fn targets(&self) -> &Targets {
        &self.targets.targets
    }

    fn autostart(&self) -> &dyn AutostartStore {
        &self.autostart
    }

    fn quit(&self, root: &Path) -> Result<(), String> {
        let registered = registered_root(&self.targets.targets).is_some();
        self.quits.lock().unwrap().push((root.to_path_buf(), registered));
        self.quit_answer.clone()
    }

    fn temp_dir(&self) -> PathBuf {
        self.temp.clone()
    }

    fn self_exe(&self) -> io::Result<PathBuf> {
        Ok(self.self_exe.clone())
    }

    fn protected(&self) -> Vec<PathBuf> {
        self.protected.clone()
    }

    fn start_copy(&self, copy: &Path, args: &[OsString]) -> io::Result<()> {
        if self.start_fails {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the start was refused"));
        }
        self.started.lock().unwrap().push((copy.to_path_buf(), args.to_vec()));
        Ok(())
    }
}

/// A registered install under a user name with a space and non-ASCII letters, its profile, `%LOCALAPPDATA%`,
/// its Programs folder and `%TEMP%` all inside one temp folder.
struct Fixture {
    tmp: tempfile::TempDir,
    root: PathBuf,
    profile: PathBuf,
    local: PathBuf,
    programs: PathBuf,
    temp: PathBuf,
    env: FakeMachine,
}

impl Fixture {
    fn new() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("Users").join("Åsa Öberg");
        let local = profile.join("AppData").join("Local");
        let programs = local.join("Programs");
        let temp = local.join("Temp");
        let root = programs.join("StreamLoop");
        installed(&root);
        std::fs::create_dir_all(&temp).unwrap();
        let env = FakeMachine {
            targets: TestTargets::new(),
            autostart: FakeAutostart::with_run(&run_command(&Layout::new(&root))),
            quit_answer: Ok(()),
            quits: Mutex::new(Vec::new()),
            temp: temp.clone(),
            self_exe: Layout::new(&root).exe,
            protected: vec![profile.clone(), local.clone(), programs.clone(), temp.clone()],
            start_fails: false,
            started: Mutex::new(Vec::new()),
        };
        register(&env.targets.targets, &root, "3.3.0", 1).unwrap();
        Fixture { tmp, root, profile, local, programs, temp, env }
    }

    fn copy(&self) -> PathBuf {
        self.temp.join(format!("streamloop-uninstall-{}.exe", std::process::id()))
    }

    fn log(&self) -> PathBuf {
        self.temp.join("streamloop-uninstall.log")
    }

    fn registered(&self) -> Option<(PathBuf, String)> {
        registered_root(&self.env.targets.targets)
    }

    fn link(&self) -> PathBuf {
        self.env.targets.start_menu_dir().join("StreamLoop.lnk")
    }

    fn run_value(&self) -> Option<String> {
        self.env.autostart.run_value().unwrap()
    }

    /// `finish` as the temp copy runs it, for a PID that is gone.
    fn finish(&self, root: &Path, keep_settings: bool) -> Result<(), String> {
        let copy = self.copy();
        finish_with(&Finish { root, wait_pid: gone_pid(), keep_settings, own_exe: &copy, protected: &self.env.protected, wait_limit: Duration::from_secs(5), tries: 1, log: &self.log() })
    }
}

fn args_of(list: &[&OsStr]) -> Vec<OsString> {
    list.iter().map(|a| a.to_os_string()).collect()
}

use std::ffi::OsStr;

/// The PID of a process that has exited.
fn gone_pid() -> u32 {
    let mut child = procs::command(system32("cmd.exe")).args(["/d", "/c", "exit 0"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

fn system32(name: &str) -> PathBuf {
    let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    system.join("System32").join(name)
}

/// The uninstall that started the copy, still running from `ROOT\streamloop.exe`: cmd.exe copied there, waiting on a
/// ping that takes about `seconds`.
fn original_running_in(root: &Path, seconds: u32) -> Child {
    let exe = Layout::new(root).exe;
    std::fs::copy(system32("cmd.exe"), &exe).unwrap();
    procs::command(&exe)
        .args(["/d", "/c", &format!("ping -n {} 127.0.0.1 >nul", seconds + 1)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn end(mut child: Child) {
    procs::kill_tree(child.id());
    let _ = child.wait();
}

/// A junction at `link` to `target`, made as `mklink /J` makes it, which needs no administrator rights.
fn junction(link: &Path, target: &Path) {
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    let status = procs::command(system32("cmd.exe")).arg("/d").arg("/c").arg("mklink").arg("/J").arg(link).arg(target).stdout(Stdio::null()).status().unwrap();
    assert!(status.success(), "mklink /J {}", link.display());
    assert!(std::fs::symlink_metadata(link).unwrap().file_type().is_symlink());
}

#[test]
fn uninstall_quits_unregisters_and_hands_off_to_a_temp_copy() {
    // Arrange
    let f = Fixture::new();
    f.env.autostart.set_approved(&[3, 0, 0, 0]);
    let before = files_under(&f.root);

    // Act
    let result = uninstall_with(&f.root, true, &f.env);

    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(*f.env.quits.lock().unwrap(), [(f.root.clone(), true)], "quit once, before anything was removed");
    assert_eq!(f.run_value(), None);
    assert_eq!(f.env.autostart.approved().unwrap(), None);
    assert_eq!(f.registered(), None);
    assert!(!f.link().exists());
    assert_eq!(std::fs::read(f.copy()).unwrap(), EXE, "the copy is this exe");
    let pid = std::process::id().to_string();
    let expected = args_of(&[OsStr::new("uninstall"), OsStr::new("--finish"), f.root.as_os_str(), OsStr::new("--wait"), OsStr::new(&pid), OsStr::new("--keep-settings")]);
    assert_eq!(*f.env.started.lock().unwrap(), [(f.copy(), expected)]);
    assert_eq!(files_under(&f.root), before, "the copy removes the files, not this run");
    let log = std::fs::read_to_string(f.log()).unwrap();
    assert!(log.contains(&format!("{}", f.copy().display())), "{log}");
}

#[test]
fn uninstall_leaves_another_installs_run_value_alone() {
    // Arrange: autostart and Settings, Apps both name another install
    let mut f = Fixture::new();
    let other = f.tmp.path().join("Other").join("StreamLoop");
    installed(&other);
    let other_run = run_command(&Layout::new(&other));
    f.env.autostart = FakeAutostart::with_run(&other_run);
    f.env.autostart.set_approved(&[3, 0, 0, 0]);
    register(&f.env.targets.targets, &other, "3.3.0", 1).unwrap();

    // Act
    let result = uninstall_with(&f.root, false, &f.env);

    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(f.run_value(), Some(other_run));
    assert_eq!(f.env.autostart.approved().unwrap(), Some(vec![3, 0, 0, 0]));
    assert_eq!(f.registered().map(|(root, _)| root), Some(other));
    assert!(f.link().exists(), "the other install's Start menu link stays");
    let started = f.env.started.lock().unwrap();
    assert!(!started[0].1.iter().any(|a| a == "--keep-settings"), "{:?}", started[0].1);
}

#[test]
fn a_quit_that_is_refused_or_too_slow_fails_the_uninstall_and_changes_nothing() {
    for reason in [UPDATE_RUNNING, DID_NOT_STOP] {
        // Arrange
        let mut f = Fixture::new();
        f.env.quit_answer = Err(reason.to_string());
        let before = files_under(&f.root);

        // Act
        let result = uninstall_with(&f.root, false, &f.env);

        // Assert
        assert_eq!(result, Err(format!("StreamLoop could not be removed: it did not stop. {reason}")));
        assert_eq!(f.registered().map(|(root, _)| root), Some(f.root.clone()), "still in Settings, Apps");
        assert!(f.link().exists());
        assert_eq!(f.run_value(), Some(run_command(&Layout::new(&f.root))));
        assert!(f.env.started.lock().unwrap().is_empty());
        assert_eq!(files_under(&f.temp), ["streamloop-uninstall.log"], "no copy is left in the temp folder");
        assert_eq!(files_under(&f.root), before);
    }
}

#[test]
fn uninstall_of_a_folder_that_is_no_install_touches_nothing() {
    // Arrange: the exe's folder holds no app folder
    let f = Fixture::new();
    std::fs::remove_dir_all(f.root.join("app")).unwrap();

    // Act
    let result = uninstall_with(&f.root, false, &f.env);

    // Assert
    assert_eq!(result, Err(format!("StreamLoop could not be removed: {} does not hold a StreamLoop install. Nothing was changed.", f.root.display())));
    assert!(f.env.quits.lock().unwrap().is_empty(), "StreamLoop was not quit");
    assert!(f.registered().is_some());
    assert!(f.run_value().is_some());
    assert!(f.env.started.lock().unwrap().is_empty());
    assert!(!f.copy().exists());
}

#[test]
fn uninstall_of_a_protected_folder_touches_nothing() {
    // Arrange: StreamLoop's files right in the user's Programs folder
    let mut f = Fixture::new();
    installed(&f.programs);
    f.env.self_exe = Layout::new(&f.programs).exe;

    // Act
    let result = uninstall_with(&f.programs, false, &f.env);

    // Assert
    let text = result.unwrap_err();
    assert!(text.starts_with("StreamLoop could not be removed: "), "{text}");
    assert!(text.ends_with("Nothing was changed."), "{text}");
    assert!(f.env.quits.lock().unwrap().is_empty());
    assert!(f.env.started.lock().unwrap().is_empty());
}

#[test]
fn a_copy_that_does_not_start_puts_the_registration_and_run_value_back() {
    // Arrange
    let mut f = Fixture::new();
    f.env.start_fails = true;

    // Act
    let result = uninstall_with(&f.root, false, &f.env);

    // Assert
    assert_eq!(result, Err("StreamLoop could not be removed: it could not start removing its files. Try again from Settings, Apps.".to_string()));
    assert_eq!(f.registered().map(|(root, _)| root), Some(f.root.clone()));
    assert!(f.link().exists());
    assert_eq!(f.run_value(), Some(run_command(&Layout::new(&f.root))));
    assert!(!f.copy().exists());
}

#[test]
fn finish_keeps_only_config_and_twitch_auth_when_settings_are_kept() {
    // Arrange
    let f = Fixture::new();

    // Act
    let result = f.finish(&f.root, true);

    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(files_under(&f.root), ["app/config.json", "data/twitch-auth.json"]);
    assert_eq!(std::fs::read(f.root.join("app").join("config.json")).unwrap(), CONFIG);
    assert_eq!(std::fs::read(f.root.join("data").join("twitch-auth.json")).unwrap(), AUTH);
}

#[test]
fn finish_removes_the_whole_folder_otherwise() {
    // Arrange
    let f = Fixture::new();

    // Act
    let result = f.finish(&f.root, false);

    // Assert
    assert_eq!(result, Ok(()));
    assert!(!f.root.exists());
    assert!(f.programs.is_dir(), "the folder above it stays");
}

#[test]
fn a_folder_left_with_the_settings_is_one_the_next_install_reuses() {
    // Arrange
    let f = Fixture::new();
    let before = check_folder(&f.root);
    f.finish(&f.root, true).unwrap();

    // Act
    let after = check_folder(&f.root);

    // Assert
    assert_eq!((before, after), (Ok(true), Ok(true)));
}

#[test]
fn finish_refuses_a_folder_that_is_no_install_and_removes_nothing() {
    for missing in ["app", "streamloop.exe"] {
        // Arrange
        let f = Fixture::new();
        let gone = f.root.join(missing);
        if gone.is_dir() { std::fs::remove_dir_all(&gone).unwrap() } else { std::fs::remove_file(&gone).unwrap() }
        let before = files_under(&f.root);

        // Act
        let result = f.finish(&f.root, false);

        // Assert
        assert!(result.is_err(), "{missing}");
        assert_eq!(files_under(&f.root), before, "{missing}");
        let log = std::fs::read_to_string(f.log()).unwrap();
        assert!(log.contains("does not hold a StreamLoop install"), "{log}");
    }
}

#[test]
fn finish_removes_an_install_cut_off_between_its_exe_renames() {
    // Arrange: only streamloop.exe.old, as a landing cut off between its two renames leaves it
    let f = Fixture::new();
    let l = Layout::new(&f.root);
    std::fs::rename(&l.exe, &l.exe_old).unwrap();

    // Act
    let result = f.finish(&f.root, false);

    // Assert
    assert_eq!(result, Ok(()));
    assert!(!f.root.exists());
}

#[test]
fn finish_refuses_each_protected_folder_and_every_folder_above_one() {
    // Arrange: each of them made to look like an install, and the log, which lies inside them, there already
    let f = Fixture::new();
    let users = f.profile.parent().unwrap().to_path_buf();
    for root in [&users, &f.profile, &f.local, &f.programs, &f.temp] {
        installed(root);
    }
    write(&f.log(), b"");

    for root in [&users, &f.profile, &f.local, &f.programs, &f.temp] {
        let before = files_under(root);

        // Act
        let result = f.finish(root, false);

        // Assert
        assert!(result.is_err(), "{}", root.display());
        assert_eq!(files_under(root), before, "{}", root.display());
    }
    let log = std::fs::read_to_string(f.log()).unwrap();
    assert!(log.contains("is left alone"), "{log}");
}

#[test]
fn check_root_refuses_a_drive_root() {
    // Arrange
    let own = Path::new(r"C:\Users\Åsa Öberg\AppData\Local\Temp\streamloop-uninstall-1.exe");

    // Act
    let results = [check_root(Path::new(r"C:\"), own, &[]), check_root(Path::new(r"\\server\share\"), own, &[])];

    // Assert
    assert_eq!(results, [Err(Refusal::Protected), Err(Refusal::Protected)]);
}

#[test]
fn check_root_takes_an_install_inside_temp_but_not_temp_itself() {
    // Arrange
    let f = Fixture::new();
    let inside = f.temp.join("sl");
    installed(&inside);
    installed(&f.temp);
    let own = f.tmp.path().join("elsewhere").join("streamloop-uninstall-1.exe");

    // Act
    let results = (check_root(&inside, &own, &f.env.protected), check_root(&f.temp, &own, &f.env.protected));

    // Assert
    assert_eq!(results, (Ok(()), Err(Refusal::Protected)));
}

#[test]
fn finish_refuses_when_its_own_exe_is_inside_the_root() {
    // Arrange
    let f = Fixture::new();
    let own = Layout::new(&f.root).exe;
    let before = files_under(&f.root);

    // Act
    let result = finish_with(&Finish { root: &f.root, wait_pid: gone_pid(), keep_settings: false, own_exe: &own, protected: &f.env.protected, wait_limit: Duration::from_secs(5), tries: 1, log: &f.log() });

    // Assert
    assert!(result.is_err());
    assert_eq!(files_under(&f.root), before);
}

#[test]
fn finish_refuses_a_root_that_is_itself_a_link() {
    // Arrange: a junction that leads to the install
    let f = Fixture::new();
    let link = f.tmp.path().join("Link to StreamLoop");
    junction(&link, &f.root);
    let before = files_under(&f.root);

    // Act
    let result = f.finish(&link, false);

    // Assert
    assert!(result.is_err());
    assert_eq!(files_under(&f.root), before);
    assert!(link.exists());
}

#[test]
fn a_junction_inside_the_root_is_removed_and_never_followed() {
    for keep_settings in [false, true] {
        // Arrange: a folder of the user's outside the install, reached from inside it by junctions
        let f = Fixture::new();
        let outside = f.tmp.path().join("Videos");
        write(&outside.join("mine.mp4"), b"the user's own video");
        junction(&f.root.join("data").join("cache").join("linked"), &outside);
        junction(&f.root.join("linked-top"), &outside);

        // Act
        let result = f.finish(&f.root, keep_settings);

        // Assert
        assert_eq!(result, Ok(()), "keep_settings {keep_settings}");
        assert_eq!(files_under(&outside), ["mine.mp4"], "keep_settings {keep_settings}");
        assert_eq!(std::fs::read(outside.join("mine.mp4")).unwrap(), b"the user's own video");
        let left = if keep_settings { vec!["app/config.json", "data/twitch-auth.json"] } else { vec![] };
        assert_eq!(files_under(&f.root), left, "keep_settings {keep_settings}");
    }
}

#[test]
fn finish_waits_for_the_original_to_exit_then_removes() {
    // Arrange
    let f = Fixture::new();
    let original = original_running_in(&f.root, 1);
    let started = Instant::now();

    // Act
    let result = finish_with(&Finish { root: &f.root, wait_pid: original.id(), keep_settings: false, own_exe: &f.copy(), protected: &f.env.protected, wait_limit: Duration::from_secs(30), tries: 5, log: &f.log() });

    // Assert
    let waited = started.elapsed();
    end(original);
    assert_eq!(result, Ok(()));
    assert!(waited >= Duration::from_millis(500), "it did not wait: {waited:?}");
    assert!(!f.root.exists());
}

#[test]
fn finish_removes_nothing_when_the_original_still_runs_at_the_limit() {
    // Arrange
    let f = Fixture::new();
    let original = original_running_in(&f.root, 30);
    let before = files_under(&f.root);

    // Act
    let result = finish_with(&Finish { root: &f.root, wait_pid: original.id(), keep_settings: false, own_exe: &f.copy(), protected: &f.env.protected, wait_limit: Duration::from_millis(300), tries: 1, log: &f.log() });

    // Assert
    end(original);
    assert!(result.is_err());
    assert_eq!(files_under(&f.root), before);
    let log = std::fs::read_to_string(f.log()).unwrap();
    assert!(log.contains("still running"), "{log}");
}

#[test]
fn a_pid_that_now_belongs_to_another_program_is_not_waited_for() {
    // Arrange: a process that runs on, but not from the install's exe
    let f = Fixture::new();
    let stranger = procs::command(system32("cmd.exe")).args(["/d", "/c", "ping -n 31 127.0.0.1 >nul"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let started = Instant::now();

    // Act
    let result = finish_with(&Finish { root: &f.root, wait_pid: stranger.id(), keep_settings: false, own_exe: &f.copy(), protected: &f.env.protected, wait_limit: Duration::from_secs(30), tries: 1, log: &f.log() });

    // Assert
    let waited = started.elapsed();
    end(stranger);
    assert_eq!(result, Ok(()));
    assert!(waited < Duration::from_secs(10), "{waited:?}");
}

#[test]
fn the_copy_removes_itself_through_cmd_by_full_path_with_its_path_quoted() {
    // Arrange
    let copy = Path::new(r"C:\Users\Åsa Öberg\AppData\Local\Temp\streamloop-uninstall-4200.exe");

    // Act
    let command = self_delete_command(copy);

    // Assert
    let program = PathBuf::from(command.get_program());
    assert!(program.is_absolute() && program.ends_with(r"System32\cmd.exe"), "{}", program.display());
    let line: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(line.join(" "), r#"/d /c ping -n 3 127.0.0.1 >nul & del "C:\Users\Åsa Öberg\AppData\Local\Temp\streamloop-uninstall-4200.exe""#);
}

#[test]
fn only_a_copy_in_the_temp_folder_removes_itself() {
    // Arrange
    let temp = Path::new(r"C:\Users\Åsa Öberg\AppData\Local\Temp");

    // Act
    let answers = [
        is_temp_copy(&temp.join("streamloop-uninstall-4200.exe"), temp),
        is_temp_copy(Path::new(r"C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop\streamloop.exe"), temp),
        is_temp_copy(&temp.join("streamloop.exe"), temp),
        is_temp_copy(Path::new(r"C:\Elsewhere\streamloop-uninstall-4200.exe"), temp),
    ];

    // Assert
    assert_eq!(answers, [true, false, false, false]);
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|a| a.to_string()).collect()
}

#[test]
fn uninstall_takes_quiet_remove_settings_and_the_copys_own_arguments() {
    // Act
    let dialog = parse_uninstall(&args(&[]));
    let quiet = parse_uninstall(&args(&["--quiet"]));
    let everything = parse_uninstall(&args(&["--remove-settings", "--quiet"]));
    let finish = parse_uninstall(&args(&["--finish", r"C:\Users\Åsa Öberg\StreamLoop", "--wait", "4200", "--keep-settings"]));
    let finish_all = parse_uninstall(&args(&["--wait", "4200", "--finish", r"C:\SL"]));

    // Assert
    assert_eq!(dialog, Ok(UninstallArgs::Dialog));
    assert_eq!(quiet, Ok(UninstallArgs::Quiet { remove_settings: false }));
    assert_eq!(everything, Ok(UninstallArgs::Quiet { remove_settings: true }));
    assert_eq!(finish, Ok(UninstallArgs::Finish { root: PathBuf::from(r"C:\Users\Åsa Öberg\StreamLoop"), wait: 4200, keep_settings: true }));
    assert_eq!(finish_all, Ok(UninstallArgs::Finish { root: PathBuf::from(r"C:\SL"), wait: 4200, keep_settings: false }));
}

#[test]
fn anything_else_is_the_usage_line() {
    for bad in [
        &["--bogus"][..],
        &["--remove-settings"],
        &["--keep-settings"],
        &["--finish"],
        &["--finish", r"C:\SL"],
        &["--finish", r"C:\SL", "--wait"],
        &["--finish", r"C:\SL", "--wait", "0"],
        &["--finish", r"C:\SL", "--wait", "x"],
        &["--finish", "", "--wait", "4200"],
        &["--finish", r"C:\SL", "--wait", "4200", "--quiet"],
        &["--wait", "4200"],
    ] {
        // Act
        let parsed = parse_uninstall(&args(bad));

        // Assert
        assert_eq!(parsed, Err(USAGE.to_string()), "{bad:?}");
    }
}
