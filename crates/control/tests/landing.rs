mod support;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{json, Value};
use streamloop_common::api::{ControlCmd, EncoderStatus, ReloadRequest, SupervisorStatus};
use streamloop_common::paths::Layout;
use streamloop_common::update_files::{Fs, RealFs};
use streamloop_control::clock::TestClock;
use streamloop_control::discord::{EmbedField, Level, Notifier};
use streamloop_control::events::Alert;
use streamloop_control::http::{FakeHttp, Http, HttpError, HttpRequest, HttpResponse, Progress};
use streamloop_control::landing::{
    confirm_or_roll_back, land, settle_unfinished_update, Confirmation, LandedRecord, LandingDeps, LandingGate, CONFIRM_WITHIN, FINISH_BEFORE_EXIT,
};
use streamloop_control::launcher::{Launcher, LauncherOptions, SpawnHandle, Spawner};
use streamloop_control::runner::{FakeRunner, RunOutput};
use streamloop_control::supervisor_client::{ControlResult, ReloadResult, SupervisorApi};
use streamloop_control::timeline::{EventLog, EventStore};
use streamloop_control::repair::STILL_DOWNLOADING;
use streamloop_control::updater::{BreakPolicy, UpdateStatus, Updater, UpdaterOptions, GITHUB_RELEASES_URL, OUT_OF_PLACE};
use support::captured_logs;
use support::release::PartSpec;
use tokio::time::Instant;

const OLD: &str = "3.1.0";
const NEW: &str = "3.1.1";
const NEWER: &str = "3.1.2";
const OLD_EXE: &[u8] = b"the running streamloop.exe";
const NEW_EXE: &[u8] = b"the new streamloop.exe";
const NEWER_EXE: &[u8] = b"the newer streamloop.exe";
const PID: u32 = 4242;
const INSTALLING: &str = "Installing StreamLoop 3.1.1. The stream restarts.";
const INSTALLING_HELD: &str = "Installing StreamLoop 3.1.1. The stream stays stopped.";
const UPDATED: &str = "Updated to StreamLoop 3.1.1.";
const WENT_BACK: &str = "The update to 3.1.1 did not come up, so StreamLoop went back to 3.1.0.";
const RESTARTED: &str = "StreamLoop was restarted during the update.";

// Harness

fn status(version: &str, encoder_alive: bool) -> SupervisorStatus {
    SupervisorStatus {
        state: Some("playing".into()),
        version: Some(version.into()),
        encoder: Some(EncoderStatus { alive: Some(encoder_alive), uptime_s: Some(encoder_alive.then_some(100)), ..EncoderStatus::default() }),
        ..SupervisorStatus::default()
    }
}

/// The supervisor on 4417: answers what the test sets, and stops answering on `/shutdown` unless told to ignore it.
#[derive(Default)]
struct Sup {
    status: Mutex<Option<SupervisorStatus>>,
    ignores_shutdown: AtomicBool,
    shutdowns: AtomicUsize,
    /// Runs inside the shutdown call, so after the stop and before the swap.
    on_shutdown: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Sup {
    fn answer(&self, s: Option<SupervisorStatus>) {
        *self.status.lock().unwrap() = s;
    }

    fn answering(&self) -> bool {
        self.status.lock().unwrap().is_some()
    }
}

#[async_trait]
impl SupervisorApi for Sup {
    async fn status(&self) -> Option<SupervisorStatus> {
        self.status.lock().unwrap().clone()
    }

    async fn control(&self, _: ControlCmd, _: Option<u32>, _: Option<String>, _: Option<String>) -> ControlResult {
        ControlResult::default()
    }

    async fn reload(&self, _: ReloadRequest) -> ReloadResult {
        ReloadResult::default()
    }

    async fn shutdown(&self) -> bool {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        let hook = self.on_shutdown.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if !self.ignores_shutdown.load(Ordering::SeqCst) {
            self.answer(None);
        }
        true
    }
}

/// The exe, its arguments and the exe's bytes at the launch.
type Spawn = (PathBuf, Vec<String>, Vec<u8>);

/// Records each launch; the supervisor it starts answers with that exe's version, on air.
struct Spawns {
    sup: Arc<Sup>,
    calls: Mutex<Vec<Spawn>>,
    /// For the next launch only: its supervisor answers this long after the spawn, and its helper exits then.
    late: Mutex<Option<Duration>>,
    /// When that late launch's helper exited.
    late_handed_off: Arc<Mutex<Option<Instant>>>,
}

/// The `launch` helper, which exits 0 once the supervisor holds its port.
struct HandedOff;

const HAND_OFF: Duration = Duration::from_secs(2);

#[async_trait]
impl SpawnHandle for HandedOff {
    async fn exit_code(self: Box<Self>) -> Option<i32> {
        tokio::time::sleep(HAND_OFF).await;
        Some(0)
    }
}

/// A late launch's helper, which exits once its supervisor answers.
struct HandsOffLate(tokio::sync::oneshot::Receiver<()>);

#[async_trait]
impl SpawnHandle for HandsOffLate {
    async fn exit_code(self: Box<Self>) -> Option<i32> {
        let _ = self.0.await;
        Some(0)
    }
}

impl Spawner for Spawns {
    fn spawn(&self, exe: &Path, args: &[String]) -> std::io::Result<Box<dyn SpawnHandle>> {
        let bytes = std::fs::read(exe)?;
        let version = match bytes.as_slice() {
            b if b == NEW_EXE => NEW,
            b if b == NEWER_EXE => NEWER,
            _ => OLD,
        };
        self.calls.lock().unwrap().push((exe.to_path_buf(), args.to_vec(), bytes));
        let Some(after) = self.late.lock().unwrap().take() else {
            self.sup.answer(Some(status(version, true)));
            return Ok(Box::new(HandedOff));
        };
        let (up, handed_off) = tokio::sync::oneshot::channel();
        let (sup, at) = (self.sup.clone(), self.late_handed_off.clone());
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            sup.answer(Some(status(version, true)));
            *at.lock().unwrap() = Some(Instant::now());
            let _ = up.send(());
        });
        Ok(Box::new(HandsOffLate(handed_off)))
    }
}

impl Spawns {
    fn all(&self) -> Vec<Spawn> {
        self.calls.lock().unwrap().clone()
    }

    /// Until the launcher has spawned `n` launches in all.
    async fn wait_for(&self, n: usize) {
        let until = Instant::now() + Duration::from_secs(30);
        while self.all().len() < n {
            assert!(Instant::now() < until, "the launcher did not spawn {n} launches");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn late_handed_off(&self) -> Instant {
        self.late_handed_off.lock().unwrap().expect("the late launch's helper exited")
    }
}

#[derive(Default)]
struct Posts(Mutex<Vec<String>>);

impl Posts {
    fn push(&self, s: String) {
        self.0.lock().unwrap().push(s);
    }

    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn criticals(&self) -> Vec<String> {
        self.all().into_iter().filter(|p| p.starts_with("critical: ")).collect()
    }
}

#[async_trait]
impl Notifier for Posts {
    async fn notify_critical(&self, message: &str) {
        self.push(format!("critical: {message}"));
    }

    async fn notify_event(&self, alert: Alert) {
        let vars: Vec<String> = alert.vars.iter().map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default())).collect();
        self.push(format!("{}/{}: {}", alert.kind.as_str(), alert.level.as_str(), vars.join(",")));
    }

    async fn notify_twitch_mismatch(&self, _: &str) {
        unreachable!("the landing never reports a Twitch mismatch")
    }

    async fn notify_twitch_restart(&self, _: &str) {
        unreachable!("the landing never reports a Twitch restart")
    }

    async fn send(&self, content: &str, level: Level, _: Option<Vec<EmbedField>>) {
        self.push(format!("send/{}: {content}", level.as_str()));
    }

    async fn flush(&self) {
        self.push("flush".into());
    }
}

/// FakeHttp with a delay on requests, and on downloads after they report half their bytes.
#[derive(Default)]
struct SlowHttp {
    inner: FakeHttp,
    send_delay: Mutex<Duration>,
    download_delay: Mutex<Duration>,
}

#[async_trait]
impl Http for SlowHttp {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let delay = *self.send_delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        self.inner.send(req).await
    }

    async fn download(&self, url: &str, dest: &Path) -> Result<u64, HttpError> {
        self.download_with_progress(url, dest, &|_, _| {}).await
    }

    async fn download_with_progress(&self, url: &str, dest: &Path, progress: &Progress<'_>) -> Result<u64, HttpError> {
        let delay = *self.download_delay.lock().unwrap();
        progress(1, Some(2));
        tokio::time::sleep(delay).await;
        self.inner.download_with_progress(url, dest, progress).await
    }
}

type Kills = Arc<Mutex<Vec<(u32, Instant)>>>;

struct Rig {
    deps: LandingDeps,
    sup: Arc<Sup>,
    spawns: Arc<Spawns>,
    kills: Kills,
    posts: Arc<Posts>,
    http: Arc<SlowHttp>,
    runner: Arc<FakeRunner>,
    clock: Arc<TestClock>,
    layout: Layout,
    _dir: tempfile::TempDir,
}

