mod support;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde_json::{json, Value};
use streamloop_common::parts::{save_manifest, saved_manifest};
use streamloop_common::paths::{Layout, PART_PATHS};
use streamloop_control::clock::TestClock;
use streamloop_control::http::{FakeHttp, HttpError, HttpResponse};
use streamloop_control::launcher::{Launcher, LauncherOptions, SpawnHandle, Spawner};
use streamloop_control::repair::{self, RepairDeps, RepairStatus, REPAIR_FAILED};
use streamloop_control::supervisor_client::fake::FakeSupervisor;
use support::release::{self, PartSpec};

const VERSION: &str = "3.3.1";
const BASE: &str = "http://127.0.0.1:9";
const FFMPEG: &[u8] = b"the ffmpeg of 3.3.1";
const SLATE: &[u8] = b"the slate of 3.3.1";

struct Rig {
    layout: Layout,
    http: Arc<FakeHttp>,
    status: Arc<Mutex<Option<RepairStatus>>>,
    deps: RepairDeps,
    parts: Vec<PartSpec>,
    manifest: Vec<u8>,
    _dir: tempfile::TempDir,
}

fn parts() -> Vec<PartSpec> {
    vec![PartSpec::new("ffmpeg/ffmpeg.exe", FFMPEG), PartSpec::new("supervisor/slate.mp4", SLATE)]
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// An install with every part in place, a release list holding `v3.3.1` with its manifest and signature, and a
/// fake GitHub that serves them and the parts.
fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let layout = Layout::new(&root);
    for rel in PART_PATHS {
        write(&layout.part(rel), b"installed");
    }
    write(&layout.exe, b"exe");
    let parts = parts();
    let manifest = release::manifest_bytes(VERSION, b"exe", BASE, &parts);
    let http = Arc::new(FakeHttp::new());
    let asset = |name: String| json!({ "name": name, "browser_download_url": format!("{BASE}/{name}") });
    let list = json!([{
        "tag_name": format!("v{VERSION}"), "draft": false, "prerelease": true, "html_url": "",
        "assets": [asset(format!("streamloop-v{VERSION}.exe")), asset(format!("streamloop-v{VERSION}.json")), asset(format!("streamloop-v{VERSION}.json.sig"))],
    }]);
    let releases = dir.path().join("releases.json");
    std::fs::write(&releases, list.to_string()).unwrap();
    http.respond(&format!("{BASE}/streamloop-v{VERSION}.json.sig"), 200, &release::sign(&manifest));
    http.respond(&format!("{BASE}/streamloop-v{VERSION}.json"), 200, std::str::from_utf8(&manifest).unwrap());
    for p in &parts {
        http.route(&p.url(BASE, VERSION), {
            let bytes = p.bytes.clone();
            move |_| Ok(HttpResponse::new(200, bytes.clone()))
        });
    }
    let status = Arc::new(Mutex::new(None));
    let deps = RepairDeps {
        layout: layout.clone(),
        http: http.clone(),
        release_key: release::public_key(),
        test_releases: Some(releases),
        version: VERSION.to_string(),
        dev_mode: false,
        status: status.clone(),
    };
    Rig { layout, http, status, deps, parts, manifest, _dir: dir }
}

impl Rig {
    fn delete(&self, rel: &str) {
        std::fs::remove_file(self.layout.part(rel)).unwrap();
    }

    fn save_manifest(&self) {
        save_manifest(&self.layout, &self.manifest).unwrap();
    }

    fn requested(&self) -> Vec<String> {
        self.http.requests().into_iter().map(|r| r.url).collect()
    }

    fn status(&self) -> Option<RepairStatus> {
        self.status.lock().unwrap().clone()
    }
}

fn not_a_part_file_left(layout: &Layout, rel: &str) -> bool {
    let mut part = layout.part(rel).into_os_string();
    part.push(".part");
    !PathBuf::from(part).exists()
}

#[tokio::test]
async fn a_missing_part_is_downloaded_from_the_saved_manifest() {
    // Arrange
    let r = rig();
    r.save_manifest();
    r.delete("ffmpeg/ffmpeg.exe");

    // Act
    let result = repair::repair(&r.deps).await;

    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(std::fs::read(r.layout.part("ffmpeg/ffmpeg.exe")).unwrap(), FFMPEG);
    assert!(not_a_part_file_left(&r.layout, "ffmpeg/ffmpeg.exe"));
    assert_eq!(r.requested(), [r.parts[0].url(BASE, VERSION)], "only the missing part is fetched, and no manifest");
    assert_eq!(r.status(), None);
}

#[tokio::test]
async fn without_a_saved_manifest_the_running_versions_manifest_is_fetched_verified_and_saved() {
    // Arrange
    let r = rig();
    r.delete("supervisor/slate.mp4");

    // Act
    let result = repair::repair(&r.deps).await;

    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(std::fs::read(&r.layout.saved_manifest).unwrap(), r.manifest, "saved as it was signed");
    assert_eq!(std::fs::read(r.layout.part("supervisor/slate.mp4")).unwrap(), SLATE);
    assert_eq!(r.status(), None);
}

