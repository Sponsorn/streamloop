use std::process::Command;
use streamloop_common::version::VERSION;

fn exe() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_streamloop"));
    c.env_remove("STREAMLOOP_START");
    c
}

#[test]
fn version_prints_into_a_pipe() {
    // Act: the updater reads a staged exe's version this way
    let out = exe().arg("--version").output().unwrap();

    // Assert
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{VERSION}\n"));
    assert_eq!(out.status.code(), Some(0));
}

#[cfg(windows)]
#[test]
fn the_exe_is_a_windows_gui_program() {
    // Arrange
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
    let image = std::fs::read(env!("CARGO_BIN_EXE_streamloop")).unwrap();
    let pe = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;

    // Act: the optional header follows the 4-byte signature and the 20-byte file header; Subsystem is at 68
    let subsystem = u16::from_le_bytes(image[pe + 24 + 68..pe + 24 + 70].try_into().unwrap());

    // Assert
    assert_eq!(&image[pe..pe + 4], b"PE\0\0");
    assert_eq!(subsystem, IMAGE_SUBSYSTEM_WINDOWS_GUI, "a console program opens a console on a double-click");
}

#[test]
fn control_usage_names_the_control_mode() {
    // Act
    let out = exe().args(["control", "--bogus"]).output().unwrap();

    // Assert
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("streamloop.exe control"), "{stderr}");
    assert_eq!(out.status.code(), Some(64));
}

#[test]
fn a_plain_exe_under_start_bat_is_the_control_process() {
    // Act: every START.bat since 3.1.0 sets STREAMLOOP_START and runs streamloop.exe with no mode word
    let out = exe().arg("--bogus").env("STREAMLOOP_START", "first").output().unwrap();

    // Assert
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("streamloop.exe control"), "{stderr}");
    assert_eq!(out.status.code(), Some(64));
}