/// An install in a temp root with a space and an Ö, running `version` from `exe_bytes`.
fn rig(version: &str, exe_bytes: &[u8], runner: Arc<FakeRunner>, hold_for_start: bool) -> Rig {
    let dir = tempfile::Builder::new().prefix("sl3 Ö land").tempdir().unwrap();
    let layout = Layout::new(dir.path());
    std::fs::create_dir_all(&layout.app_dir).unwrap();
    std::fs::write(&layout.exe, exe_bytes).unwrap();
    let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(1_792_929_600)));
    let http = Arc::new(SlowHttp::default());
    offer(&http, NEW, NEW_EXE);
    let sup = Arc::new(Sup::default());
    let spawns = Arc::new(Spawns { sup: sup.clone(), calls: Mutex::new(Vec::new()), late: Mutex::new(None), late_handed_off: Arc::default() });
    let posts = Arc::new(Posts::default());
    let kills: Kills = Arc::new(Mutex::new(Vec::new()));
    let updater = Updater::new(UpdaterOptions {
        current: version.into(),
        dev_mode: false,
        http: http.clone(),
        runner: runner.clone(),
        clock: clock.clone(),
        layout: layout.clone(),
        releases_url: GITHUB_RELEASES_URL.into(),
        test_releases: None,
        policy: BreakPolicy::default(),
        release_key: support::release::public_key(),
        under_start_bat: false,
    });
    let launcher = Launcher::new(LauncherOptions {
        layout: layout.clone(),
        client: sup.clone(),
        spawner: spawns.clone(),
        clock: clock.clone(),
        debug_faults: false,
        guard: None,
        own_version: Some(version.into()),
        on_event: Box::new(|_, _| {}),
        hold_for_start,
    });
    let (port_sup, kill_sup, kill_log) = (sup.clone(), sup.clone(), kills.clone());
    let deps = LandingDeps {
        layout: layout.clone(),
        updater,
        launcher,
        client: sup.clone(),
        notifier: posts.clone(),
        timeline: Arc::new(EventLog::new(EventStore::new(&layout.app_logs, clock.clone()))),
        clock: clock.clone(),
        runner: runner.clone(),
        kill_tree: Arc::new(move |pid| {
            kill_log.lock().unwrap().push((pid, Instant::now()));
            kill_sup.answer(None);
        }),
        pid_on_port: Arc::new(move |port| (port == 4417 && port_sup.answering()).then_some(PID)),
        first_run: Arc::new(|| false),
        fs: Arc::new(RealFs),
        gate: LandingGate::default(),
    };
    Rig { deps, sup, spawns, kills, posts, http, runner, clock, layout, _dir: dir }
}

const GH: &str = "https://github.com/Sponsorn/streamloop/releases/download";

/// GitHub offers `version`, whose exe is `bytes`. A later offer replaces an earlier one.
fn offer(http: &SlowHttp, version: &str, bytes: &[u8]) {
    offer_with(http, version, bytes, &[]);
}

/// `offer` with `parts` in the manifest, each served at its URL.
fn offer_with(http: &SlowHttp, version: &str, bytes: &[u8], parts: &[PartSpec]) {
    let names = [format!("streamloop-v{version}.exe"), format!("streamloop-v{version}.json"), format!("streamloop-v{version}.json.sig")];
    let assets: Vec<Value> = names.iter().map(|n| json!({ "name": n, "browser_download_url": format!("{GH}/v{version}/{n}") })).collect();
    let list = json!([{ "tag_name": format!("v{version}"), "draft": false, "prerelease": true, "assets": assets }]).to_string();
    http.inner.respond(GITHUB_RELEASES_URL, 200, &list);
    http.inner.respond(&format!("{GH}/v{version}/streamloop-v{version}.exe"), 200, std::str::from_utf8(bytes).unwrap());
    let manifest = support::release::manifest_bytes(version, bytes, GH, parts);
    http.inner.respond(&format!("{GH}/v{version}/streamloop-v{version}.json"), 200, std::str::from_utf8(&manifest).unwrap());
    http.inner.respond(&format!("{GH}/v{version}/streamloop-v{version}.json.sig"), 200, &support::release::sign(&manifest));
    for part in parts {
        let body = part.bytes.clone();
        http.inner.route(&part.url(GH, version), move |_| Ok(HttpResponse::new(200, body.clone())));
    }
}

/// The two parts every part landing here replaces, by path.
const PARTS: [&str; 2] = ["ffmpeg/ffmpeg.exe", "yt-dlp/deno.exe"];

fn old_part(rel: &str) -> Vec<u8> {
    format!("the running {rel}").into_bytes()
}

fn new_part(rel: &str) -> Vec<u8> {
    format!("the new {rel}").into_bytes()
}

fn new_parts() -> Vec<PartSpec> {
    PARTS.iter().map(|rel| PartSpec::new(rel, &new_part(rel))).collect()
}

fn part_names() -> Vec<String> {
    PARTS.iter().map(|rel| rel.to_string()).collect()
}

/// Writes `bytes` at `path`, with its folder.
fn put(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// The old control process: OLD on air with the running parts, and NEW staged in `_update\` with new ones.
async fn part_landing_rig() -> Rig {
    let runner = Arc::new(FakeRunner::new());
    runner.push(Ok(RunOutput::ok(&format!("{NEW}\r\n"))));
    let r = rig(OLD, OLD_EXE, runner, false);
    for rel in PARTS {
        put(&r.layout.part(rel), &old_part(rel));
    }
    offer_with(&r.http, NEW, NEW_EXE, &new_parts());
    r.deps.updater.check().await;
    r.deps.updater.wait_for_stage().await;
    assert_eq!(r.deps.updater.staged_version().as_deref(), Some(NEW), "the exe and the parts were staged");
    r.sup.answer(Some(status(OLD, true)));
    r.deps.launcher.start();
    tokio::time::sleep(Duration::from_millis(100)).await;
    r
}

/// The real disk, except that the renames named, counted from 1, are refused as a held file would be.
struct FailingFs {
    fail_at: Vec<usize>,
    renames: AtomicUsize,
}

impl FailingFs {
    fn at(renames: &[usize]) -> Arc<FailingFs> {
        Arc::new(FailingFs { fail_at: renames.to_vec(), renames: AtomicUsize::new(0) })
    }
}

impl Fs for FailingFs {
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        if self.fail_at.contains(&(self.renames.fetch_add(1, Ordering::SeqCst) + 1)) {
            return Err(std::io::Error::from_raw_os_error(5));
        }
        RealFs.rename(from, to)
    }

    fn exists(&self, p: &Path) -> bool {
        RealFs.exists(p)
    }

    fn remove(&self, p: &Path) -> std::io::Result<()> {
        RealFs.remove(p)
    }
}

/// The old control process: OLD on air, the launcher watching, and NEW staged in `_update\`.
async fn landing_rig() -> Rig {
    landing_rig_with(false, true).await
}

/// `on_air` false: nothing has run since the start, so a start hold is still on.
async fn landing_rig_with(hold_for_start: bool, on_air: bool) -> Rig {
    let runner = Arc::new(FakeRunner::new());
    runner.push(Ok(RunOutput::ok(&format!("{NEW}\r\n"))));
    let r = rig(OLD, OLD_EXE, runner, hold_for_start);
    r.deps.updater.check().await;
    r.deps.updater.wait_for_stage().await;
    assert_eq!(r.deps.updater.staged_version().as_deref(), Some(NEW), "the exe was staged");
    if on_air {
        r.sup.answer(Some(status(OLD, true)));
    }
    r.deps.launcher.start();
    // The launcher's first poll sees the stream.
    tokio::time::sleep(Duration::from_millis(100)).await;
    r
}

/// The old control process with NEW offered but not staged: its background stage got a wrong `--version`.
async fn unstaged_rig(second_version_answer: &str) -> Rig {
    let runner = Arc::new(FakeRunner::new());
    runner.push(Ok(RunOutput::ok("3.0.9\r\n")));
    runner.push(Ok(RunOutput::ok(&format!("{second_version_answer}\r\n"))));
    let r = rig(OLD, OLD_EXE, runner, false);
    r.deps.updater.check().await;
    r.deps.updater.wait_for_stage().await;
    assert_eq!(r.deps.updater.staged_version(), None, "the first stage failed");
    r.sup.answer(Some(status(OLD, true)));
    r.deps.launcher.start();
    tokio::time::sleep(Duration::from_millis(100)).await;
    r
}

const STATE_AT_START: &str = r#"{
  "from": "3.1.0",
  "to": "3.1.1",
  "parts": [],
  "folders": [],
  "step": "start",
  "result": "running",
  "reason": null,
  "startedAt": "2026-10-25T12:00:00.000Z",
  "stepStartedAt": "2026-10-25T12:00:21.000Z",
  "baseline": null
}"#;

fn record(on_air: bool, held: bool) -> LandedRecord {
    LandedRecord { from: OLD.into(), to: NEW.into(), on_air, held, ..Default::default() }
}

fn part_record(on_air: bool, held: bool) -> LandedRecord {
    LandedRecord { parts: part_names(), ..record(on_air, held) }
}

/// The new control process right after a landing: NEW in place, OLD kept as `.old`, the record in `_update\`.
fn confirming_rig(record: LandedRecord, hold_for_start: bool) -> Rig {
    let r = rig(NEW, NEW_EXE, Arc::new(FakeRunner::new()), hold_for_start);
    std::fs::write(&r.layout.exe_old, OLD_EXE).unwrap();
    std::fs::create_dir_all(&r.layout.update_dir).unwrap();
    std::fs::write(&r.layout.landed, serde_json::to_string(&record).unwrap()).unwrap();
    std::fs::create_dir_all(&r.layout.data).unwrap();
    std::fs::write(&r.layout.update_state, STATE_AT_START).unwrap();
    r
}

/// `confirming_rig` after a landing that also swapped `PARTS`: each new part in place, its old one as `.old`, and
/// the verified manifest in `_update\`.
fn confirming_parts_rig(record: LandedRecord) -> Rig {
    let r = confirming_rig(record, false);
    for rel in PARTS {
        put(&r.layout.part(rel), &new_part(rel));
        put(&Layout::old_of(&r.layout.part(rel)), &old_part(rel));
    }
    std::fs::write(&r.layout.staged_manifest, staged_manifest()).unwrap();
    r
}