#[tokio::test]
async fn a_manifest_that_is_not_signed_by_the_release_key_is_neither_saved_nor_used() {
    // Arrange
    let mut r = rig();
    r.deps.release_key = [9; 32];
    r.delete("supervisor/slate.mp4");

    // Act
    let result = repair::repair(&r.deps).await;

    // Assert
    assert_eq!(result, Err(REPAIR_FAILED.to_string()));
    assert!(!r.layout.saved_manifest.exists());
    assert!(!r.layout.part("supervisor/slate.mp4").exists());
    assert!(r.requested().iter().all(|u| !u.contains("part-")), "no part is downloaded: {:?}", r.requested());
    assert_eq!(r.status().and_then(|s| s.error), Some(REPAIR_FAILED.to_string()));
}

#[tokio::test]
async fn a_saved_manifest_of_another_version_counts_as_absent() {
    // Arrange: a rollback left 3.3.1 running with the manifest of a 3.3.2 that confirmed and was then rolled back
    let r = rig();
    let other = release::manifest_bytes("3.3.2", b"exe", BASE, &[PartSpec::new("ffmpeg/ffmpeg.exe", b"the ffmpeg of 3.3.2")]);
    save_manifest(&r.layout, &other).unwrap();
    r.delete("ffmpeg/ffmpeg.exe");

    // Act
    let result = repair::repair(&r.deps).await;

    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(saved_manifest(&r.layout).unwrap().version, VERSION);
    assert_eq!(std::fs::read(r.layout.part("ffmpeg/ffmpeg.exe")).unwrap(), FFMPEG);
}

#[tokio::test]
async fn a_dev_root_fetches_no_manifest() {
    // Arrange
    let mut r = rig();
    r.deps.dev_mode = true;
    r.delete("ffmpeg/ffmpeg.exe");

    // Act
    let result = repair::repair(&r.deps).await;

    // Assert
    assert_eq!(result, Ok(()));
    assert!(r.requested().is_empty());
    assert!(!r.layout.saved_manifest.exists());
    assert!(!r.layout.part("ffmpeg/ffmpeg.exe").exists());
    assert!(!repair::holds_launcher(&r.deps), "a dev root never holds the launcher");
}

#[tokio::test]
async fn nothing_is_repaired_while_an_update_is_confirming() {
    // Arrange
    let r = rig();
    r.save_manifest();
    r.delete("ffmpeg/ffmpeg.exe");
    write(&r.layout.landed, b"{}");

    // Act
    let result = repair::repair(&r.deps).await;

    // Assert
    assert_eq!(result, Ok(()));
    assert!(r.requested().is_empty());
    assert!(!repair::holds_launcher(&r.deps));
}

#[tokio::test]
async fn nothing_missing_means_no_repair_and_a_null_field() {
    // Arrange
    let r = rig();
    r.save_manifest();
    let rig = support::Rig::new();
    let progress = Arc::new(Mutex::new(None));
    let app = rig.app_with(|deps| deps.repair = progress.clone());

    // Act
    let result = repair::repair(&r.deps).await;
    let body = support::get(&app, "/status").await.json();

    // Assert
    assert_eq!(result, Ok(()));
    assert!(r.requested().is_empty());
    assert_eq!(r.status(), None);
    assert!(!repair::holds_launcher(&r.deps));
    assert_eq!(body["repair"], Value::Null);
}

#[tokio::test]
async fn the_status_route_carries_the_repair_progress_and_its_error() {
    // Arrange
    let rig = support::Rig::new();
    let progress = Arc::new(Mutex::new(Some(RepairStatus { received_mb: 3, total_mb: 70, error: None })));
    let app = rig.app_with(|deps| deps.repair = progress.clone());

    // Act
    let downloading = support::get(&app, "/status").await.json();
    *progress.lock().unwrap() = Some(RepairStatus { received_mb: 3, total_mb: 70, error: Some(REPAIR_FAILED.to_string()) });
    let failed = support::get(&app, "/status").await.json();

    // Assert
    assert_eq!(downloading["repair"], json!({ "receivedMb": 3, "totalMb": 70, "error": null }));
    assert_eq!(failed["repair"]["error"], REPAIR_FAILED);
}