#[test]
fn control_output_reaches_a_file_it_was_redirected_to() {
    // Arrange: a log file, as a launcher that runs `streamloop.exe >> log 2>&1` hands it over
    let dir = std::env::temp_dir().join(format!("sl-cli-redirect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("console.log");
    let file = std::fs::File::create(&log).unwrap();

    // Act
    let status = exe().args(["control", "--bogus"]).stdout(file.try_clone().unwrap()).stderr(file).status().unwrap();

    // Assert
    let text = std::fs::read_to_string(&log).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(text.contains("streamloop.exe control"), "{text}");
    assert_eq!(status.code(), Some(64));
}

#[test]
fn supervisor_word_runs_the_supervisor() {
    let out = exe().args(["supervisor", "--bogus"]).output().unwrap();

    assert_eq!(out.status.code(), Some(3), "the supervisor's bad-flag code");
}

#[test]
fn check_word_runs_the_install_check_with_the_prefix_node_strips() {
    // Arrange: a root with no config.json and no install files
    let root = std::env::temp_dir().join(format!("sl-cli-check-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    // Act
    let out = exe().arg("check").arg("--root").arg(&root).output().unwrap();

    // Assert
    let _ = std::fs::remove_dir_all(&root);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with("streamloop-supervisor check: "), "{stderr}");
    assert!(out.stdout.is_empty());
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn a_log_line_to_a_closed_stdout_does_not_crash_the_control_process() {
    // Arrange: a root whose config.json does not load, so the control process logs why and exits 1
    let root = std::env::temp_dir().join(format!("sl-cli-closed-stdout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::write(root.join("app").join("config.json"), "{").unwrap();
    let mut child = exe().arg("control").arg("--root").arg(&root).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().unwrap();

    // Act: the reader goes before the first line is written
    drop(child.stdout.take());
    let status = child.wait().unwrap();

    // Assert
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(status.code(), Some(1), "a panic in the log layer exits 101");
}

/// Ends every process whose image lies in a folder named `needle`.
#[cfg(windows)]
fn end_processes_in(needle: &str) {
    let script = format!(
        "Get-CimInstance Win32_Process -Filter \"Name='streamloop.exe'\" | Where-Object {{ $_.ExecutablePath -like '*{needle}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}"
    );
    let _ = Command::new("powershell").args(["-NoProfile", "-Command", &script]).output();
}

#[cfg(windows)]
#[test]
fn detach_returns_while_the_keeper_it_started_runs_on_when_its_output_is_read_to_the_end() {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Duration;
    // Arrange: this exe copied into an install whose config does not load, so no control process there binds a port,
    // and a `protect` of that copy waiting on its stdin as the control process the keeper waits for
    let root = std::env::temp_dir().join(format!("sl-cli-detach-keeper-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::write(root.join("app").join("config.json"), "{").unwrap();
    let installed = root.join("streamloop.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_streamloop"), &installed).unwrap();
    let mut control = Command::new(&installed).arg("protect").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let needle = root.file_name().unwrap().to_string_lossy().into_owned();

    // Act: the control process's hand-over reads `detach keeper`'s output to the end this way
    let mut detach = exe()
        .args(["detach", "keeper", "--root"])
        .arg(&root)
        .args(["--after", &control.id().to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = detach.stdout.take().unwrap();
    let (done, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        let _ = stdout.read_to_end(&mut all);
        let _ = done.send(());
    });
    let read_to_the_end = read.recv_timeout(Duration::from_secs(4)).is_ok();
    let code = detach.wait().unwrap().code();

    // Assert
    end_processes_in(&needle);
    let _ = control.kill();
    let _ = control.wait();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(code, Some(0));
    assert!(read_to_the_end, "the keeper detach started held its output open");
}

#[test]
fn detach_with_bad_arguments_says_the_usage() {
    // Act
    let out = exe().args(["detach", "bogus"]).output().unwrap();

    // Assert
    assert!(String::from_utf8_lossy(&out.stderr).contains("streamloop.exe detach"));
    assert_eq!(out.status.code(), Some(64));
}

#[test]
fn streamloop_exe_keeper_with_a_bad_argument_exits_64() {
    // Act
    let out = exe().args(["keeper", "--bogus"]).output().unwrap();

    // Assert
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("streamloop.exe keeper"), "{stderr}");
    assert_eq!(out.status.code(), Some(64));
}

/// `streamloop.exe install` kept off the user's own registry, Start menu and GitHub: test keys, a temp Start menu, a
/// release list that does not exist and a temp folder for the install log.
fn install_exe(sandbox: &std::path::Path) -> Command {
    let tag = format!("{}-{}", std::process::id(), sandbox.file_name().unwrap().to_string_lossy());
    let mut c = exe();
    c.arg("install")
        .env("STREAMLOOP_TEST_UNINSTALL_KEY", format!(r"Software\StreamLoopTest-cli-{tag}\Uninstall\StreamLoop"))
        .env("STREAMLOOP_TEST_START_MENU_DIR", sandbox.join("start-menu"))
        .env("STREAMLOOP_TEST_AUTOSTART_KEY", format!(r"Software\StreamLoopTest-cli-{tag}"))
        .env("STREAMLOOP_TEST_RELEASES", sandbox.join("no-releases.json"))
        .env("TEMP", sandbox)
        .env("TMP", sandbox);
    c
}

#[test]
fn streamloop_exe_install_into_a_folder_with_files_exits_1() {
    // Arrange
    let sandbox = std::env::temp_dir().join(format!("sl-cli-install-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sandbox);
    let dir = sandbox.join("Åsa Öberg").join("StreamLoop");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("notes.txt"), "mine").unwrap();

    // Act
    let out = install_exe(&sandbox).arg("--dir").arg(&dir).output().unwrap();

    // Assert
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
    let log = std::fs::read_to_string(sandbox.join("streamloop-install.log")).unwrap_or_default();
    let start_menu = sandbox.join("start-menu").exists();
    let _ = std::fs::remove_dir_all(&sandbox);
    assert_eq!(stderr.trim_end(), "That folder already has files in it. Pick an empty folder or a new one.");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(files, ["notes.txt"]);
    assert!(log.contains("no StreamLoop install"), "{log}");
    assert!(!start_menu, "nothing was registered");
}

#[test]
fn streamloop_exe_install_with_a_bad_argument_exits_64() {
    // Act
    let out = exe().args(["install", "--bogus"]).output().unwrap();

    // Assert
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("streamloop.exe install [--dir DIR] [--no-autostart]"), "{stderr}");
    assert_eq!(out.status.code(), Some(64));
}

#[test]
fn streamloop_exe_uninstall_quiet_without_an_install_exits_1() {
    // Arrange: this exe copied into a folder of files with no app folder, so its folder is no install, and every
    // place an uninstall writes kept to test keys and the sandbox
    let sandbox = std::env::temp_dir().join(format!("sl-cli-uninstall-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sandbox);
    let dir = sandbox.join("Åsa Öberg").join("Not StreamLoop");
    let temp = sandbox.join("temp");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&temp).unwrap();
    std::fs::write(dir.join("notes.txt"), "mine").unwrap();
    let copy = dir.join("streamloop.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_streamloop"), &copy).unwrap();
    let tag = format!("{}-uninstall", std::process::id());

    // Act
    let out = Command::new(&copy)
        .args(["uninstall", "--quiet"])
        .env_remove("STREAMLOOP_START")
        .env("STREAMLOOP_TEST_UNINSTALL_KEY", format!(r"Software\StreamLoopTest-cli-{tag}\Uninstall\StreamLoop"))
        .env("STREAMLOOP_TEST_START_MENU_DIR", sandbox.join("start-menu"))
        .env("STREAMLOOP_TEST_AUTOSTART_KEY", format!(r"Software\StreamLoopTest-cli-{tag}"))
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .output()
        .unwrap();

    // Assert
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    files.sort();
    let copies: Vec<_> = std::fs::read_dir(&temp)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("streamloop-uninstall-"))
        .collect();
    let log = std::fs::read_to_string(temp.join("streamloop-uninstall.log")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&sandbox);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(stderr.trim_end(), format!("StreamLoop could not be removed: {} does not hold a StreamLoop install. Nothing was changed.", dir.display()));
    assert_eq!(files, ["notes.txt", "streamloop.exe"], "nothing was removed");
    assert!(copies.is_empty(), "no copy was made: {copies:?}");
    assert!(log.contains("does not hold a StreamLoop install"), "{log}");
}

#[test]
fn streamloop_exe_uninstall_with_a_bad_argument_exits_64() {
    // Act
    let out = exe().args(["uninstall", "--bogus"]).output().unwrap();

    // Assert
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("streamloop.exe uninstall [--quiet] [--remove-settings]"), "{stderr}");
    assert_eq!(out.status.code(), Some(64));
}