fn staged_manifest() -> Vec<u8> {
    support::release::manifest_bytes(NEW, NEW_EXE, GH, &new_parts())
}

fn check_failing(line: &str) -> RunOutput {
    RunOutput { code: Some(1), stdout: Vec::new(), stderr: format!("streamloop-supervisor check: {line}\r\n").into_bytes() }
}

impl Rig {
    /// Gives the launcher time to act on its own, after a landing that did not wait for a launch.
    async fn settle(&self) {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }

    fn read(&self, path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap_or_default()
    }

    fn timeline(&self) -> Vec<String> {
        self.deps.timeline.entries().into_iter().map(|e| e.message).collect()
    }

    fn update_state(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.layout.update_state).unwrap()).unwrap()
    }

    fn rolled_back(&self) -> Option<LandedRecord> {
        LandedRecord::read(&self.layout.rolled_back)
    }

    fn fail_the_second_rename(&self) {
        let staged = self.layout.staged_exe.clone();
        *self.sup.on_shutdown.lock().unwrap() = Some(Box::new(move || std::fs::remove_file(&staged).unwrap()));
    }

    /// When `/shutdown` arrives, and whether a supervisor answered at that moment.
    fn watch_shutdown(&self) -> Arc<Mutex<Option<(Instant, bool)>>> {
        let seen = Arc::new(Mutex::new(None));
        let (slot, sup) = (seen.clone(), Arc::downgrade(&self.sup));
        *self.sup.on_shutdown.lock().unwrap() = Some(Box::new(move || {
            let answering = sup.upgrade().is_some_and(|s| s.answering());
            *slot.lock().unwrap() = Some((Instant::now(), answering));
        }));
        seen
    }
}

fn shutdown_seen(seen: &Mutex<Option<(Instant, bool)>>) -> (Instant, bool) {
    seen.lock().unwrap().expect("the supervisor was asked to shut down")
}

// land

#[tokio::test(start_paused = true)]
async fn swaps_the_exe_and_keeps_the_old_one() {
    // Arrange
    let r = landing_rig().await;
    // Act
    let result = land(&r.deps).await;
    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert_eq!(r.read(&r.layout.exe_old), OLD_EXE);
    assert!(!r.layout.staged_exe.exists());
    assert_eq!(LandedRecord::read(&r.layout.landed), Some(record(true, false)));
}

#[tokio::test(start_paused = true)]
async fn launches_from_the_new_exe_after_the_swap() {
    // Arrange
    let r = landing_rig().await;
    let started = Instant::now();
    // Act
    land(&r.deps).await.unwrap();
    // Assert: the launch helper has exited before the caller exits 75
    assert!(started.elapsed() >= HAND_OFF, "returned before the launch ended");
    let spawns = r.spawns.all();
    assert_eq!(spawns.len(), 1);
    let (exe, args, bytes) = &spawns[0];
    assert_eq!(exe, &r.layout.exe);
    assert_eq!(bytes.as_slice(), NEW_EXE);
    assert_eq!(args, &["launch".to_string(), "--root".to_string(), r.layout.root.to_string_lossy().into_owned()]);
}

#[tokio::test(start_paused = true)]
async fn does_not_launch_when_stopped_from_the_dashboard() {
    // Arrange: Stop, and the supervisor has drained
    let r = landing_rig().await;
    r.deps.launcher.mark_stopped_by_user();
    r.sup.answer(None);
    tokio::time::sleep(Duration::from_secs(3)).await;
    // Act
    let result = land(&r.deps).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert!(r.spawns.all().is_empty());
    assert!(r.layout.stopped_marker.exists());
    let landed = LandedRecord::read(&r.layout.landed).unwrap();
    assert_eq!((landed.on_air, landed.held), (false, true));
    assert!(r.timeline().contains(&INSTALLING_HELD.to_string()), "{:?}", r.timeline());
    assert!(r.posts.all().contains(&format!("recovery/info: step={INSTALLING_HELD}")), "{:?}", r.posts.all());
}

#[tokio::test(start_paused = true)]
async fn a_landing_while_waiting_for_start_does_not_relaunch_and_stays_held() {
    // Arrange: autoStartStream off and Start not pressed, so nothing runs
    let r = landing_rig_with(true, false).await;
    // Act
    let result = land(&r.deps).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert!(r.spawns.all().is_empty());
    assert!(r.layout.waiting_for_start.exists());
    assert!(r.deps.launcher.is_waiting_for_start());
    assert_eq!(LandedRecord::read(&r.layout.landed).map(|l| l.held), Some(true));
    assert!(r.timeline().contains(&INSTALLING_HELD.to_string()), "{:?}", r.timeline());
    assert!(!r.timeline().contains(&INSTALLING.to_string()));
}

#[tokio::test(start_paused = true)]
async fn an_on_air_landing_relaunches_even_with_auto_start_off() {
    // Arrange: held at start, and a supervisor that came up since ended the hold
    let r = landing_rig_with(true, true).await;
    assert!(!r.deps.launcher.is_waiting_for_start(), "the running supervisor ended the start hold");
    // Act
    land(&r.deps).await.unwrap();
    // Assert
    let spawns = r.spawns.all();
    assert_eq!(spawns.len(), 1);
    assert_eq!(spawns[0].2.as_slice(), NEW_EXE);
    assert_eq!(LandedRecord::read(&r.layout.landed).map(|l| l.held), Some(false));
}

#[tokio::test(start_paused = true)]
async fn on_air_comes_from_the_launchers_last_status_when_the_probe_fails() {
    // Arrange: the launcher saw the stream on air; the landing's own probe gets no answer
    let r = landing_rig().await;
    r.sup.answer(None);
    // Act
    land(&r.deps).await.unwrap();
    // Assert
    assert_eq!(LandedRecord::read(&r.layout.landed).map(|l| l.on_air), Some(true));
}

#[tokio::test(start_paused = true)]
async fn a_failed_second_rename_restores_the_old_exe() {
    // Arrange: the staged exe is gone by the time it is moved into place
    let r = landing_rig().await;
    r.fail_the_second_rename();
    // Act
    let result = land(&r.deps).await;
    r.settle().await;
    // Assert
    assert!(result.is_err());
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.exe_old.exists());
    assert!(!r.layout.landed.exists());
    assert_eq!(r.deps.updater.status().status, UpdateStatus::Error);
    let spawns = r.spawns.all();
    assert_eq!(spawns.len(), 1);
    assert_eq!(spawns[0].2.as_slice(), OLD_EXE);
}

#[tokio::test(start_paused = true)]
async fn a_landing_swaps_the_staged_parts_and_records_them() {
    // Arrange
    let r = part_landing_rig().await;
    // Act
    let result = land(&r.deps).await;
    // Assert
    assert_eq!(result, Ok(()));
    for rel in PARTS {
        let live = r.layout.part(rel);
        assert_eq!(r.read(&live), new_part(rel), "{rel}");
        assert_eq!(r.read(&Layout::old_of(&live)), old_part(rel), "{rel}");
        assert!(!r.layout.staged_part(rel).exists(), "{rel}");
    }
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert_eq!(r.read(&r.layout.exe_old), OLD_EXE);
    assert_eq!(LandedRecord::read(&r.layout.landed), Some(part_record(true, false)));
    let spawns = r.spawns.all();
    assert_eq!((spawns.len(), spawns[0].2.as_slice()), (1, NEW_EXE));
}

#[tokio::test(start_paused = true)]
async fn a_failed_part_rename_relaunches_the_old_supervisor() {
    // Arrange: the second rename, the new ffmpeg into place, is refused
    let mut r = part_landing_rig().await;
    r.deps.fs = FailingFs::at(&[2]);
    // Act
    let result = land(&r.deps).await;
    r.settle().await;
    // Assert: the update did not land, and the old files are where they were
    let reason = result.unwrap_err();
    assert!(reason.starts_with(&format!("The new {} could not be moved into place", Path::new("ffmpeg").join("ffmpeg.exe").display())), "{reason}");
    for rel in PARTS {
        let live = r.layout.part(rel);
        assert_eq!(r.read(&live), old_part(rel), "{rel}");
        assert!(!Layout::old_of(&live).exists(), "{rel}");
        assert_eq!(r.read(&r.layout.staged_part(rel)), new_part(rel), "{rel}");
    }
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.exe_old.exists());
    assert!(!r.layout.landed.exists());
    assert_eq!(r.deps.updater.status().status, UpdateStatus::Error);
    let failure = format!("The update to 3.1.1 failed at replacing files: {}. Still on 3.1.0.", reason.trim_end_matches('.'));
    assert!(r.timeline().contains(&failure), "{:?}", r.timeline());
    let spawns = r.spawns.all();
    assert_eq!((spawns.len(), spawns[0].2.as_slice()), (1, OLD_EXE));
}

#[tokio::test(start_paused = true)]
async fn a_landing_with_a_staged_part_missing_leaves_the_stream_alone() {
    // Arrange: a staged part went missing after the staging
    let r = part_landing_rig().await;
    std::fs::remove_file(r.layout.staged_part(PARTS[1])).unwrap();
    // Act
    let result = land(&r.deps).await;
    // Assert
    assert_eq!(result, Err("No update is staged.".to_string()));
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 0);
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert_eq!(r.read(&r.layout.part(PARTS[0])), old_part(PARTS[0]));
    assert!(!r.layout.landed.exists());
    assert!(!r.deps.landing_in_progress());
}

#[tokio::test(start_paused = true)]
async fn a_landing_is_refused_while_repair_holds_the_launcher() {
    // Arrange: the new files are staged and a part is being downloaded
    let r = part_landing_rig().await;
    r.deps.launcher.hold_for_repair();
    // Act
    let result = land(&r.deps).await;
    // Assert
    assert_eq!(result, Err(STILL_DOWNLOADING.to_string()));
    assert_eq!(r.deps.updater.status().error.as_deref(), Some(STILL_DOWNLOADING));
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 0, "the supervisor was not stopped");
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.landed.exists());
}