#[tokio::test]
async fn the_total_rounds_up_and_the_received_megabytes_round_down() {
    // Arrange: one part of 1.5 MB is missing
    let mut r = rig();
    const MB: usize = 1024 * 1024;
    let big = vec![PartSpec::new("ffmpeg/ffmpeg.exe", &vec![1u8; MB + MB / 2]), PartSpec::new("supervisor/slate.mp4", SLATE)];
    r.manifest = release::manifest_bytes(VERSION, b"exe", BASE, &big);
    let bytes = big[0].bytes.clone();
    r.http.route(&big[0].url(BASE, VERSION), move |_| Ok(HttpResponse::new(200, bytes.clone())));
    r.save_manifest();
    r.delete("ffmpeg/ffmpeg.exe");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let watcher = {
        let (status, seen) = (r.status.clone(), seen.clone());
        tokio::spawn(async move {
            loop {
                if let Some(s) = status.lock().unwrap().clone() {
                    seen.lock().unwrap().push((s.received_mb, s.total_mb));
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    };

    // Act
    let result = repair::repair(&r.deps).await;
    watcher.abort();

    // Assert
    assert_eq!(result, Ok(()));
    let seen = seen.lock().unwrap().clone();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|(received, total)| *total == 2 && *received <= 1), "{seen:?}");
}

// The launcher stays down until repair has put the files back.

struct CountingSpawner(Mutex<usize>);

struct Done;

#[async_trait]
impl SpawnHandle for Done {
    async fn exit_code(self: Box<Self>) -> Option<i32> {
        Some(0)
    }
}

impl Spawner for CountingSpawner {
    fn spawn(&self, _exe: &Path, _args: &[String]) -> std::io::Result<Box<dyn SpawnHandle>> {
        *self.0.lock().unwrap() += 1;
        Ok(Box::new(Done))
    }
}

fn launcher_for(r: &Rig) -> (Launcher, Arc<CountingSpawner>) {
    let spawner = Arc::new(CountingSpawner(Mutex::new(0)));
    let client = Arc::new(FakeSupervisor::new());
    client.set_status(None);
    let launcher = Launcher::new(LauncherOptions {
        layout: r.layout.clone(),
        client,
        spawner: spawner.clone(),
        clock: Arc::new(TestClock::new(SystemTime::now())),
        debug_faults: false,
        guard: None,
        own_version: Some(VERSION.to_string()),
        on_event: Box::new(|_, _| {}),
        hold_for_start: false,
    });
    (launcher, spawner)
}

async fn settle(for_: Duration) {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let mut left = for_;
    while !left.is_zero() {
        let step = left.min(Duration::from_millis(500));
        tokio::time::advance(step).await;
        left -= step;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_repair_reports_the_text_and_holds_the_launcher() {
    // Arrange: the download fails at first, and a Start comes in meanwhile
    let r = rig();
    r.save_manifest();
    r.delete("ffmpeg/ffmpeg.exe");
    r.http.route(&r.parts[0].url(BASE, VERSION), |_| Err(HttpError::other("no connection")));
    let (launcher, spawner) = launcher_for(&r);
    let deps = Arc::new(RepairDeps { http: r.http.clone(), ..clone_deps(&r.deps) });
    let task = repair::start(deps, launcher.clone());
    launcher.start();

    // Act
    launcher.launch_now();
    settle(Duration::from_secs(30)).await;
    let during = (*spawner.0.lock().unwrap(), r.status());

    // Assert
    assert_eq!(during.0, 0, "nothing launches while repair fails");
    let failed = during.1.expect("repair status is set");
    assert_eq!(failed.error.as_deref(), Some(REPAIR_FAILED));
    assert_eq!(failed.total_mb, 1);
    assert!(not_a_part_file_left(&r.layout, "ffmpeg/ffmpeg.exe"));

    // Act: the connection is back; the next try is 60 s after the first
    let bytes = FFMPEG.to_vec();
    r.http.route(&r.parts[0].url(BASE, VERSION), move |_| Ok(HttpResponse::new(200, bytes.clone())));
    settle(Duration::from_secs(60)).await;

    // Assert
    assert_eq!(std::fs::read(r.layout.part("ffmpeg/ffmpeg.exe")).unwrap(), FFMPEG);
    assert_eq!(r.status(), None);
    assert_eq!(*spawner.0.lock().unwrap(), 1, "the Start goes through once repair has succeeded");
    task.abort();
    launcher.stop();
}

#[tokio::test(start_paused = true)]
async fn the_launcher_is_not_held_when_no_file_is_missing_and_the_manifest_fetch_fails() {
    // Arrange: nothing is missing and the running version's manifest cannot be found
    let mut r = rig();
    let list = r.deps.test_releases.clone().unwrap();
    std::fs::write(list, "[]").unwrap();
    r.deps.version = "3.3.2".into();
    let (launcher, spawner) = launcher_for(&r);
    let deps = Arc::new(clone_deps(&r.deps));
    assert!(!repair::holds_launcher(&deps));
    let task = repair::start(deps, launcher.clone());
    launcher.start();

    // Act
    settle(Duration::from_secs(30)).await;

    // Assert
    assert_eq!(*spawner.0.lock().unwrap(), 1, "the stream launches");
    assert_eq!(r.status(), None, "no repair is shown");
    task.abort();
    launcher.stop();
}

fn clone_deps(d: &RepairDeps) -> RepairDeps {
    RepairDeps {
        layout: d.layout.clone(),
        http: d.http.clone(),
        release_key: d.release_key,
        test_releases: d.test_releases.clone(),
        version: d.version.clone(),
        dev_mode: d.dev_mode,
        status: d.status.clone(),
    }
}
