//! The move from `START.bat` to the keeper: when a control process hands over, the `detach keeper` it runs, a
//! hand-over that fails and is tried again, and the `START.bat` and `README.txt` a keeper's start removes.

mod support;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use streamloop_common::paths::Layout;
use streamloop_control::handover::{remove_start_bat, should_hand_over, HandOver, RETRY_EVERY};
use streamloop_control::landing::LandingGate;
use streamloop_control::runner::{FakeRunner, RunError, RunErrorKind, RunOutput};
use support::captured_logs;

fn install() -> (tempfile::TempDir, Layout) {
    let dir = tempfile::Builder::new().prefix("sl3 Ö handover").tempdir().unwrap();
    let layout = Layout::new(dir.path());
    (dir, layout)
}

fn hand_over(layout: &Layout, runner: Arc<FakeRunner>) -> HandOver {
    HandOver { runner, layout: layout.clone(), pid: 4242, gate: LandingGate::default() }
}

fn exited(code: i32, stderr: &str) -> Result<RunOutput, RunError> {
    Ok(RunOutput { code: Some(code), stdout: Vec::new(), stderr: stderr.as_bytes().to_vec() })
}

#[test]
fn only_a_control_process_under_start_bat_that_is_not_confirming_hands_over() {
    // Act
    let table = [(true, false), (true, true), (false, false), (false, true)].map(|(under, confirming)| should_hand_over(under, confirming));

    // Assert
    assert_eq!(table, [true, false, false, false]);
}

#[tokio::test]
async fn the_hand_over_runs_detach_keeper_from_the_installs_exe_with_its_root_and_this_process() {
    // Arrange
    let (_dir, layout) = install();
    let runner = Arc::new(FakeRunner::new());
    runner.push(exited(0, ""));

    // Act
    let started = hand_over(&layout, runner.clone()).start_keeper().await;

    // Assert
    assert_eq!(started, Ok(()));
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].program, layout.exe.to_string_lossy());
    let root = layout.root.to_string_lossy().into_owned();
    assert_eq!(calls[0].args, ["detach", "keeper", "--root", root.as_str(), "--after", "4242"]);
}

#[tokio::test]
async fn a_detach_that_exits_non_zero_fails_the_hand_over_with_what_it_said() {
    // Arrange
    let (_dir, layout) = install();
    let runner = Arc::new(FakeRunner::new());
    runner.push(exited(1, "streamloop detach: Access is denied. (os error 5)\r\n"));

    // Act
    let started = hand_over(&layout, runner).start_keeper().await;

    // Assert
    assert_eq!(started, Err("Access is denied. (os error 5)".to_string()));
}

#[tokio::test]
async fn a_detach_that_cannot_start_fails_the_hand_over() {
    // Arrange
    let (_dir, layout) = install();
    let runner = Arc::new(FakeRunner::new());
    runner.push(Err(RunError { kind: RunErrorKind::Spawn, message: "streamloop.exe: The system cannot find the file specified. (os error 2)".into() }));

    // Act
    let started = hand_over(&layout, runner).start_keeper().await;

    // Assert
    assert!(started.unwrap_err().contains("cannot find the file"));
}

#[tokio::test(start_paused = true)]
async fn a_failed_hand_over_is_tried_again_10_minutes_later() {
    // Arrange: the first detach fails, the second starts the keeper
    captured_logs();
    let (_dir, layout) = install();
    let runner = Arc::new(FakeRunner::new());
    runner.push(exited(1, "streamloop detach: no way"));
    runner.push(exited(0, ""));
    let handover = hand_over(&layout, runner.clone());
    let run = tokio::spawn(async move { handover.run(&|| true).await });

    // Act
    tokio::time::sleep(RETRY_EVERY - Duration::from_secs(1)).await;
    let tries_before = runner.calls().len();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let handed_over = run.await.unwrap();

    // Assert
    assert_eq!(RETRY_EVERY, Duration::from_secs(600));
    assert_eq!(tries_before, 1, "no second try within the 10 minutes");
    assert_eq!(runner.calls().len(), 2);
    assert!(handed_over);
    assert!(captured_logs().text().contains("Could not move off START.bat: no way. StreamLoop keeps running and tries again in 10 minutes."));
}