#[tokio::test(start_paused = true)]
async fn a_landing_whose_undo_fails_marks_its_record_and_exits_for_a_start_that_puts_the_files_back() {
    // Arrange: the new deno into place is refused (rename 4), and so is the undo of deno's `.old` (rename 5)
    let mut r = part_landing_rig().await;
    r.deps.fs = FailingFs::at(&[4, 5]);
    let deno = r.layout.part(PARTS[1]);
    // Act
    let result = land(&r.deps).await;
    r.settle().await;
    let kept = LandedRecord::read(&r.layout.landed);
    let deno_missing = !deno.exists();
    let spawned = r.spawns.all().len();
    let staged_again = r.deps.updater.stage().await;
    let criticals_at_landing = criticals(&r);
    r.deps.fs = Arc::new(RealFs);
    let next_start = confirm_or_roll_back(&r.deps, kept.clone().unwrap(), CONFIRM_WITHIN).await;
    // Assert: `Ok`, so the caller exits 75; the record is marked and nothing started on the mixed files
    assert_eq!(result, Ok(()));
    assert_eq!(kept, Some(LandedRecord { undo_failed: true, ..part_record(true, false) }));
    assert!(deno_missing, "deno was left between its two renames");
    assert_eq!(spawned, 0, "no supervisor started on the mixed files");
    assert!(r.deps.landing_in_progress(), "the read-back and the playlist fetches stay held until the exit");
    assert_eq!(staged_again, Err(OUT_OF_PLACE.to_string()));
    assert_eq!(r.deps.updater.status().status, UpdateStatus::Error);
    // Assert: one critical, also on the timeline, names what stayed out of place
    let deno_old = Path::new("yt-dlp").join("deno.exe.old").display().to_string();
    assert_eq!(criticals_at_landing.len(), 1, "{criticals_at_landing:?}");
    let said = &criticals_at_landing[0];
    assert!(said.contains(&format!("{deno_old} could not be renamed back either (")), "{said}");
    assert!(said.ends_with(" StreamLoop restarts to put the old files back."), "{said}");
    assert!(r.timeline().contains(said), "{:?}", r.timeline());
    // Assert: the next start put the files back and dropped the record, with no second critical
    assert_eq!(next_start, Confirmation::Confirmed);
    for rel in PARTS {
        let live = r.layout.part(rel);
        assert_eq!(r.read(&live), old_part(rel), "{rel}");
        assert!(!Layout::old_of(&live).exists(), "{rel}");
    }
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.landed.exists());
    assert_eq!(criticals(&r), criticals_at_landing);
}

/// The criticals sent so far, without their `critical: ` prefix.
fn criticals(r: &Rig) -> Vec<String> {
    r.posts.all().into_iter().filter_map(|p| p.strip_prefix("critical: ").map(str::to_string)).collect()
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn a_locked_staged_exe_leaves_the_old_one_in_place() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    // Arrange: antivirus holds the staged exe open without share-delete for the whole landing
    let r = landing_rig().await;
    let lock = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&r.layout.staged_exe).unwrap();
    // Act
    let result = land(&r.deps).await;
    r.settle().await;
    drop(lock);
    // Assert
    let reason = result.unwrap_err();
    assert!(reason.starts_with("The new streamloop.exe could not be moved into place"), "{reason}");
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert_eq!(r.read(&r.layout.staged_exe), NEW_EXE);
    assert!(!r.layout.exe_old.exists());
    assert!(!r.layout.landed.exists());
    assert_eq!(r.deps.updater.status().status, UpdateStatus::Error);
    let spawns = r.spawns.all();
    assert_eq!(spawns.len(), 1);
    assert_eq!(spawns[0].2.as_slice(), OLD_EXE);
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn a_held_old_exe_fails_the_landing_as_any_failed_swap_does() {
    // Arrange: the app of an earlier update still runs from the streamloop.exe.old it left
    let r = landing_rig().await;
    std::fs::write(&r.layout.exe_old, b"an earlier streamloop.exe").unwrap();
    let held = hold(&r.layout.exe_old);
    // Act
    let result = land(&r.deps).await;
    r.settle().await;
    drop(held);
    // Assert
    let reason = result.unwrap_err();
    assert!(reason.starts_with("streamloop.exe could not be renamed to streamloop.exe.old"), "{reason}");
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert_eq!(r.read(&r.layout.staged_exe), NEW_EXE);
    assert!(!r.layout.landed.exists());
    assert_eq!(r.deps.updater.status().status, UpdateStatus::Error);
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("swap"), Some("failed")));
    let spawns = r.spawns.all();
    assert_eq!(spawns.len(), 1);
    assert_eq!(spawns[0].2.as_slice(), OLD_EXE);
}

#[tokio::test(start_paused = true)]
async fn ends_a_supervisor_that_ignores_shutdown_after_20_s() {
    // Arrange
    let r = landing_rig().await;
    r.sup.ignores_shutdown.store(true, Ordering::SeqCst);
    let started = Instant::now();
    // Act
    let result = land(&r.deps).await;
    // Assert
    let kills = r.kills.lock().unwrap().clone();
    assert_eq!(kills.len(), 1);
    assert_eq!(kills[0].0, PID);
    let at = kills[0].1.duration_since(started);
    assert!(at >= Duration::from_secs(20) && at < Duration::from_secs(21), "killed at {at:?}");
    assert_eq!(result, Ok(()));
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
}

#[tokio::test(start_paused = true)]
async fn a_landing_stops_the_supervisor_only_once_a_launch_under_way_has_handed_off() {
    // Arrange: nothing answers, so the launcher relaunches; that supervisor answers 1 s after the spawn, when its helper exits
    let r = landing_rig_with(false, false).await;
    *r.spawns.late.lock().unwrap() = Some(Duration::from_secs(1));
    r.spawns.wait_for(1).await;
    let shutdown = r.watch_shutdown();
    // Act
    let result = land(&r.deps).await;
    // Assert
    assert_eq!(result, Ok(()));
    let (asked_at, answering) = shutdown_seen(&shutdown);
    let handed_off = r.spawns.late_handed_off();
    assert!(asked_at >= handed_off, "asked {:?} before the helper exited", handed_off.duration_since(asked_at));
    assert!(answering, "the shutdown reached the supervisor that launch brought up");
}

#[tokio::test(start_paused = true)]
async fn a_landing_stops_the_supervisor_after_10_s_when_a_launch_under_way_never_hands_off() {
    // Arrange: a relaunch whose helper outlives the landing
    let r = landing_rig_with(false, false).await;
    *r.spawns.late.lock().unwrap() = Some(Duration::from_secs(3600));
    r.spawns.wait_for(1).await;
    let shutdown = r.watch_shutdown();
    let started = Instant::now();
    // Act
    let result = land(&r.deps).await;
    // Assert
    assert_eq!(result, Ok(()));
    let waited = shutdown_seen(&shutdown).0.duration_since(started);
    assert!(waited >= Duration::from_secs(10) && waited < Duration::from_secs(11), "asked after {waited:?}");
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
}

#[tokio::test(start_paused = true)]
async fn two_landings_at_once_swap_once() {
    // Arrange
    let r = landing_rig().await;
    // Act
    let (first, second) = tokio::join!(land(&r.deps), land(&r.deps));
    // Assert
    assert_eq!((first, second), (Ok(()), Ok(())));
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert_eq!(r.read(&r.layout.exe_old), OLD_EXE);
    assert_eq!(r.spawns.all().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_landing_after_one_went_through_lands_nothing_more() {
    // Arrange
    let r = landing_rig().await;
    land(&r.deps).await.unwrap();
    // Act
    let again = land(&r.deps).await;
    // Assert
    assert_eq!(again, Ok(()));
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(r.read(&r.layout.exe_old), OLD_EXE);
    assert_eq!(r.spawns.all().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_landing_waits_for_a_check_in_flight_and_lands_what_it_staged() {
    // Arrange: NEW is staged, and a slow check is finding NEWER when the landing starts
    let r = landing_rig().await;
    offer(&r.http, NEWER, NEWER_EXE);
    r.runner.push(Ok(RunOutput::ok(&format!("{NEWER}\r\n"))));
    r.clock.advance(Duration::from_secs(61));
    *r.http.send_delay.lock().unwrap() = Duration::from_secs(5);
    let updater = r.deps.updater.clone();
    let check = tokio::spawn(async move { updater.check().await });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    *r.http.send_delay.lock().unwrap() = Duration::ZERO;
    let started = Instant::now();
    // Act
    let result = land(&r.deps).await;
    check.await.unwrap();
    // Assert
    assert_eq!(result, Ok(()));
    assert!(started.elapsed() >= Duration::from_secs(5), "the landing did not wait for the check");
    assert_eq!(r.read(&r.layout.exe), NEWER_EXE);
    assert_eq!(LandedRecord::read(&r.layout.landed).map(|l| l.to), Some(NEWER.to_string()));
}

#[tokio::test(start_paused = true)]
async fn installing_goes_to_the_timeline_and_to_discord_under_recovery_before_the_exit() {
    // Arrange
    let r = landing_rig().await;
    // Act
    land(&r.deps).await.unwrap();
    // Assert
    assert!(r.timeline().contains(&INSTALLING.to_string()));
    let posts = r.posts.all();
    let info = posts.iter().position(|p| p == &format!("recovery/info: step={INSTALLING}")).expect("the info was sent");
    assert!(posts[info..].contains(&"flush".to_string()), "flushed after the info: {posts:?}");
}

#[tokio::test(start_paused = true)]
async fn writes_the_update_progress_in_masters_shape() {
    // Arrange
    let r = landing_rig().await;
    // Act
    land(&r.deps).await.unwrap();
    // Assert
    let text = std::fs::read_to_string(&r.layout.update_state).unwrap();
    let keys = ["\"from\"", "\"to\"", "\"parts\"", "\"folders\"", "\"step\"", "\"result\"", "\"reason\"", "\"startedAt\"", "\"stepStartedAt\"", "\"baseline\""];
    let at: Vec<usize> = keys.iter().map(|k| text.find(k).unwrap_or_else(|| panic!("{k} missing in {text}"))).collect();
    assert!(at.windows(2).all(|w| w[0] < w[1]), "keys out of master's order: {text}");
    let s = r.update_state();
    assert_eq!((s["from"].as_str(), s["to"].as_str()), (Some(OLD), Some(NEW)));
    assert_eq!((s["parts"].clone(), s["folders"].clone(), s["baseline"].clone()), (json!([]), json!([]), Value::Null));
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("start"), Some("running")));
}

#[tokio::test(start_paused = true)]
async fn update_now_records_the_download_step_and_its_percentage() {
    // Arrange: nothing staged, and the download takes 3 s after its first half
    let r = unstaged_rig(NEW).await;
    *r.http.download_delay.lock().unwrap() = Duration::from_secs(3);
    // Act
    let (result, during) = tokio::join!(land(&r.deps), async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        r.update_state()
    });
    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!((during["step"].as_str(), during["result"].as_str()), (Some("download"), Some("running")));
    assert_eq!(during["downloadPercent"].as_u64(), Some(50));
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
}

#[tokio::test(start_paused = true)]
async fn a_failed_stage_on_update_now_is_recorded_at_the_download_step() {
    // Arrange: the second stage gets a wrong --version too
    let r = unstaged_rig("3.0.9").await;
    // Act
    let reason = land(&r.deps).await.unwrap_err();
    // Assert
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str(), s["reason"].as_str()), (Some("download"), Some("failed"), Some(reason.as_str())));
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 0);
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.deps.landing_in_progress());
}

#[tokio::test(start_paused = true)]
async fn a_landing_after_a_failed_stage_stages_the_exe_first() {
    // Arrange
    let r = unstaged_rig(NEW).await;
    // Act
    let result = land(&r.deps).await;
    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
}

#[tokio::test(start_paused = true)]
async fn a_failed_swap_is_recorded_for_the_dashboard_and_discord() {
    // Arrange
    let r = landing_rig().await;
    r.fail_the_second_rename();
    // Act
    let reason = land(&r.deps).await.unwrap_err();
    // Assert
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str(), s["reason"].as_str()), (Some("swap"), Some("failed"), Some(reason.as_str())));
    assert_eq!(r.deps.updater.status().error.as_deref(), Some(reason.as_str()));
    let failure = format!("The update to 3.1.1 failed at replacing files: {}. Still on 3.1.0.", reason.trim_end_matches('.'));
    assert!(r.timeline().contains(&failure), "{:?}", r.timeline());
    assert!(r.posts.all().contains(&format!("send/warn: {failure}")));
}

#[tokio::test(start_paused = true)]
async fn a_landing_is_in_progress_from_its_first_step_until_it_fails() {
    // Arrange: the supervisor takes its 20 s, and the swap then fails
    let r = landing_rig().await;
    let before = r.deps.landing_in_progress();
    r.sup.ignores_shutdown.store(true, Ordering::SeqCst);
    r.fail_the_second_rename();
    // Act
    let (result, during) = tokio::join!(land(&r.deps), async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        r.deps.landing_in_progress()
    });
    // Assert
    assert!(result.is_err());
    assert_eq!((before, during, r.deps.landing_in_progress()), (false, true, false));
}

#[tokio::test(start_paused = true)]
async fn a_landing_that_went_through_stays_in_progress_until_the_exit() {
    // Arrange
    let r = landing_rig().await;
    // Act
    land(&r.deps).await.unwrap();
    // Assert
    assert!(r.deps.landing_in_progress());
    assert_eq!(r.deps.updater.status().status, UpdateStatus::Ready);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_landing_resumes_the_launcher_and_ends_its_progress() {
    // Arrange: the landing is waiting for a supervisor that ignores /shutdown
    let r = landing_rig().await;
    r.sup.ignores_shutdown.store(true, Ordering::SeqCst);
    // Act
    let cut = tokio::time::timeout(Duration::from_secs(5), land(&r.deps)).await;
    r.sup.answer(None);
    tokio::time::sleep(Duration::from_secs(10)).await;
    // Assert
    assert!(cut.is_err(), "the landing was cut off");
    assert!(!r.deps.landing_in_progress());
    assert_ne!(r.deps.updater.status().status, UpdateStatus::Ready);
    let s = r.update_state();
    assert_eq!((s["result"].as_str(), s["reason"].as_str()), (Some("failed"), Some(RESTARTED)));
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.landed.exists());
    assert_eq!(r.spawns.all().first().map(|s| s.2.clone()), Some(OLD_EXE.to_vec()), "the resumed launcher relaunched the old supervisor");
}

// confirm_or_roll_back

#[tokio::test(start_paused = true)]
async fn confirms_when_the_new_version_streams() {
    // Arrange: the new supervisor comes up on air 30 s into the window
    let r = confirming_rig(record(true, false), false);
    let sup = r.sup.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        sup.answer(Some(status(NEW, true)));
    });
    let started = Instant::now();
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(true, false), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert!(started.elapsed() < Duration::from_secs(180));
    assert!(!r.layout.landed.exists());
    assert!(!r.layout.exe_old.exists());
    assert!(!r.layout.update_dir.exists());
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert!(r.timeline().contains(&UPDATED.to_string()));
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("done"), Some("ok")));
}

#[tokio::test(start_paused = true)]
async fn confirms_an_off_air_landing_without_an_encoder() {
    // Arrange
    let r = confirming_rig(record(false, false), false);
    r.sup.answer(Some(status(NEW, false)));
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(false, false), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert!(!r.layout.landed.exists());
    assert!(!r.layout.exe_old.exists());
    assert!(r.timeline().contains(&UPDATED.to_string()));
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("start"), Some("ok")));
}

/// Holds `path` open without delete sharing, so Windows refuses to remove it, as it refuses while an app runs from it.
#[cfg(windows)]
fn hold(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path).unwrap()
}

/// A warning in the log that names `path`. The log is the whole test process's, and the path is this test's own.
#[cfg(windows)]
fn warned_about(path: &Path) -> bool {
    let name = path.display().to_string();
    captured_logs().text().lines().any(|line| line.contains("WARN") && line.contains(&name))
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn confirm_removes_a_held_old_exe_once_it_is_let_go() {
    // Arrange: the old app runs from streamloop.exe.old for 7 s more, so the first try and the one at 5 s are refused
    captured_logs();
    let r = confirming_rig(record(true, false), false);
    r.sup.answer(Some(status(NEW, true)));
    let held = hold(&r.layout.exe_old);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(7)).await;
        drop(held);
    });
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(true, false), CONFIRM_WITHIN).await;
    tokio::time::sleep(Duration::from_secs(9)).await;
    let at_9_s = r.layout.exe_old.exists();
    tokio::time::sleep(Duration::from_secs(2)).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert!(at_9_s, "refused while the old app held it");
    assert!(!r.layout.exe_old.exists(), "removed by the try at 10 s");
    assert!(!warned_about(&r.layout.exe_old), "no warning");
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn confirm_gives_up_on_old_after_two_minutes_with_a_warning() {
    // Arrange: the old app never lets go
    captured_logs();
    let r = confirming_rig(record(true, false), false);
    r.sup.answer(Some(status(NEW, true)));
    let held = hold(&r.layout.exe_old);
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(true, false), CONFIRM_WITHIN).await;
    tokio::time::sleep(Duration::from_secs(119)).await;
    let warned_before = warned_about(&r.layout.exe_old);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let warned_at_120_s = warned_about(&r.layout.exe_old);
    drop(held);
    tokio::time::sleep(Duration::from_secs(60)).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert!(!warned_before, "still trying before the two minutes are over");
    assert!(warned_at_120_s);
    assert!(r.layout.exe_old.exists(), "no try after the two minutes");
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn confirm_does_not_wait_for_the_old_exe() {
    // Arrange
    let r = confirming_rig(record(true, false), false);
    r.sup.answer(Some(status(NEW, true)));
    let held = hold(&r.layout.exe_old);
    let started = Instant::now();
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(true, false), CONFIRM_WITHIN).await;
    let took = started.elapsed();
    let old_at_confirm = r.layout.exe_old.exists();
    drop(held);
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert!(took < Duration::from_secs(1), "the confirmation waited {took:?}");
    assert!(old_at_confirm, "the old exe was still held");
    assert!(!r.layout.landed.exists());
    assert!(!r.layout.update_dir.exists());
    assert!(r.timeline().contains(&UPDATED.to_string()));
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("done"), Some("ok")));
}