#[tokio::test(start_paused = true)]
async fn the_hand_over_mark_goes_after_a_failed_try_and_stays_once_the_keeper_started() {
    // Arrange: the first detach fails, the second starts the keeper
    let (_dir, layout) = install();
    let runner = Arc::new(FakeRunner::new());
    runner.push(exited(1, ""));
    runner.push(exited(0, ""));
    let handover = hand_over(&layout, runner.clone());
    let gate = handover.gate.clone();
    let run = tokio::spawn(async move { handover.run(&|| true).await });

    // Act
    tokio::time::sleep(Duration::from_secs(1)).await;
    let between_tries = gate.handing_over();
    tokio::time::sleep(RETRY_EVERY).await;
    let handed_over = run.await.unwrap();

    // Assert
    assert!(!between_tries, "a Quit may begin while the next try waits");
    assert!(handed_over);
    assert!(gate.handing_over(), "the keeper waits for this process, so a Quit now would be lost");
}

#[tokio::test(start_paused = true)]
async fn no_try_is_made_once_the_process_is_ending() {
    // Arrange: the first try fails, and the process begins to end before the next
    let (_dir, layout) = install();
    let runner = Arc::new(FakeRunner::new());
    runner.push(exited(1, ""));
    runner.push(exited(0, ""));
    let ending = Arc::new(AtomicBool::new(false));
    let handover = hand_over(&layout, runner.clone());
    let go_on = {
        let ending = ending.clone();
        move || !ending.load(Ordering::SeqCst)
    };
    let run = tokio::spawn(async move { handover.run(&go_on).await });
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Act
    ending.store(true, Ordering::SeqCst);
    let handed_over = run.await.unwrap();

    // Assert
    assert!(!handed_over);
    assert_eq!(runner.calls().len(), 1);
}

#[cfg(windows)]
#[test]
fn a_start_bat_that_cannot_be_removed_is_left_with_a_warning_and_the_readme_still_goes() {
    use std::os::windows::fs::OpenOptionsExt;
    // Arrange: START.bat held open with no sharing, as an antivirus scan can hold it
    captured_logs();
    let (_dir, layout) = install();
    std::fs::write(&layout.start_bat, "@echo off\r\n").unwrap();
    std::fs::write(&layout.readme, "read me").unwrap();
    let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&layout.start_bat).unwrap();

    // Act
    remove_start_bat(&layout, &|_: &Path| false);

    // Assert
    drop(held);
    assert!(layout.start_bat.exists());
    assert!(!layout.readme.exists());
    let logs = captured_logs().text();
    let line = format!("Could not remove {}", layout.start_bat.display());
    assert!(logs.contains(&line) && logs.contains("StreamLoop tries again at the next start."), "{logs}");
}

#[test]
fn a_missing_start_bat_and_readme_are_no_trouble() {
    // Arrange: an install that never had them
    let (_dir, layout) = install();

    // Act
    remove_start_bat(&layout, &|_: &Path| false);

    // Assert
    assert!(!layout.start_bat.exists() && !layout.readme.exists());
}

#[test]
fn the_start_bat_check_is_asked_about_this_installs_root() {
    // Arrange
    let (_dir, layout) = install();
    std::fs::write(&layout.start_bat, "@echo off\r\n").unwrap();
    let asked = std::sync::Mutex::new(Vec::new());

    // Act
    remove_start_bat(&layout, &|root: &Path| {
        asked.lock().unwrap().push(root.to_path_buf());
        true
    });

    // Assert
    assert_eq!(*asked.lock().unwrap(), [layout.root.clone()]);
    assert!(layout.start_bat.exists(), "a cmd runs it");
}