#[tokio::test(start_paused = true)]
async fn the_confirmation_removes_the_old_parts_and_saves_the_manifest() {
    // Arrange
    let r = confirming_parts_rig(part_record(true, false));
    r.sup.answer(Some(status(NEW, true)));
    // Act
    let outcome = confirm_or_roll_back(&r.deps, part_record(true, false), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    for rel in PARTS {
        let live = r.layout.part(rel);
        assert_eq!(r.read(&live), new_part(rel), "{rel}");
        assert!(!Layout::old_of(&live).exists(), "{rel}");
    }
    assert!(!r.layout.exe_old.exists());
    assert_eq!(r.read(&r.layout.saved_manifest), staged_manifest());
    assert!(!r.layout.update_dir.exists());
    assert!(r.timeline().contains(&UPDATED.to_string()));
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn confirm_removes_a_held_old_part_once_it_is_let_go() {
    // Arrange: a read-back's ffmpeg from before the landing runs from ffmpeg.exe.old for 7 s more
    captured_logs();
    let r = confirming_parts_rig(part_record(true, false));
    r.sup.answer(Some(status(NEW, true)));
    let old_ffmpeg = Layout::old_of(&r.layout.part(PARTS[0]));
    let held = hold(&old_ffmpeg);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(7)).await;
        drop(held);
    });
    // Act
    let outcome = confirm_or_roll_back(&r.deps, part_record(true, false), CONFIRM_WITHIN).await;
    let at_confirm = old_ffmpeg.exists();
    tokio::time::sleep(Duration::from_secs(11)).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert!(at_confirm, "refused while held");
    assert!(!old_ffmpeg.exists(), "removed by the try at 10 s");
    assert!(!Layout::old_of(&r.layout.part(PARTS[1])).exists());
    assert!(!warned_about(&old_ffmpeg), "no warning");
}

#[tokio::test(start_paused = true)]
async fn a_rollback_puts_the_old_parts_back() {
    // Arrange: the new supervisor never answers
    let r = confirming_parts_rig(part_record(true, false));
    // Act
    let outcome = confirm_or_roll_back(&r.deps, part_record(true, false), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::RolledBack);
    for rel in PARTS {
        let live = r.layout.part(rel);
        assert_eq!(r.read(&live), old_part(rel), "{rel}");
        assert_eq!(r.read(&Layout::bad_of(&live)), new_part(rel), "{rel}");
        assert!(!Layout::old_of(&live).exists(), "{rel}");
    }
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert_eq!(r.read(&r.layout.exe_bad), NEW_EXE);
    assert_eq!(r.rolled_back(), Some(part_record(true, false)));
    assert!(!r.layout.saved_manifest.exists(), "the old version's manifest stays the saved one");
    assert!(!r.layout.update_dir.exists(), "nothing of the failed version is left staged");
    assert!(r.posts.all().contains(&format!("critical: {WENT_BACK}")));
    let spawns = r.spawns.all();
    assert_eq!((spawns.len(), spawns[0].2.as_slice()), (1, OLD_EXE));
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn a_rollback_stops_the_new_supervisor_before_it_puts_back_a_part_that_supervisor_holds() {
    // Arrange: the new supervisor answers with no encoder and holds the new ffmpeg open until it is shut down, as a
    // feeder airing the slate holds it
    let r = confirming_parts_rig(part_record(true, false));
    r.sup.answer(Some(status(NEW, false)));
    let held = hold(&r.layout.part(PARTS[0]));
    *r.sup.on_shutdown.lock().unwrap() = Some(Box::new(move || drop(held)));
    // Act
    let outcome = confirm_or_roll_back(&r.deps, part_record(true, false), CONFIRM_WITHIN).await;
    // Assert: every file is back
    assert_eq!(outcome, Confirmation::RolledBack);
    for rel in PARTS {
        let live = r.layout.part(rel);
        assert_eq!(r.read(&live), old_part(rel), "{rel}");
        assert_eq!(r.read(&Layout::bad_of(&live)), new_part(rel), "{rel}");
    }
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert_eq!(r.rolled_back(), Some(part_record(true, false)));
    assert!(r.posts.all().contains(&format!("critical: {WENT_BACK}")));
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 1, "stopped once, before the files moved");
    assert_eq!(r.spawns.all().last().map(|s| s.2.clone()), Some(OLD_EXE.to_vec()));
}

#[tokio::test(start_paused = true)]
async fn a_landing_cut_off_mid_swap_gets_its_parts_back_at_the_next_start() {
    // Arrange: the old control process died with ffmpeg swapped and deno between its two renames, before the exe,
    // and was started again
    let r = rig(OLD, OLD_EXE, Arc::new(FakeRunner::new()), false);
    let (ffmpeg, deno) = (r.layout.part(PARTS[0]), r.layout.part(PARTS[1]));
    put(&ffmpeg, &new_part(PARTS[0]));
    put(&Layout::old_of(&ffmpeg), &old_part(PARTS[0]));
    put(&Layout::old_of(&deno), &old_part(PARTS[1]));
    put(&r.layout.staged_part(PARTS[1]), &new_part(PARTS[1]));
    put(&r.layout.staged_exe, NEW_EXE);
    std::fs::write(&r.layout.landed, serde_json::to_string(&part_record(true, false)).unwrap()).unwrap();
    // Act
    let outcome = confirm_or_roll_back(&r.deps, part_record(true, false), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert_eq!(r.read(&ffmpeg), old_part(PARTS[0]));
    assert_eq!(r.read(&Layout::bad_of(&ffmpeg)), new_part(PARTS[0]));
    assert_eq!(r.read(&deno), old_part(PARTS[1]));
    assert!(!Layout::old_of(&ffmpeg).exists() && !Layout::old_of(&deno).exists());
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.landed.exists());
}

#[tokio::test(start_paused = true)]
async fn a_failed_put_back_keeps_the_record_and_a_later_start_finishes_it() {
    // Arrange: cut off as above, and the put-back's second rename, the new ffmpeg to `.bad`, is refused
    let mut r = rig(OLD, OLD_EXE, Arc::new(FakeRunner::new()), false);
    let (ffmpeg, deno) = (r.layout.part(PARTS[0]), r.layout.part(PARTS[1]));
    put(&ffmpeg, &new_part(PARTS[0]));
    put(&Layout::old_of(&ffmpeg), &old_part(PARTS[0]));
    put(&Layout::old_of(&deno), &old_part(PARTS[1]));
    put(&r.layout.staged_part(PARTS[1]), &new_part(PARTS[1]));
    put(&r.layout.staged_exe, NEW_EXE);
    part_record(true, false).write(&r.layout.landed).unwrap();
    std::fs::create_dir_all(&r.layout.data).unwrap();
    std::fs::write(&r.layout.update_state, STATE_AT_START).unwrap();
    r.deps.fs = FailingFs::at(&[2]);
    // Act
    let first = confirm_or_roll_back(&r.deps, part_record(true, false), CONFIRM_WITHIN).await;
    let kept = LandedRecord::read(&r.layout.landed);
    let (ffmpeg_live, ffmpeg_old) = (r.read(&ffmpeg), r.read(&Layout::old_of(&ffmpeg)));
    let landed_meanwhile = land(&r.deps).await;
    r.deps.fs = FailingFs::at(&[1]);
    let again = confirm_or_roll_back(&r.deps, kept.clone().unwrap(), CONFIRM_WITHIN).await;
    let (sent_by_two_starts, lines_after_two_starts) = (criticals(&r), r.timeline());
    r.deps.fs = Arc::new(RealFs);
    let later = confirm_or_roll_back(&r.deps, LandedRecord::read(&r.layout.landed).unwrap(), CONFIRM_WITHIN).await;
    // Assert: the first start kept the record, marked, and left ffmpeg's old copy where it was
    assert_eq!(first, Confirmation::Confirmed);
    assert_eq!(kept, Some(LandedRecord { undo_failed: true, ..part_record(true, false) }));
    assert_eq!((ffmpeg_live, ffmpeg_old), (new_part(PARTS[0]), old_part(PARTS[0])));
    assert_eq!(landed_meanwhile, Err(OUT_OF_PLACE.to_string()));
    assert_eq!(r.update_state()["result"].as_str(), Some("failed"), "the cut-off landing's progress ended");
    // Assert: each failing start put its line on the timeline, and only the first sent the critical
    assert_eq!(again, Confirmation::Confirmed);
    let shown = Path::new("ffmpeg").join("ffmpeg.exe").display().to_string();
    let said = format!("StreamLoop could not undo the update to 3.1.1: {shown} could not be renamed to {shown}.bad (");
    let is_said = |t: &String| t.starts_with(&said) && t.ends_with(" Restart StreamLoop to try again.");
    assert_eq!(lines_after_two_starts.iter().filter(|t| is_said(t)).count(), 2, "{lines_after_two_starts:?}");
    assert_eq!(sent_by_two_starts.len(), 1, "{sent_by_two_starts:?}");
    assert!(is_said(&sent_by_two_starts[0]), "{sent_by_two_starts:?}");
    // Assert: the later start finished the put-back
    assert_eq!(later, Confirmation::Confirmed);
    assert_eq!(r.read(&ffmpeg), old_part(PARTS[0]));
    assert_eq!(r.read(&Layout::bad_of(&ffmpeg)), new_part(PARTS[0]));
    assert_eq!(r.read(&deno), old_part(PARTS[1]));
    assert!(!Layout::old_of(&ffmpeg).exists() && !Layout::old_of(&deno).exists());
    assert!(!r.layout.landed.exists());
}

/// The real disk, and whether `data\manifest.json` was there when `_update\landed` was removed.
struct WatchingFs {
    landed: PathBuf,
    manifest: PathBuf,
    manifest_at_removal: Mutex<Option<bool>>,
}

impl Fs for WatchingFs {
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        RealFs.rename(from, to)
    }

    fn exists(&self, p: &Path) -> bool {
        RealFs.exists(p)
    }

    fn remove(&self, p: &Path) -> std::io::Result<()> {
        if p == self.landed {
            *self.manifest_at_removal.lock().unwrap() = Some(self.manifest.exists());
        }
        RealFs.remove(p)
    }
}

#[tokio::test(start_paused = true)]
async fn the_confirmation_saves_the_manifest_before_it_removes_the_record() {
    // Arrange
    let mut r = confirming_parts_rig(part_record(true, false));
    r.sup.answer(Some(status(NEW, true)));
    let watching = Arc::new(WatchingFs { landed: r.layout.landed.clone(), manifest: r.layout.saved_manifest.clone(), manifest_at_removal: Mutex::new(None) });
    r.deps.fs = watching.clone();
    // Act
    let outcome = confirm_or_roll_back(&r.deps, part_record(true, false), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert_eq!(*watching.manifest_at_removal.lock().unwrap(), Some(true));
}

/// The real disk, except that removing `held` is refused while `holding` is set.
struct HoldingFs {
    held: PathBuf,
    holding: AtomicBool,
}

impl Fs for HoldingFs {
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        RealFs.rename(from, to)
    }

    fn exists(&self, p: &Path) -> bool {
        RealFs.exists(p)
    }

    fn remove(&self, p: &Path) -> std::io::Result<()> {
        if p == self.held && self.holding.load(Ordering::SeqCst) {
            return Err(std::io::Error::from_raw_os_error(32));
        }
        RealFs.remove(p)
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_landing_stops_the_tries_at_the_last_updates_old_files() {
    // Arrange: ffmpeg.exe.old is held at the confirmation
    let mut r = confirming_parts_rig(part_record(true, false));
    r.sup.answer(Some(status(NEW, true)));
    let old_ffmpeg = Layout::old_of(&r.layout.part(PARTS[0]));
    let fs = Arc::new(HoldingFs { held: old_ffmpeg.clone(), holding: AtomicBool::new(true) });
    r.deps.fs = fs.clone();
    let outcome = confirm_or_roll_back(&r.deps, part_record(true, false), CONFIRM_WITHIN).await;
    // Act: a landing begins, then the file is let go
    assert!(r.deps.gate.begin_landing());
    fs.holding.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(11)).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert!(old_ffmpeg.exists(), "no try after the landing began");
}

#[tokio::test(start_paused = true)]
async fn the_tries_at_the_old_files_stop_once_a_landing_record_is_written() {
    // Arrange: ffmpeg.exe.old is held at the confirmation
    let mut r = confirming_parts_rig(part_record(true, false));
    r.sup.answer(Some(status(NEW, true)));
    let old_ffmpeg = Layout::old_of(&r.layout.part(PARTS[0]));
    let fs = Arc::new(HoldingFs { held: old_ffmpeg.clone(), holding: AtomicBool::new(true) });
    r.deps.fs = fs.clone();
    let outcome = confirm_or_roll_back(&r.deps, part_record(true, false), CONFIRM_WITHIN).await;
    // Act: `_update\landed` is written again, by a landing this gate does not see, then the file is let go
    put(&r.layout.landed, b"{}");
    fs.holding.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(11)).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert!(old_ffmpeg.exists(), "no try while a landing record is there");
}

#[tokio::test(start_paused = true)]
async fn confirms_a_held_landing_when_the_new_exe_passes_its_check() {
    // Arrange: stopped from the dashboard, so nothing was launched and nothing answers
    let r = confirming_rig(record(false, true), false);
    r.deps.launcher.mark_stopped_by_user();
    r.runner.push(Ok(RunOutput::ok("ok\r\n")));
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(false, true), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    let calls = r.runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].program, r.layout.exe.to_string_lossy());
    assert_eq!(calls[0].args, ["check".to_string(), "--root".to_string(), r.layout.root.to_string_lossy().into_owned()]);
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert!(!r.layout.exe_old.exists());
    assert!(r.spawns.all().is_empty());
    assert!(r.layout.stopped_marker.exists());
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("start"), Some("ok")));
}

#[tokio::test(start_paused = true)]
async fn confirms_a_held_landing_whose_check_passes_on_a_later_try() {
    // Arrange: a fresh install that never streamed, whose token server starts too slowly for the first checks
    let r = confirming_rig(record(false, true), true);
    r.runner.push(Ok(check_failing("the token server did not answer")));
    r.runner.push(Ok(check_failing("the token server did not answer")));
    r.runner.push(Ok(RunOutput::ok("ok\r\n")));
    let started = Instant::now();
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(false, true), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert_eq!(r.runner.calls().len(), 3);
    assert!(started.elapsed() < CONFIRM_WITHIN, "confirmed only at the window's end");
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert!(!r.layout.exe_old.exists());
    assert!(r.rolled_back().is_none());
    assert!(r.spawns.all().is_empty(), "a held stream stays held");
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("start"), Some("ok")));
}

#[tokio::test(start_paused = true)]
async fn rolls_back_a_held_landing_whose_new_exe_fails_its_check() {
    // Arrange: waiting for Start, so nothing was launched and nothing answers; every try fails, the last one differently
    let r = confirming_rig(record(false, true), true);
    for _ in 0..60 {
        r.runner.push(Ok(check_failing("the token server did not answer")));
    }
    let started = Instant::now();
    // Act: the failures before the window's end are retried; the one at its end rolls back
    let pushed_last = tokio::spawn({
        let runner = r.runner.clone();
        async move {
            tokio::time::sleep(CONFIRM_WITHIN - Duration::from_secs(1)).await;
            runner.clear();
            runner.push(Ok(check_failing("ffmpeg\\ffmpeg.exe is missing")));
        }
    });
    let outcome = confirm_or_roll_back(&r.deps, record(false, true), CONFIRM_WITHIN).await;
    pushed_last.await.unwrap();
    // Assert
    assert_eq!(outcome, Confirmation::RolledBack);
    assert!(started.elapsed() >= CONFIRM_WITHIN, "rolled back before the window ended");
    assert!(r.runner.calls().len() > 2, "the check was not tried again");
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert_eq!(r.read(&r.layout.exe_bad), NEW_EXE);
    assert_eq!(r.rolled_back(), Some(record(false, true)));
    assert!(r.posts.all().contains(&format!("critical: {WENT_BACK}")));
    assert!(r.spawns.all().is_empty(), "a held stream stays held");
    assert!(r.layout.waiting_for_start.exists());
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("check"), Some("rolled-back")));
    assert_eq!(s["reason"].as_str(), Some("The new supervisor failed its check: ffmpeg\\ffmpeg.exe is missing"));
}

#[tokio::test(start_paused = true)]
async fn rolls_back_when_the_new_supervisor_never_answers() {
    // Arrange
    let r = confirming_rig(record(true, false), false);
    let started = Instant::now();
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(true, false), CONFIRM_WITHIN).await;
    // Assert: the old supervisor's launch has ended before the caller exits 75
    assert_eq!(outcome, Confirmation::RolledBack);
    assert!(started.elapsed() >= Duration::from_secs(180) + HAND_OFF, "returned before the launch ended");
    assert_eq!(r.read(&r.layout.exe_bad), NEW_EXE);
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.exe_old.exists());
    assert!(!r.layout.landed.exists());
    assert_eq!(r.rolled_back(), Some(record(true, false)));
    assert_eq!(r.rolled_back().map(|l| l.to), Some(NEW.to_string()));
    assert!(r.posts.all().contains(&format!("critical: {WENT_BACK}")));
    assert!(r.timeline().contains(&WENT_BACK.to_string()));
    let spawns = r.spawns.all();
    assert_eq!(spawns.len(), 1);
    assert_eq!(spawns[0].2.as_slice(), OLD_EXE);
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("check"), Some("rolled-back")));
}

#[tokio::test(start_paused = true)]
async fn a_rollback_stops_the_supervisor_only_once_a_launch_under_way_has_handed_off() {
    // Arrange: a launch of the new exe whose supervisor answers 3 s after the spawn, after the 1 s window
    let r = confirming_rig(record(true, false), false);
    r.deps.launcher.start();
    *r.spawns.late.lock().unwrap() = Some(Duration::from_secs(3));
    r.deps.launcher.launch_now();
    r.spawns.wait_for(1).await;
    let shutdown = r.watch_shutdown();
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(true, false), Duration::from_secs(1)).await;
    // Assert
    assert_eq!(outcome, Confirmation::RolledBack);
    let (asked_at, answering) = shutdown_seen(&shutdown);
    let handed_off = r.spawns.late_handed_off();
    assert!(asked_at >= handed_off, "asked {:?} before the helper exited", handed_off.duration_since(asked_at));
    assert!(answering, "the shutdown reached the supervisor that launch brought up");
    assert_eq!(r.spawns.all().last().map(|s| s.2.clone()), Some(OLD_EXE.to_vec()));
}

#[tokio::test(start_paused = true)]
async fn rolls_back_when_the_encoder_never_comes_up_after_an_on_air_landing() {
    // Arrange: the new supervisor answers, but its encoder never runs
    let r = confirming_rig(record(true, false), false);
    r.sup.answer(Some(status(NEW, false)));
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(true, false), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::RolledBack);
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert_eq!(r.read(&r.layout.exe_bad), NEW_EXE);
    assert_eq!(r.rolled_back(), Some(record(true, false)));
    assert!(r.posts.all().contains(&format!("critical: {WENT_BACK}")));
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(r.spawns.all().last().map(|s| s.2.clone()), Some(OLD_EXE.to_vec()));
}

#[tokio::test(start_paused = true)]
async fn a_failed_swap_back_is_reported_once_and_keeps_the_new_exe() {
    // Arrange: streamloop.exe.old is gone, so the old exe cannot be put back
    let r = confirming_rig(record(true, false), false);
    std::fs::remove_file(&r.layout.exe_old).unwrap();
    // Act: the first start tries to roll back, a later start finds the same record
    let first = confirm_or_roll_back(&r.deps, record(true, false), CONFIRM_WITHIN).await;
    let again = LandedRecord::read(&r.layout.landed).expect("the record stays");
    let started = Instant::now();
    let second = confirm_or_roll_back(&r.deps, again.clone(), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!((first, second), (Confirmation::Confirmed, Confirmation::Confirmed));
    assert!(again.rollback_failed);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert!(!r.layout.exe_bad.exists());
    let criticals = r.posts.criticals();
    assert_eq!(criticals.len(), 1, "{criticals:?}");
    assert!(criticals[0].starts_with("critical: The update to 3.1.1 did not come up, and the previous version could not be put back"), "{criticals:?}");
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 1, "the first start stopped the new supervisor before it tried the files");
    assert_eq!(r.update_state()["result"].as_str(), Some("failed"));
}

#[tokio::test(start_paused = true)]
async fn drops_a_record_this_exe_did_not_land() {
    // Arrange: the old control process died between writing the record and the swap, so OLD runs again
    let r = rig(OLD, OLD_EXE, Arc::new(FakeRunner::new()), false);
    std::fs::create_dir_all(&r.layout.update_dir).unwrap();
    std::fs::write(&r.layout.staged_exe, NEW_EXE).unwrap();
    std::fs::write(&r.layout.landed, serde_json::to_string(&record(true, false)).unwrap()).unwrap();
    std::fs::create_dir_all(&r.layout.data).unwrap();
    std::fs::write(&r.layout.update_state, STATE_AT_START.replace("\"start\"", "\"swap\"")).unwrap();
    let started = Instant::now();
    // Act
    let outcome = confirm_or_roll_back(&r.deps, record(true, false), CONFIRM_WITHIN).await;
    // Assert
    assert_eq!(outcome, Confirmation::Confirmed);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(!r.layout.landed.exists());
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.exe_bad.exists());
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 0);
    assert!(!r.timeline().contains(&UPDATED.to_string()));
    let s = r.update_state();
    assert_eq!((s["result"].as_str(), s["reason"].as_str()), (Some("failed"), Some(RESTARTED)));
    let failure = format!("The update to 3.1.1 failed at replacing files: {}. Still on 3.1.0.", RESTARTED.trim_end_matches('.'));
    assert!(r.timeline().contains(&failure), "{:?}", r.timeline());
    assert_eq!(r.posts.criticals(), [format!("critical: {failure}")]);
}

// settle_unfinished_update

#[tokio::test(start_paused = true)]
async fn settle_marks_a_check_that_start_bat_cut_off_as_rolled_back() {
    // Arrange: START.bat put OLD back and moved the record, leaving the progress at the check
    let r = confirming_rig(record(true, false), false);
    std::fs::remove_file(&r.layout.landed).unwrap();
    std::fs::write(&r.layout.update_state, STATE_AT_START.replace("\"start\"", "\"check\"")).unwrap();
    // Act
    let text = settle_unfinished_update(&r.layout, r.deps.clock.as_ref(), OLD);
    // Assert
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("check"), Some("rolled-back")));
    assert_eq!(s["reason"].as_str(), Some("The updated StreamLoop stopped before it was confirmed."));
    assert_eq!(
        text.as_deref(),
        Some("The update to 3.1.1 failed at checking the new version: The updated StreamLoop stopped before it was confirmed. Still on 3.1.0.")
    );
}

#[tokio::test(start_paused = true)]
async fn settle_reads_a_new_version_that_stopped_after_its_stream_started_as_failing_its_check() {
    // Arrange: the keeper put OLD back after the new control process crashed; the landing had left the progress at
    // the start of the stream, which did start
    let r = confirming_rig(record(true, false), false);
    std::fs::remove_file(&r.layout.landed).unwrap();
    std::fs::write(&r.layout.update_state, STATE_AT_START).unwrap();
    // Act
    let text = settle_unfinished_update(&r.layout, r.deps.clock.as_ref(), OLD);
    // Assert
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("check"), Some("rolled-back")));
    assert_eq!(
        text.as_deref(),
        Some("The update to 3.1.1 failed at checking the new version: The updated StreamLoop stopped before it was confirmed. Still on 3.1.0.")
    );
}

#[tokio::test(start_paused = true)]
async fn settle_marks_a_landing_cut_off_before_the_swap_as_failed() {
    // Arrange
    let r = confirming_rig(record(true, false), false);
    std::fs::remove_file(&r.layout.landed).unwrap();
    std::fs::write(&r.layout.update_state, STATE_AT_START.replace("\"start\"", "\"stop\"")).unwrap();
    // Act
    let text = settle_unfinished_update(&r.layout, r.deps.clock.as_ref(), OLD);
    // Assert
    let s = r.update_state();
    assert_eq!((s["step"].as_str(), s["result"].as_str()), (Some("stop"), Some("failed")));
    assert_eq!(s["reason"].as_str(), Some(RESTARTED));
    assert_eq!(text.as_deref(), Some("The update to 3.1.1 failed at stopping the stream: StreamLoop was restarted during the update. Still on 3.1.0."));
}

#[tokio::test(start_paused = true)]
async fn settle_leaves_an_update_that_has_its_record_or_has_ended_alone() {
    // Arrange: one still has its record to confirm; the other ended long ago
    let with_record = confirming_rig(record(true, false), false);
    let ended = confirming_rig(record(true, false), false);
    std::fs::remove_file(&ended.layout.landed).unwrap();
    let done = STATE_AT_START.replace("\"running\"", "\"ok\"");
    std::fs::write(&ended.layout.update_state, &done).unwrap();
    // Act
    let texts = (
        settle_unfinished_update(&with_record.layout, with_record.deps.clock.as_ref(), OLD),
        settle_unfinished_update(&ended.layout, ended.deps.clock.as_ref(), OLD),
    );
    // Assert
    assert_eq!(std::fs::read_to_string(&with_record.layout.update_state).unwrap(), STATE_AT_START);
    assert_eq!(std::fs::read_to_string(&ended.layout.update_state).unwrap(), done);
    assert_eq!(texts, (None, None));
}

#[tokio::test(start_paused = true)]
async fn settle_reports_nothing_for_an_update_whose_version_runs() {
    // Arrange: the record went, but the new version is what runs
    let r = confirming_rig(record(true, false), false);
    std::fs::remove_file(&r.layout.landed).unwrap();
    // Act
    let text = settle_unfinished_update(&r.layout, r.deps.clock.as_ref(), NEW);
    // Assert
    assert_eq!(text, None);
    assert_eq!(r.update_state()["result"].as_str(), Some("ok"));
}

// finish_before_exit

#[tokio::test(start_paused = true)]
async fn an_exit_during_a_landing_waits_until_the_new_supervisor_is_launched() {
    // Arrange: the supervisor takes its 20 s to stop, and the exit comes 5 s into them
    let r = landing_rig().await;
    r.sup.ignores_shutdown.store(true, Ordering::SeqCst);
    // Act
    let (result, at_exit) = tokio::join!(land(&r.deps), async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        r.deps.finish_before_exit(FINISH_BEFORE_EXIT).await;
        (r.spawns.all(), r.read(&r.layout.exe))
    });
    // Assert
    assert_eq!(result, Ok(()));
    assert_eq!(at_exit.0.len(), 1, "the exit came before the launch");
    assert_eq!(at_exit.0[0].2.as_slice(), NEW_EXE);
    assert_eq!(at_exit.1, NEW_EXE);
}

#[tokio::test(start_paused = true)]
async fn an_exit_before_the_landing_stops_the_supervisor_makes_it_give_up() {
    // Arrange: Update Now downloads for 3 s, and the exit comes 1 s in
    let r = unstaged_rig(NEW).await;
    *r.http.download_delay.lock().unwrap() = Duration::from_secs(3);
    let started = Instant::now();
    // Act
    let (result, exit_took) = tokio::join!(land(&r.deps), async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        r.deps.finish_before_exit(FINISH_BEFORE_EXIT).await;
        started.elapsed()
    });
    // Assert
    assert_eq!(result, Err("StreamLoop was closed before the update could start.".to_string()));
    assert!(exit_took < Duration::from_secs(2), "the exit waited for a landing that had not begun: {exit_took:?}");
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 0);
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.landed.exists());
    assert!(!r.deps.landing_in_progress());
}

// The app's Quit

#[tokio::test(start_paused = true)]
async fn a_landing_gives_up_once_a_quit_has_begun() {
    // Arrange
    let r = landing_rig().await;
    let quit = r.deps.begin_quit();
    // Act
    let result = land(&r.deps).await;
    // Assert
    assert!(quit);
    assert_eq!(result, Err("StreamLoop was closed before the update could start.".to_string()));
    assert_eq!(r.sup.shutdowns.load(Ordering::SeqCst), 0);
    assert_eq!(r.read(&r.layout.exe), OLD_EXE);
    assert!(!r.layout.landed.exists());
    assert!(r.spawns.all().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_quit_does_not_begin_once_a_landing_has_begun() {
    // Arrange: the supervisor takes its 20 s to stop, and the quit is asked during them
    let r = landing_rig().await;
    r.sup.ignores_shutdown.store(true, Ordering::SeqCst);
    // Act
    let (result, quit) = tokio::join!(land(&r.deps), async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        r.deps.begin_quit()
    });
    // Assert
    assert!(!quit, "the landing marked first");
    assert_eq!(result, Ok(()));
    assert_eq!(r.read(&r.layout.exe), NEW_EXE);
    assert_eq!(r.spawns.all().len(), 1, "the landing launched the new supervisor");
}

#[tokio::test(start_paused = true)]
async fn an_exit_after_a_landing_went_through_does_not_wait() {
    // Arrange
    let r = landing_rig().await;
    land(&r.deps).await.unwrap();
    let started = Instant::now();
    // Act
    r.deps.finish_before_exit(FINISH_BEFORE_EXIT).await;
    // Assert
    assert_eq!(started.elapsed(), Duration::ZERO);
}
