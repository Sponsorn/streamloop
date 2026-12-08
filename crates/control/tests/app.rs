//! The control process as `streamloop.exe control [--root DIR]` wires it: start order, a config save,
//! the busy port and the exit codes, on a real socket with fakes behind it.

mod support;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use serde_json::{json, Value};
use streamloop_common::api::{ControlCmd, EncoderStatus, SupervisorStatus};
use streamloop_common::paths::{Layout, Root};
use streamloop_common::time::local_date;
use streamloop_common::version::VERSION;
use streamloop_control::app::{self, App, EnvVars, ExitSwitch, Wiring, QUIT_LINE};
use streamloop_control::clock::SystemClock;
use streamloop_control::http::{FakeHttp, HttpError};
use streamloop_control::landing::{LandedRecord, CONFIRM_WITHIN};
use streamloop_control::launcher::{SpawnHandle, Spawner};
use streamloop_install::autostart::AutostartStore;
use streamloop_install::registration;
use streamloop_install::testing::TestTargets;
use streamloop_control::runner::{FakeRunner, RunError, RunOutput, RunSpec, Runner};
use streamloop_control::supervisor_client::fake::{Call, FakeSupervisor};
use streamloop_control::supervisor_client::{ReloadResult, SupervisorApi};
use streamloop_control::twitch_auth_store::{self as store, AuthFile, StoredSignIn};
use support::captured_logs;
use support::release::PartSpec;
use tempfile::TempDir;
use tokio::sync::{mpsc, Semaphore};

const OLD_HOOK: &str = "https://discord.example/old";
const NEW_HOOK: &str = "https://discord.example/new";
/// A release newer than this build, with the running major version.
const NEW_VERSION: &str = "3.9.9";
const NEW_EXE: &str = "new exe";

/// Records each spawn and never starts a process. With a gate, each `launch` helper hands off only once the
/// gate gets a permit.
#[derive(Default)]
struct NoSpawner(Mutex<Vec<Vec<String>>>, Mutex<Option<Arc<Semaphore>>>);

struct Exited(Option<Arc<Semaphore>>);

#[async_trait]
impl SpawnHandle for Exited {
    async fn exit_code(self: Box<Self>) -> Option<i32> {
        if let Some(gate) = &self.0 {
            gate.acquire().await.expect("the gate stays open").forget();
        }
        Some(0)
    }
}

impl Spawner for NoSpawner {
    fn spawn(&self, _exe: &Path, args: &[String]) -> std::io::Result<Box<dyn SpawnHandle>> {
        self.0.lock().unwrap().push(args.to_vec());
        Ok(Box::new(Exited(self.1.lock().unwrap().clone())))
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A supervisor of this exe's version, so the launcher attaches and never replaces it.
fn playing() -> SupervisorStatus {
    SupervisorStatus { state: Some("playing".into()), version: Some(VERSION.into()), ..SupervisorStatus::default() }
}

fn config(port: u16, playlist: &str) -> Value {
    json!({
        "port": port,
        "playlists": [{ "id": playlist }],
        "discord": { "webhookUrl": OLD_HOOK },
        "autoUpdateCheck": false,
        "autoUpdateYtdlp": false,
        "twitchLivenessEnabled": false
    })
}

struct Rig {
    _dir: TempDir,
    root: PathBuf,
    port: u16,
    sup: Arc<FakeSupervisor>,
    http: Arc<FakeHttp>,
    /// GitHub and the downloads.
    updater_http: Arc<FakeHttp>,
    /// The encoder probes, `streamloop.exe check` and a staged exe's `--version`; `node --version` and yt-dlp
    /// never run, since neither is installed.
    runner: Arc<FakeRunner>,
    spawner: Arc<NoSpawner>,
    vars: EnvVars,
    /// Whether a cmd runs this install's START.bat, as the process list would say.
    start_bat_runs: Arc<AtomicBool>,
    /// How long a landed update gets to come up before it is rolled back.
    confirm_within: Duration,
    autostart: Arc<streamloop_install::autostart::FakeAutostart>,
    /// Where the start registers the install: a test key and a folder, removed when the rig drops.
    registration: TestTargets,
    /// Replaces the registration the start runs, to hold it.
    registrar: Option<streamloop_control::app::Registrar>,
    /// The root is the exe's own folder: the updater stages, as in an install.
    from_exe: bool,
    /// Ctrl+C or the console closing.
    stop: mpsc::UnboundedSender<()>,
    stop_rx: Mutex<Option<mpsc::UnboundedReceiver<()>>>,
}

impl Rig {
    fn new(playlist: &str) -> Rig {
        captured_logs();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("app")).unwrap();
        let port = free_port();
        std::fs::write(root.join("app").join("config.json"), config(port, playlist).to_string()).unwrap();
        let sup = Arc::new(FakeSupervisor::new());
        sup.set_status(Some(playing()));
        let http = Arc::new(FakeHttp::new());
        http.respond("https://discord.example/", 204, "");
        let runner = Arc::new(FakeRunner::new());
        let (stop, stop_rx) = mpsc::unbounded_channel();
        Rig {
            _dir: dir,
            root,
            port,
            sup,
            http,
            updater_http: Arc::new(FakeHttp::new()),
            runner,
            spawner: Arc::new(NoSpawner::default()),
            vars: EnvVars::default(),
            start_bat_runs: Arc::new(AtomicBool::new(false)),
            confirm_within: CONFIRM_WITHIN,
            autostart: Arc::new(streamloop_install::autostart::FakeAutostart::new()),
            registration: TestTargets::new(),
            registrar: None,
            from_exe: false,
            stop,
            stop_rx: Mutex::new(Some(stop_rx)),
        }
    }

    fn layout(&self) -> Layout {
        Layout::new(&self.root)
    }

    fn wiring(&self) -> Wiring {
        let runner = self.runner.clone();
        Wiring {
            root: Root { dir: self.root.clone(), from_exe: self.from_exe },
            vars: self.vars.clone(),
            client: self.sup.clone(),
            http: self.http.clone(),
            updater_http: self.updater_http.clone(),
            runner: runner.clone(),
            spawner: self.spawner.clone(),
            clock: Arc::new(SystemClock),
            autostart: self.autostart.clone(),
            registration: self.registrar.clone().unwrap_or_else(|| {
                let targets = self.registration.targets.clone();
                Arc::new(move |root: &Path| registration::refresh(&targets, root, VERSION, registration::install_size_kb(root)))
            }),
            obs_running: Arc::new(|| false),
            kill_tree: Arc::new(|_| {}),
            pid_on_port: Arc::new(|_| None),
            protect: Arc::new(|_| Ok("blob".to_string())),
            setup_check: streamloop_control::api::setup_check_with(runner),
            start_bat_running: {
                let runs = self.start_bat_runs.clone();
                Arc::new(move |_: &Path| runs.load(Ordering::SeqCst))
            },
            confirm_within: self.confirm_within,
            stop_signal: self.stop_rx.lock().unwrap().take().expect("one wiring per rig"),
        }
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let path = rel.split('/').fold(self.root.clone(), |p, part| p.join(part));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// `_update\landed` as a landing writes it.
    fn landed(&self, to: &str, on_air: bool, held: bool) {
        let record = json!({ "from": "3.0.9", "to": to, "onAir": on_air, "held": held });
        self.write("_update/landed", record.to_string().as_bytes());
    }

    /// `data\update-rolled-back` as a rollback by START.bat leaves it.
    fn rolled_back(&self, held: bool) {
        let record = json!({ "from": VERSION, "to": NEW_VERSION, "onAir": !held, "held": held });
        self.write("data/update-rolled-back", record.to_string().as_bytes());
    }

    /// Merges `patch` into the config before the start.
    fn patch_config(&self, patch: Value) {
        let path = self.layout().config;
        let mut c: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for (k, v) in patch.as_object().unwrap() {
            c[k] = v.clone();
        }
        std::fs::write(path, c.to_string()).unwrap();
    }

    /// From now on each `launch` helper hands off only when the returned gate gets a permit.
    fn hold_launches(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.spawner.1.lock().unwrap() = Some(gate.clone());
        gate
    }

    fn spawns(&self) -> usize {
        self.spawner.0.lock().unwrap().len()
    }

    async fn timeline(&self) -> Vec<String> {
        self.get("/api/events").await.as_array().unwrap().iter().map(|e| e["message"].as_str().unwrap().to_string()).collect()
    }

    /// The bodies of the Discord posts to the configured webhook.
    fn discord_posts(&self) -> Vec<String> {
        self.http.requests().iter().filter(|r| r.url == OLD_HOOK).map(|r| String::from_utf8_lossy(r.body.as_deref().unwrap_or_default()).into_owned()).collect()
    }

    /// An exe and an ffmpeg, and a test encode that works: a launch would spawn.
    fn launchable(&self) {
        self.write("streamloop.exe", b"old exe");
        self.write("ffmpeg/ffmpeg.exe", b"");
        self.runner.push(Ok(RunOutput::ok("")));
    }

    /// A local release list offering `NEW_VERSION`, its exe served from 127.0.0.1 through the updater's fake.
    fn offer_new_version(&mut self) {
        self.offer_new_version_with(&[]);
    }

    /// `offer_new_version` with `parts` in the manifest, each served at its URL.
    fn offer_new_version_with(&mut self, parts: &[PartSpec]) {
        let base = "http://127.0.0.1:9/";
        let assets: Vec<Value> = [format!("streamloop-v{NEW_VERSION}.exe"), format!("streamloop-v{NEW_VERSION}.json"), format!("streamloop-v{NEW_VERSION}.json.sig")]
            .into_iter()
            .map(|name| json!({ "name": name, "browser_download_url": format!("{base}{name}") }))
            .collect();
        let list = json!([{ "tag_name": format!("v{NEW_VERSION}"), "draft": false, "prerelease": true, "html_url": "", "assets": assets }]);
        let file = self.root.parent().unwrap().join("releases.json");
        std::fs::write(&file, list.to_string()).unwrap();
        self.vars.test_releases = Some(file);
        self.updater_http.respond(&format!("{base}streamloop-v{NEW_VERSION}.exe"), 200, NEW_EXE);
        let manifest = support::release::manifest_bytes(NEW_VERSION, NEW_EXE.as_bytes(), base.trim_end_matches('/'), parts);
        for part in parts {
            self.updater_http.respond(&part.url(base.trim_end_matches('/'), NEW_VERSION), 200, std::str::from_utf8(&part.bytes).unwrap());
        }
        self.updater_http.respond(&format!("{base}streamloop-v{NEW_VERSION}.json"), 200, std::str::from_utf8(&manifest).unwrap());
        self.updater_http.respond(&format!("{base}streamloop-v{NEW_VERSION}.json.sig"), 200, &support::release::sign(&manifest));
        self.vars.test_release_key = Some(support::release::public_key_b64());
        self.from_exe = true;
        // An install holds its parts; with one missing, repair would hold the launcher.
        for rel in streamloop_common::paths::PART_PATHS {
            self.write(rel, b"part");
        }
    }

    async fn get(&self, path: &str) -> Value {
        json_of(reqwest::get(self.url(path)).await.unwrap()).await
    }

    async fn start(&self) -> App {
        match App::start(self.wiring()).await {
            Ok(app) => app,
            Err(code) => panic!("the control process did not start: exit {code}"),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        let http = reqwest::Client::new();
        let token = json_of(http.get(self.url("/api/token")).send().await.unwrap()).await;
        let token = token["token"].as_str().unwrap().to_string();
        http.post(self.url(path)).header("x-api-token", token).header("content-type", "application/json").body(body.to_string()).send().await.unwrap()
    }

    fn status_polls(&self) -> usize {
        self.sup.calls().iter().filter(|c| **c == Call::Status).count()
    }

    fn supervisor_shutdowns(&self) -> usize {
        self.sup.calls().iter().filter(|c| **c == Call::Shutdown).count()
    }

    /// Starts with a supervisor that stops answering at `/shutdown` and a port 4417 that the returned hold keeps
    /// taken, so that a quit's stop lasts as long as the hold.
    async fn start_with_port_hold(&self) -> (App, PortHold) {
        self.sup.stop_answering_on_shutdown();
        let hold = PortHold::default();
        let mut wiring = self.wiring();
        let until = hold.0.clone();
        wiring.pid_on_port = Arc::new(move |_| until.lock().unwrap().filter(|t| Instant::now() < *t).map(|_| 4242));
        let app = App::start(wiring).await.unwrap_or_else(|code| panic!("the control process did not start: exit {code}"));
        self.wait_until("the launcher attaches", || self.status_polls() > 0).await;
        (app, hold)
    }

    /// Whether an update landed: `_update\landed` written, or the exe `launchable` wrote replaced.
    fn landed_anything(&self) -> bool {
        self.layout().landed.exists() || std::fs::read(self.layout().exe).unwrap() != b"old exe"
    }

    /// The day's timeline as the exit leaves it on disk, for after the API has gone.
    fn timeline_on_disk(&self) -> Vec<String> {
        let file = self.layout().app_logs.join(format!("events-{}.jsonl", local_date(SystemTime::now())));
        let text = std::fs::read_to_string(file).unwrap_or_default();
        text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["message"].as_str().unwrap().to_string()).collect()
    }

    /// The runs of `streamloop.exe detach`, the hand-over to the keeper.
    fn detach_calls(&self) -> Vec<RunSpec> {
        self.runner.calls().into_iter().filter(|c| c.args.first().is_some_and(|a| a == "detach")).collect()
    }

    fn restart_encoder_calls(&self) -> usize {
        self.sup.calls().iter().filter(|c| matches!(c, Call::Control { cmd: ControlCmd::RestartEncoder, .. })).count()
    }

    async fn wait_for_server(&self) {
        for _ in 0..100 {
            if reqwest::get(self.url("/api/token")).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the control process never answered");
    }

    async fn wait_until(&self, what: &str, done: impl Fn() -> bool) {
        self.wait_for(Duration::from_secs(3), what, done).await;
    }

    async fn wait_for(&self, limit: Duration, what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting until {what}");
    }
}

/// Long enough for the launcher's three missed polls, 2 s apart, and its launch.
const RELAUNCH_WITHIN: Duration = Duration::from_secs(12);

/// Port 4417 as `pid_on_port` reports it: taken by PID 4242 until the instant `hold_for` sets.
#[derive(Default)]
struct PortHold(Arc<Mutex<Option<Instant>>>);

impl PortHold {
    fn hold_for(&self, d: Duration) {
        *self.0.lock().unwrap() = Some(Instant::now() + d);
    }
}

/// Past the launcher's three missed polls, 2 s apart, and the landing watch's polls, 2 s apart too.
const SLOW_STOP: Duration = Duration::from_secs(9);
/// The slow stop, the exit and some slack.
const SLOW_QUIT_EXITS_WITHIN: Duration = Duration::from_secs(20);

async fn exit_code_after_a_slow_quit(app: App) -> i32 {
    tokio::time::timeout(SLOW_QUIT_EXITS_WITHIN, app.wait()).await.expect("the control process exited")
}

async fn json_of(reply: reqwest::Response) -> Value {
    let text = reply.text().await.expect("the whole reply arrives");
    serde_json::from_str(&text).unwrap()
}

/// `app.wait()` with a bound, so a control process that never exits fails the test instead of hanging it.
async fn exit_code(app: App) -> i32 {
    tokio::time::timeout(Duration::from_secs(10), app.wait()).await.expect("the control process exited")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dev_root_never_registers() {
    // Arrange: a root that did not come from the exe's folder, with an exe in it
    let rig = Rig::new("PLrealplaylist001");
    rig.write("streamloop.exe", b"exe");
    let targets = &rig.registration.targets;

    // Act
    let app = rig.start().await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Assert
    assert_eq!(registration::registered_root(targets), None);
    assert!(!rig.registration.start_menu_dir().join("StreamLoop.lnk").exists());
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installed_root_registers_itself_at_start_and_follows_an_update_of_its_version() {
    // Arrange
    let mut rig = Rig::new("PLrealplaylist001");
    rig.from_exe = true;
    rig.write("streamloop.exe", b"exe");
    rig.write("data/cache/big.mp4", &vec![0; 5_000_000]);
    let targets = rig.registration.targets.clone();
    registration::register(&targets, &rig.root, "3.0.0", 1).unwrap();

    // Act
    let app = rig.start().await;
    let expected = Some((rig.root.clone(), VERSION.to_string()));
    rig.wait_until("the entry follows the version", || registration::registered_root(&targets) == expected).await;

    // Assert
    assert_eq!(registration::registered_root(&targets), expected);
    let size = streamloop_install::testing::estimated_size(&targets).unwrap();
    assert!(size >= 1 && size < 100, "the size leaves data\\ out: {size} KB");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registration_that_fails_does_not_stop_the_start() {
    // Arrange: the Start menu "folder" is a file, so the link cannot be written
    let mut rig = Rig::new("PLrealplaylist001");
    rig.from_exe = true;
    rig.write("streamloop.exe", b"exe");
    std::fs::write(rig.registration.start_menu_dir(), b"a file").unwrap();

    // Act
    let app = rig.start().await;
    let status = rig.get("/api/status").await;
    rig.wait_until("the failure is logged", || captured_logs().text().contains("Could not register StreamLoop in Settings, Apps")).await;

    // Assert
    assert!(status.is_object());
    assert_eq!(registration::registered_root(&rig.registration.targets), None);
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_launcher_starts_while_the_registration_is_still_running() {
    // Arrange: a registration that does not return until released
    let mut rig = Rig::new("PLrealplaylist001");
    rig.launchable();
    rig.sup.set_status(None);
    rig.from_exe = true;
    for rel in streamloop_common::paths::PART_PATHS {
        rig.write(rel, b"part");
    }
    let (entered, release) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    rig.registrar = Some({
        let (entered, release) = (entered.clone(), release.clone());
        Arc::new(move |_: &Path| {
            entered.store(true, Ordering::SeqCst);
            let began = Instant::now();
            while !release.load(Ordering::SeqCst) && began.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(registration::Refresh::Registered)
        })
    });

    // Act
    let started = tokio::time::timeout(Duration::from_secs(3), rig.start()).await;
    let app = started.expect("the start did not wait for the registration");
    rig.wait_until("the registration began", || entered.load(Ordering::SeqCst)).await;
    rig.wait_for(RELAUNCH_WITHIN, "the launcher spawns the supervisor", || rig.spawns() > 0).await;

    // Assert
    assert!(!release.load(Ordering::SeqCst), "the registration was still held when the launcher spawned");
    release.store(true, Ordering::SeqCst);
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_run_starts_nothing_until_a_playlist_is_saved() {
    // Arrange: the shipped example's placeholder playlist
    let rig = Rig::new("PLxxxxxxxxxxxxxxxx");
    let app = rig.start().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let polls_on_first_run = rig.status_polls();

    // Act
    let saved = rig.post("/api/config", json!({ "playlists": [{ "id": "PLrealplaylist001" }] })).await;
    rig.wait_until("the launcher polls the supervisor", || rig.status_polls() > 0).await;

    // Assert
    assert_eq!(saved.status(), 200);
    assert_eq!(polls_on_first_run, 0, "a first run must not start the launcher");
    assert!(rig.spawner.0.lock().unwrap().is_empty(), "the supervisor answers, so nothing is spawned");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_config_is_written_from_the_built_in_default() {
    // Arrange: a root with no config.json and no config.example.json
    let rig = Rig::new("PLxxxxxxxxxxxxxxxx");
    let config_json = rig.root.join("app").join("config.json");
    std::fs::remove_file(&config_json).unwrap();
    assert!(!rig.root.join("app").join("config.example.json").exists());

    // Act
    let app = rig.start().await;

    // Assert
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&config_json).unwrap()).unwrap();
    let default: Value = serde_json::from_str(streamloop_common::config::DEFAULT_CONFIG).unwrap();
    assert_eq!(written["playlists"], default["playlists"]);
    assert_eq!(written["supervisor"]["encoder"], default["supervisor"]["encoder"]);
    drop(app);
}

/// A reload that got no answer within the client's 1 s, as on Windows when nothing listens on 4417.
fn unanswered_reload() -> ReloadResult {
    ReloadResult { ok: false, restart_required: false, error: Some("The operation was aborted due to timeout".into()), code: None, unanswered: true }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_run_save_reports_no_reload_error_since_no_supervisor_runs() {
    // Arrange: the wizard's system check saves its settings before Finish launches any supervisor
    let rig = Rig::new("PLxxxxxxxxxxxxxxxx");
    rig.sup.set_status(None);
    rig.sup.set_reload_result(unanswered_reload());
    let app = rig.start().await;

    // Act
    let saved = json_of(rig.post("/api/config", json!({ "supervisor": { "cacheBudgetMb": 4096 } })).await).await;

    // Assert
    assert_eq!(saved["ok"], true, "{saved}");
    assert!(saved["reloadError"].is_null(), "{saved}");
    assert!(saved["reloadErrorCode"].is_null(), "{saved}");
    assert!(rig.sup.calls().iter().any(|c| matches!(c, Call::Reload(_))), "the reload is still asked for");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_save_reports_a_reload_the_attached_supervisor_did_not_answer() {
    // Arrange: the launcher has attached to a supervisor, which then answers no reload
    let rig = Rig::new("PLrealplaylist001");
    let app = rig.start().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while rig.get("/api/status").await["launcher"] != "running" {
        assert!(tokio::time::Instant::now() < deadline, "the launcher never attached");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rig.sup.set_reload_result(unanswered_reload());

    // Act
    let saved = json_of(rig.post("/api/config", json!({ "twitchChannel": "other" })).await).await;

    // Assert
    assert_eq!(saved["reloadError"], "The operation was aborted due to timeout", "{saved}");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saving_config_rebuilds_discord_and_twitch_but_keeps_the_restart_clock() {
    // Arrange: one restart through the first Twitch checker
    let rig = Rig::new("PLrealplaylist001");
    let app = rig.start().await;
    let before = app.twitch();
    before.handle_frozen().await;

    // Act
    let saved = rig.post("/api/config", json!({ "discord": { "webhookUrl": NEW_HOOK } })).await;
    let after = app.twitch();
    after.handle_frozen().await;

    // Assert
    assert_eq!(saved.status(), 200);
    assert!(!Arc::ptr_eq(&before, &after), "the save builds a new Twitch checker");
    assert_eq!(rig.restart_encoder_calls(), 1, "the second freeze falls inside the shared 30 min window");
    let hooks: Vec<String> = rig.http.requests().iter().map(|r| r.url.clone()).collect();
    assert!(hooks.iter().any(|u| u == NEW_HOOK), "the window's critical goes to the new webhook: {hooks:?}");
    assert!(!hooks.iter().any(|u| u == OLD_HOOK), "nothing goes to the old webhook: {hooks:?}");
    drop(app);
}

/// The sign-in is DPAPI-sealed as the control process seals it, so the start's token check can read it.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_save_keeps_the_twitch_sign_in() {
    // Arrange: a stored sign-in for the checked channel and no pasted credentials
    let rig = Rig::new("PLrealplaylist001");
    rig.patch_config(json!({ "twitchChannel": "mychannel", "twitchLivenessEnabled": true }));
    let sign_in = StoredSignIn {
        login: "mychannel".into(),
        user_id: "42".into(),
        refresh_token_protected: streamloop_common::secret::protect("refresh").unwrap(),
        seen_live: true,
        not_seen_warned: false,
        lapsed: false,
        saved_at: "2026-12-01T10:00:00.000Z".into(),
    };
    std::fs::create_dir_all(rig.layout().data).unwrap();
    store::save(&rig.layout().twitch_auth, &AuthFile { channel: Some(sign_in), ..AuthFile::default() }).unwrap();
    let app = rig.start().await;

    // Act
    let saved = rig.post("/api/config", json!({ "discord": { "botName": "Renamed" } })).await;
    let auth = rig.get("/api/twitch/auth").await;

    // Assert
    assert_eq!(saved.status(), 200);
    assert_eq!(auth["state"], "signed-in", "{auth}");
    assert_eq!(auth["login"], "mychannel", "{auth}");
    assert!(app.twitch().enabled(), "the rebuilt check runs on the sign-in");
    drop(app);
}

/// The stream key and the sign-in are DPAPI-sealed as the control process seals them.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_key_of_another_channel_keeps_the_live_check_from_restarting() {
    // Arrange: signed in as account 42 and seen live, while the key streams to account 99
    let rig = Rig::new("PLrealplaylist001");
    rig.patch_config(json!({
        "twitchChannel": "mychannel",
        "twitchLivenessEnabled": true,
        "supervisor": { "streamKeyProtected": streamloop_common::secret::protect("live_99_abc").unwrap() },
    }));
    let sign_in = StoredSignIn {
        login: "mychannel".into(),
        user_id: "42".into(),
        refresh_token_protected: streamloop_common::secret::protect("refresh").unwrap(),
        seen_live: true,
        not_seen_warned: false,
        lapsed: false,
        saved_at: "2026-12-01T10:00:00.000Z".into(),
    };
    store::save(&rig.layout().twitch_auth, &AuthFile { channel: Some(sign_in), ..AuthFile::default() }).unwrap();
    rig.sup.set_status(Some(SupervisorStatus { encoder: Some(EncoderStatus { alive: Some(true), ..EncoderStatus::default() }), ..playing() }));
    let tokens = json!({ "access_token": "A", "refresh_token": "R2", "expires_in": 14400 });
    rig.http.respond("https://id.twitch.tv/oauth2/token", 200, &tokens.to_string());
    rig.http.respond("https://id.twitch.tv/oauth2/validate", 200, &json!({ "login": "mychannel", "user_id": "42" }).to_string());
    rig.http.respond("https://api.twitch.tv/helix/streams", 200, r#"{"data":[]}"#);
    let app = rig.start().await;

    // Act
    for _ in 0..3 {
        app.twitch().check().await;
    }

    // Assert
    assert_eq!(rig.restart_encoder_calls(), 0);
    let timeline = rig.timeline().await;
    assert!(timeline.iter().any(|m| m.starts_with("StreamLoop is signed in to Twitch as mychannel, but its stream key belongs to another channel")), "{timeline:?}");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_alert_held_back_before_a_config_save_goes_out_through_the_new_notifier() {
    // Arrange: the old webhook cannot be reached when the window's critical tries it
    let rig = Rig::new("PLrealplaylist001");
    rig.http.route(OLD_HOOK, |_| Err(HttpError::connect("ECONNECT", "connection failed")));
    let app = rig.start().await;
    app.twitch().handle_frozen().await;
    app.twitch().handle_frozen().await;
    rig.wait_until("the critical is tried", || !rig.discord_posts().is_empty()).await;
    let to_new_hook = || -> Vec<String> {
        rig.http.requests().iter().filter(|r| r.url == NEW_HOOK).map(|r| String::from_utf8_lossy(r.body.as_deref().unwrap_or_default()).into_owned()).collect()
    };

    // Act
    let saved = rig.post("/api/config", json!({ "discord": { "webhookUrl": NEW_HOOK } })).await;
    rig.post("/api/discord/test", json!({})).await;
    rig.wait_for(Duration::from_secs(10), "the test notification goes out", || to_new_hook().len() >= 2).await;

    // Assert
    assert_eq!(saved.status(), 200);
    let posts = to_new_hook();
    assert!(posts[0].contains("held back") && posts[0].contains("frozen picture"), "{}", posts[0]);
    assert!(posts[1].contains("Test notification"), "{}", posts[1]);
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_port_returns_2_with_the_message() {
    // Arrange: another program holds the port
    let rig = Rig::new("PLrealplaylist001");
    let _held = std::net::TcpListener::bind(("127.0.0.1", rig.port)).unwrap();

    // Act
    let code = app::serve(rig.wiring()).await;

    // Assert
    assert_eq!(code, 2);
    let message = format!("Port {} is in use. Is another StreamLoop running? Close it and start this one again.", rig.port);
    assert!(captured_logs().text().contains(&message), "the log says why");
    assert_eq!(rig.status_polls(), 0, "nothing starts without the port");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_does_not_touch_a_streamloop_vbs() {
    // Arrange: a StreamLoop.vbs that points at this install's START.bat, as 3.1 wrote it
    let rig = Rig::new("PLrealplaylist001");
    let bat = rig.root.join("START.bat");
    let text = format!("Set WshShell = CreateObject(\"WScript.Shell\")\r\nWshShell.Run \"\"\"{}\"\"\", 1, False", bat.display());
    let vbs = rig.root.join("startup").join("StreamLoop.vbs");
    std::fs::create_dir_all(vbs.parent().unwrap()).unwrap();
    std::fs::write(&vbs, &text).unwrap();
    // Act
    let app = rig.start().await;
    // Assert
    assert_eq!(std::fs::read_to_string(&vbs).unwrap(), text);
    assert_eq!(rig.autostart.run_value().unwrap(), None);
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_and_pot_are_left_alone_at_start() {
    // Arrange: what a 3.0 install and the old fallback token server left behind
    let rig = Rig::new("PLrealplaylist001");
    for rel in ["app/src/server/index.ts", "app/package.json", "supervisor/streamloop-supervisor.exe", "_update_tmp/app/package.json", "START.bat.new", "pot/build/main.js", "node/node.exe"] {
        rig.write(rel, b"x");
    }
    // Act
    let app = rig.start().await;
    // Assert
    for rel in ["app/src/server/index.ts", "app/package.json", "supervisor/streamloop-supervisor.exe", "_update_tmp/app/package.json", "START.bat.new", "pot/build/main.js", "node/node.exe"] {
        assert!(rig.root.join(rel).exists(), "{rel} stays");
    }
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_files_from_a_rollback_are_removed_at_the_next_start() {
    // Arrange: a rollback set aside the new exe, two parts the saved manifest names, and a part that was new in the
    // version that rolled back, so only its record names it
    let rig = Rig::new("PLrealplaylist001");
    let parts = [PartSpec::new("ffmpeg/ffmpeg.exe", b"ffmpeg"), PartSpec::new("yt-dlp/deno.exe", b"deno")];
    rig.write("data/manifest.json", &support::release::manifest_bytes(VERSION, b"exe", "https://github.com/Sponsorn/streamloop/releases/download", &parts));
    let record = json!({ "from": VERSION, "to": NEW_VERSION, "onAir": true, "held": false, "parts": ["ffmpeg/ffmpeg.exe", "supervisor/added.exe"] });
    rig.write("data/update-rolled-back", record.to_string().as_bytes());
    let bad = ["streamloop.exe.bad", "ffmpeg/ffmpeg.exe.bad", "yt-dlp/deno.exe.bad", "supervisor/added.exe.bad"];
    let kept = ["streamloop.exe", "ffmpeg/ffmpeg.exe", "yt-dlp/deno.exe", "supervisor/slate.mp4.bad"];
    for rel in bad.iter().chain(&kept) {
        rig.write(rel, b"x");
    }
    // Act
    let app = rig.start().await;
    // Assert
    for rel in bad {
        assert!(!rig.root.join(rel).exists(), "{rel} goes");
    }
    for rel in kept {
        assert!(rig.root.join(rel).exists(), "{rel} stays");
    }
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_old_part_is_removed_at_start_and_one_without_its_file_stays() {
    // Arrange: a confirmed update whose ffmpeg.exe.old outlived the confirmation's tries, and a deno.exe.old whose
    // deno.exe is gone
    let rig = Rig::new("PLrealplaylist001");
    let parts = [PartSpec::new("ffmpeg/ffmpeg.exe", b"ffmpeg"), PartSpec::new("yt-dlp/deno.exe", b"deno")];
    rig.write("data/manifest.json", &support::release::manifest_bytes(VERSION, b"exe", "https://github.com/Sponsorn/streamloop/releases/download", &parts));
    for rel in ["streamloop.exe", "ffmpeg/ffmpeg.exe", "ffmpeg/ffmpeg.exe.old", "yt-dlp/deno.exe.old"] {
        rig.write(rel, b"x");
    }
    // Act
    let app = rig.start().await;
    // Assert
    assert!(!rig.root.join("ffmpeg/ffmpeg.exe.old").exists());
    assert!(rig.root.join("ffmpeg/ffmpeg.exe").exists());
    assert!(rig.root.join("yt-dlp/deno.exe.old").exists(), "the only deno left");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_parts_stay_at_a_start_that_confirms_an_update() {
    // Arrange: a part landing that the new supervisor has not confirmed yet
    let rig = Rig::new("PLrealplaylist001");
    rig.sup.set_status(None);
    let parts = [PartSpec::new("ffmpeg/ffmpeg.exe", b"ffmpeg")];
    rig.write("data/manifest.json", &support::release::manifest_bytes("3.0.9", b"exe", "https://github.com/Sponsorn/streamloop/releases/download", &parts));
    let record = json!({ "from": "3.0.9", "to": VERSION, "onAir": true, "held": false, "parts": ["ffmpeg/ffmpeg.exe"] });
    rig.write("_update/landed", record.to_string().as_bytes());
    for rel in ["streamloop.exe", "streamloop.exe.old", "ffmpeg/ffmpeg.exe", "ffmpeg/ffmpeg.exe.old"] {
        rig.write(rel, b"x");
    }
    // Act
    let app = rig.start().await;
    // Assert
    assert!(rig.root.join("ffmpeg/ffmpeg.exe.old").exists(), "a rollback may still need it");
    assert!(rig.layout().landed.exists());
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_install_missing_a_part_it_cannot_download_launches_nothing_and_says_so_in_the_status() {
    // Arrange: an install whose token server, slate and tools are gone, and no network
    let mut rig = Rig::new("PLrealplaylist001");
    rig.launchable();
    rig.sup.set_status(None);
    rig.from_exe = true;
    let app = rig.start().await;
    let mut repair = Value::Null;
    for _ in 0..60 {
        repair = rig.get("/api/status").await["repair"].clone();
        if repair["error"].is_string() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Act
    let start = rig.post("/api/stream/start", json!({})).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // Assert
    assert_eq!(start.status(), 200);
    assert_eq!(repair["error"], "StreamLoop is missing a file it needs and could not download it. Check the internet connection.");
    assert_eq!(rig.spawns(), 0);
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_update_lands_while_repair_holds_the_launcher() {
    // Arrange: a stopped stream would land the staged exe within seconds, but a part is missing and cannot be
    // downloaded
    let mut rig = Rig::new("PLrealplaylist001");
    rig.patch_config(json!({ "autoUpdateCheck": true }));
    rig.offer_new_version();
    rig.runner.push(Ok(RunOutput::ok(&format!("{NEW_VERSION}\r\n"))));
    rig.launchable();
    std::fs::remove_file(rig.layout().part("supervisor/slate.mp4")).unwrap();
    let app = rig.start().await;
    rig.post("/api/update/check", json!({})).await;
    rig.wait_until("the exe is staged", || rig.layout().staged_exe.exists()).await;

    // Act
    rig.post("/api/stream/stop", json!({})).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    let planned = rig.get("/api/update/status").await;
    let staged_after_the_planned_time = rig.layout().staged_exe.exists();
    rig.post("/api/update/apply", json!({})).await;
    let update = rig.get("/api/update/status").await;

    // Assert
    assert!(!rig.landed_anything(), "neither the planned landing nor Update Now began");
    assert_eq!(planned["error"], Value::Null, "the planned landing did not even try");
    assert!(staged_after_the_planned_time, "the staged update waits");
    assert_eq!(update["error"], "StreamLoop is still downloading a file it needs. Try the update again when that is done.");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_playlist_fetch_starts_while_a_landing_runs() {
    // Arrange: Update Now with the new exe staged, held where it waits for the new supervisor's launch
    let mut rig = Rig::new("PLrealplaylist001");
    rig.offer_new_version();
    rig.runner.push(Ok(RunOutput::ok(&format!("{NEW_VERSION}\r\n"))));
    rig.launchable();
    let gate = rig.hold_launches();
    let app = rig.start().await;
    rig.post("/api/update/check", json!({})).await;
    rig.wait_until("the exe is staged", || rig.layout().staged_exe.exists()).await;
    rig.sup.set_status(None);
    let applied = rig.post("/api/update/apply", json!({})).await;
    rig.wait_until("the new exe is launched", || rig.spawns() > 0).await;
    // Act
    let videos = reqwest::get(rig.url("/api/playlist/videos")).await.unwrap();
    let videos_status = videos.status();
    let videos_body = json_of(videos).await;
    // Assert
    assert_eq!(applied.status(), 200);
    assert_eq!(videos_status, reqwest::StatusCode::CONFLICT);
    assert_eq!(videos_body["error"], "An update is running. Try again when it is done.");
    let fetches = rig.runner.calls().into_iter().filter(|c| c.args.iter().any(|a| a == "--flat-playlist")).count();
    assert_eq!(fetches, 0, "yt-dlp ran during the landing");
    gate.add_permits(1);
    assert_eq!(exit_code(app).await, 75);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_75_hook_returns_75() {
    // Arrange: the control process in a runtime of its own, ended as `run` ends it, as the process exits
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.test_hooks = true;
    let wiring = rig.wiring();
    let process = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let code = runtime.block_on(app::serve(wiring));
        runtime.shutdown_background();
        code
    });
    rig.wait_for_server().await;

    // Act
    let reply = rig.post("/api/test/exit-75", json!({})).await;
    let code = tokio::task::spawn_blocking(move || process.join().unwrap()).await.unwrap();
    let status = reply.status();
    let body = json_of(reply).await;

    // Assert
    assert_eq!(code, 75);
    assert_eq!(status, 200);
    assert_eq!(body, json!({ "ok": true }), "the reply went out before the exit");
}

#[tokio::test]
async fn a_second_exit_request_changes_nothing() {
    // Arrange: two Update Now clicks that both reach the restart after one landing
    let exit = ExitSwitch::new();

    // Act
    let first = exit.request(75);
    let second = exit.request(75);
    let shutdown_after = exit.request(0);

    // Assert
    assert!(first);
    assert!(!second, "a second restart is a no-op");
    assert!(!shutdown_after, "nor does a later shutdown change the exit");
    assert_eq!(exit.wait().await, 75);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_guard_fallback_is_saved_in_the_config_the_dashboard_reads() {
    // Arrange: no supervisor answers, h264_nvenc fails twice and h264_amf works
    let rig = Rig::new("PLrealplaylist001");
    rig.sup.set_status(None);
    std::fs::create_dir_all(rig.root.join("ffmpeg")).unwrap();
    std::fs::write(rig.layout().ffmpeg, "").unwrap();
    std::fs::write(rig.layout().exe, "").unwrap();
    let failed = RunOutput { code: Some(1), ..RunOutput::default() };
    rig.runner.push(Ok(failed.clone()));
    rig.runner.push(Ok(failed));
    rig.runner.push(Ok(RunOutput::ok("")));
    let app = rig.start().await;

    // Act: Start launches at once, through the guard
    let started = rig.post("/api/stream/start", json!({})).await;
    rig.wait_until("the guard lets the launch through", || !rig.spawner.0.lock().unwrap().is_empty()).await;
    let shown = json_of(reqwest::get(rig.url("/api/config")).await.unwrap()).await;

    // Assert
    assert_eq!(started.status(), 200);
    assert_eq!(shown["supervisor"]["encoder"], "h264_amf", "the dashboard reads the fallback the guard saved");
    assert_eq!(shown["supervisor"]["preferredEncoder"], "h264_nvenc");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(rig.layout().config).unwrap()).unwrap();
    assert_eq!(saved["supervisor"]["encoder"], "h264_amf");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_youtube_pause_updates_yt_dlp() {
    // Arrange
    let rig = Rig::new("PLrealplaylist001");
    rig.patch_config(json!({ "autoUpdateYtdlp": true }));
    rig.write("yt-dlp/yt-dlp.exe", b"");
    for out in ["", "2026.11.22.232654\n", "", "2026.11.23.223556\n"] {
        rig.runner.push(Ok(RunOutput::ok(out)));
    }
    let updates = || rig.runner.calls().iter().filter(|c| c.args.last().is_some_and(|a| a == "-U")).count();
    let app = rig.start().await;
    rig.wait_until("the update at start", || updates() == 1).await;
    let pause = json!({
        "ts": "2026-11-23T20:08:27.478Z",
        "level": "critical",
        "kind": "youtube-breaker-open",
        "reason": "ERROR: [youtube] ki6bxoUh44w: Requested format is not available",
        "bot": false
    });

    // Act
    rig.write(&format!("data/logs/supervisor-events-{}.jsonl", local_date(SystemTime::now())), format!("{pause}\n").as_bytes());

    // Assert
    rig.wait_for(Duration::from_secs(6), "an update while YouTube lookups are paused", || updates() == 2).await;
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_returns_0_and_never_stops_the_supervisor() {
    // Arrange
    let rig = Rig::new("PLrealplaylist001");
    let app = rig.start().await;
    rig.wait_until("the launcher attaches", || rig.status_polls() > 0).await;

    // Act
    let reply = rig.post("/api/shutdown", json!({})).await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!(reply.status(), 200);
    assert_eq!(code, 0);
    assert!(!rig.sup.calls().contains(&Call::Shutdown), "no /shutdown reaches the supervisor");
}

/// Starts the control process with a supervisor that stops at `/shutdown`, quits it once the launcher has
/// attached, and returns the exit code.
async fn quit_and_exit(rig: &Rig) -> i32 {
    rig.sup.stop_answering_on_shutdown();
    let app = rig.start().await;
    rig.wait_until("the launcher attaches", || rig.status_polls() > 0).await;
    let reply = rig.post("/api/quit", json!({})).await;
    assert_eq!(reply.status(), 200);
    exit_code(app).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quit_stops_the_supervisor_and_exits_0() {
    // Arrange
    let rig = Rig::new("PLrealplaylist001");
    rig.sup.stop_answering_on_shutdown();
    let app = rig.start().await;
    rig.wait_until("the launcher attaches", || rig.status_polls() > 0).await;

    // Act
    let reply = rig.post("/api/quit", json!({})).await;
    let status = reply.status();
    let body = json_of(reply).await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!((status, body), (reqwest::StatusCode::OK, json!({ "ok": true })));
    assert_eq!(code, 0);
    assert_eq!(rig.supervisor_shutdowns(), 1, "the supervisor got POST /shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quit_writes_no_stopped_by_user_marker() {
    // Arrange
    let rig = Rig::new("PLrealplaylist001");

    // Act
    let code = quit_and_exit(&rig).await;

    // Assert
    assert_eq!(code, 0);
    assert!(!rig.layout().stopped_marker.exists(), "the next start follows autoStartStream");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quit_keeps_an_earlier_marker() {
    // Arrange: stopped from the dashboard before, so no supervisor runs
    let rig = Rig::new("PLrealplaylist001");
    rig.write("data/stopped-by-user", b"");
    rig.sup.set_status(None);
    let app = rig.start().await;

    // Act
    let reply = rig.post("/api/quit", json!({})).await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!(reply.status(), 200);
    assert_eq!(code, 0);
    assert!(rig.layout().stopped_marker.exists(), "Stop then Quit stays stopped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quit_holds_the_launcher_so_nothing_relaunches() {
    // Arrange: a supervisor that stops answering at /shutdown but holds port 4417 for 9 s more, past the
    // launcher's three missed polls, and a launch that would spawn
    let rig = Rig::new("PLrealplaylist001");
    rig.launchable();
    let (app, port) = rig.start_with_port_hold().await;

    // Act
    port.hold_for(SLOW_STOP);
    let reply = rig.post("/api/quit", json!({})).await;
    let code = exit_code_after_a_slow_quit(app).await;

    // Assert
    assert_eq!(reply.status(), 200);
    assert_eq!(code, 0);
    assert_eq!(rig.supervisor_shutdowns(), 1);
    assert_eq!(rig.spawns(), 0, "nothing was launched while the supervisor went away");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_during_the_quit_launches_nothing() {
    // Arrange: the quit's stop lasts 9 s, and a launch would spawn
    let rig = Rig::new("PLrealplaylist001");
    rig.launchable();
    let (app, port) = rig.start_with_port_hold().await;
    port.hold_for(SLOW_STOP);
    let quit = rig.post("/api/quit", json!({})).await;
    rig.wait_until("the quit stops the supervisor", || rig.supervisor_shutdowns() == 1).await;

    // Act
    let start = rig.post("/api/stream/start", json!({})).await;
    let code = exit_code_after_a_slow_quit(app).await;

    // Assert
    assert_eq!((quit.status(), start.status()), (reqwest::StatusCode::OK, reqwest::StatusCode::OK), "Start keeps its usual reply");
    assert_eq!(code, 0);
    assert_eq!(rig.spawns(), 0, "no supervisor outlives the control process");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_during_the_quit_keeps_an_earlier_marker() {
    // Arrange: stopped from the dashboard before, the quit's stop lasting 9 s, and a launch that would spawn
    let rig = Rig::new("PLrealplaylist001");
    rig.write("data/stopped-by-user", b"");
    rig.sup.set_status(None);
    rig.launchable();
    let (app, port) = rig.start_with_port_hold().await;
    port.hold_for(SLOW_STOP);
    let quit = rig.post("/api/quit", json!({})).await;
    rig.wait_until("the quit stops the supervisor", || rig.supervisor_shutdowns() == 1).await;

    // Act
    let start = rig.post("/api/stream/start", json!({})).await;
    let code = exit_code_after_a_slow_quit(app).await;

    // Assert
    assert_eq!((quit.status(), start.status()), (reqwest::StatusCode::OK, reqwest::StatusCode::OK));
    assert_eq!(code, 0);
    assert!(rig.layout().stopped_marker.exists(), "the next start stays stopped");
    assert_eq!(rig.spawns(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_now_right_after_the_quit_answers_lands_nothing() {
    // Arrange: the new exe staged, the quit's stop lasting 9 s, and a launch that would spawn
    let mut rig = Rig::new("PLrealplaylist001");
    rig.offer_new_version();
    rig.runner.push(Ok(RunOutput::ok(&format!("{NEW_VERSION}\r\n"))));
    rig.launchable();
    let (app, port) = rig.start_with_port_hold().await;
    rig.post("/api/update/check", json!({})).await;
    rig.wait_until("the exe is staged", || rig.layout().staged_exe.exists()).await;
    port.hold_for(SLOW_STOP);

    // Act: within the half second before the quit acts
    let quit = rig.post("/api/quit", json!({})).await;
    let applied = rig.post("/api/update/apply", json!({})).await;
    let code = exit_code_after_a_slow_quit(app).await;

    // Assert
    assert_eq!((quit.status(), applied.status()), (reqwest::StatusCode::OK, reqwest::StatusCode::OK), "Update Now keeps its usual reply");
    assert_eq!(code, 0);
    assert!(!rig.landed_anything());
    assert_eq!(rig.spawns(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_the_quit_lands_nothing() {
    // Arrange: the new exe staged with autoUpdateCheck on, so a dashboard Stop would land it, and the quit's
    // stop lasting 9 s
    let mut rig = Rig::new("PLrealplaylist001");
    rig.patch_config(json!({ "autoUpdateCheck": true }));
    rig.offer_new_version();
    rig.runner.push(Ok(RunOutput::ok(&format!("{NEW_VERSION}\r\n"))));
    rig.launchable();
    let (app, port) = rig.start_with_port_hold().await;
    rig.post("/api/update/check", json!({})).await;
    rig.wait_until("the exe is staged", || rig.layout().staged_exe.exists()).await;
    port.hold_for(SLOW_STOP);
    let quit = rig.post("/api/quit", json!({})).await;
    rig.wait_until("the quit stops the supervisor", || rig.supervisor_shutdowns() == 1).await;

    // Act
    let stop = rig.post("/api/stream/stop", json!({})).await;
    let code = exit_code_after_a_slow_quit(app).await;

    // Assert
    assert_eq!((quit.status(), stop.status()), (reqwest::StatusCode::OK, reqwest::StatusCode::OK));
    assert_eq!(code, 0);
    assert!(!rig.landed_anything());
    assert_eq!(rig.spawns(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quit_puts_its_line_on_the_timeline_and_on_discord_as_info() {
    // Arrange: the recovery toggle on, as by default, and off
    let on = Rig::new("PLrealplaylist001");
    let off = Rig::new("PLrealplaylist001");
    off.patch_config(json!({ "discord": { "webhookUrl": OLD_HOOK, "events": { "recovery": false } } }));

    // Act
    let codes = [quit_and_exit(&on).await, quit_and_exit(&off).await];

    // Assert
    assert_eq!(codes, [0, 0]);
    for rig in [&on, &off] {
        assert!(rig.timeline_on_disk().contains(&QUIT_LINE.to_string()), "{:?}", rig.timeline_on_disk());
    }
    let sent: Vec<Value> = on.discord_posts().iter().map(|p| serde_json::from_str(p).unwrap()).filter(|p: &Value| p.to_string().contains(QUIT_LINE)).collect();
    assert_eq!(sent.len(), 1, "{:?}", on.discord_posts());
    assert_eq!(sent[0]["embeds"][0]["color"], 3_447_003, "sent as info");
    assert!(!off.discord_posts().iter().any(|p| p.contains(QUIT_LINE)), "{:?}", off.discord_posts());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quit_asked_twice_runs_once() {
    // Arrange
    let rig = Rig::new("PLrealplaylist001");
    rig.sup.stop_answering_on_shutdown();
    let app = rig.start().await;
    rig.wait_until("the launcher attaches", || rig.status_polls() > 0).await;

    // Act
    let first = rig.post("/api/quit", json!({})).await;
    let second = rig.post("/api/quit", json!({})).await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!((first.status(), second.status()), (reqwest::StatusCode::OK, reqwest::StatusCode::OK));
    assert_eq!(code, 0);
    assert_eq!(rig.supervisor_shutdowns(), 1);
    assert_eq!(rig.timeline_on_disk().iter().filter(|m| *m == QUIT_LINE).count(), 1);
}

/// A `launch` helper whose supervisor starts answering `after` the spawn. The helper exits then, as `launch`
/// exits once the supervisor's port answers.
struct LateSupervisor {
    sup: Arc<FakeSupervisor>,
    after: Duration,
    spawned: Mutex<Option<Instant>>,
}

struct HandsOff(tokio::sync::oneshot::Receiver<()>);

#[async_trait]
impl SpawnHandle for HandsOff {
    async fn exit_code(self: Box<Self>) -> Option<i32> {
        let _ = self.0.await;
        Some(0)
    }
}

impl Spawner for LateSupervisor {
    fn spawn(&self, _exe: &Path, _args: &[String]) -> std::io::Result<Box<dyn SpawnHandle>> {
        *self.spawned.lock().unwrap() = Some(Instant::now());
        let (up, handed_off) = tokio::sync::oneshot::channel();
        let (sup, after) = (self.sup.clone(), self.after);
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            sup.set_status(Some(playing()));
            let _ = up.send(());
        });
        Ok(Box::new(HandsOff(handed_off)))
    }
}

async fn sleep_until(at: Instant) {
    tokio::time::sleep(at.saturating_duration_since(Instant::now())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quit_right_after_a_launch_stops_the_supervisor_that_launch_brings_up() {
    // Arrange: nothing answers, so the launcher launches a supervisor that answers 1 s after the spawn
    let rig = Rig::new("PLrealplaylist001");
    rig.sup.set_status(None);
    rig.sup.stop_answering_on_shutdown();
    rig.launchable();
    let spawner = Arc::new(LateSupervisor { sup: rig.sup.clone(), after: Duration::from_secs(1), spawned: Mutex::new(None) });
    let mut wiring = rig.wiring();
    wiring.spawner = spawner.clone();
    let app = App::start(wiring).await.unwrap_or_else(|code| panic!("the control process did not start: exit {code}"));
    rig.wait_for(RELAUNCH_WITHIN, "the launcher spawns a supervisor", || spawner.spawned.lock().unwrap().is_some()).await;
    let spawned = spawner.spawned.lock().unwrap().expect("spawned");
    sleep_until(spawned + Duration::from_millis(100)).await;

    // Act
    let reply = rig.post("/api/quit", json!({})).await;
    let code = exit_code(app).await;
    sleep_until(spawned + Duration::from_millis(1500)).await;

    // Assert
    assert_eq!(reply.status(), 200);
    assert_eq!(code, 0);
    assert_eq!(rig.supervisor_shutdowns(), 1);
    assert!(rig.sup.status().await.is_none(), "the supervisor that came up after the quit began was stopped before the exit");
}

#[test]
fn an_unknown_argument_returns_64() {
    // Arrange
    let args = vec!["--bogus".to_string()];

    // Act
    let code = app::run(args);

    // Assert
    assert_eq!(code, 64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_landing_is_confirmed_by_the_check_and_stays_held() {
    // Arrange: landed while the stream waited for Start, no supervisor, and a launch would spawn
    let rig = Rig::new("PLrealplaylist001");
    rig.sup.set_status(None);
    rig.landed(VERSION, false, true);
    rig.runner.push(Ok(RunOutput::ok("ok")));
    rig.launchable();

    // Act
    let app = rig.start().await;
    rig.wait_until("the update is confirmed", || !rig.layout().landed.exists()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Assert
    assert_eq!(rig.runner.calls()[0].args, ["check", "--root", &rig.root.to_string_lossy()], "the check confirmed it");
    assert!(rig.spawner.0.lock().unwrap().is_empty(), "nothing is launched");
    assert!(rig.layout().waiting_for_start.exists(), "the stream still waits for Start");
    assert_eq!(rig.get("/api/status").await["launcher"], "ready");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_on_air_landing_is_not_held_once_confirmed() {
    // Arrange: the new supervisor answers with this version
    let rig = Rig::new("PLrealplaylist001");
    rig.landed(VERSION, false, false);

    // Act
    let app = rig.start().await;
    rig.wait_until("the update is confirmed", || !rig.layout().landed.exists()).await;

    // Assert
    assert!(!rig.layout().waiting_for_start.exists());
    assert_eq!(rig.get("/api/status").await["launcher"], "running");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_landing_that_never_swapped_relaunches_the_supervisor() {
    // Arrange: a landing of another version cut off before its renames, after the supervisor had stopped
    let rig = Rig::new("PLrealplaylist001");
    rig.sup.set_status(None);
    rig.landed(NEW_VERSION, false, false);
    rig.launchable();

    // Act
    let app = rig.start().await;
    rig.wait_for(RELAUNCH_WITHIN, "the supervisor is launched", || rig.spawns() > 0).await;

    // Assert
    assert!(!rig.layout().landed.exists());
    assert!(!rig.layout().waiting_for_start.exists());
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn during_a_confirmation_update_now_is_refused_and_a_check_stages_nothing() {
    // Arrange: an install with a newer release offered, and a confirmation that waits for a supervisor
    let mut rig = Rig::new("PLrealplaylist001");
    rig.offer_new_version();
    rig.sup.set_status(None);
    rig.landed(VERSION, true, false);
    let app = rig.start().await;

    // Act
    let applied = rig.post("/api/update/apply", json!({})).await;
    let applied_status = applied.status();
    let applied = json_of(applied).await;
    let checked = json_of(rig.post("/api/update/check", json!({})).await).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Assert
    assert_eq!(applied_status, 409);
    assert_eq!(applied, json!({ "error": "An update is running. Try again when it is done." }));
    assert_eq!((checked["updateAvailable"].clone(), checked["latestVersion"].clone()), (json!(false), Value::Null), "the check did not run");
    assert!(rig.updater_http.requests().is_empty(), "nothing was downloaded");
    assert!(!rig.layout().staged_exe.exists());
    assert!(rig.layout().landed.exists(), "still confirming");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_now_on_a_first_run_installs_without_starting_a_supervisor() {
    // Arrange: an install with only the example's playlist, the new exe staged, and a launch that would spawn
    let mut rig = Rig::new("PLxxxxxxxxxxxxxxxx");
    rig.offer_new_version();
    rig.sup.set_status(None);
    rig.runner.push(Ok(RunOutput::ok(&format!("{NEW_VERSION}\r\n"))));
    rig.launchable();
    let app = rig.start().await;
    let checked = json_of(rig.post("/api/update/check", json!({})).await).await;
    rig.wait_until("the exe is staged", || rig.layout().staged_exe.exists()).await;

    // Act
    let applied = rig.post("/api/update/apply", json!({})).await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!(checked["updateAvailable"], true);
    assert_eq!(applied.status(), 200);
    assert_eq!(code, 75);
    assert_eq!(std::fs::read(rig.layout().exe).unwrap(), NEW_EXE.as_bytes());
    let record = LandedRecord::read(&rig.layout().landed).expect("the landing left its record");
    assert!(record.held, "a first run counts as held, so the next start confirms with the check");
    assert!(rig.spawner.0.lock().unwrap().is_empty(), "no supervisor is started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ctrl_c_during_the_start_ends_the_process_with_0_once_it_is_up() {
    // Arrange
    let rig = Rig::new("PLrealplaylist001");
    rig.stop.send(()).unwrap();

    // Act
    let app = rig.start().await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ctrl_c_after_a_restart_was_asked_keeps_75() {
    // Arrange
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.test_hooks = true;
    let app = rig.start().await;
    let reply = rig.post("/api/test/exit-75", json!({})).await;

    // Act
    rig.stop.send(()).unwrap();
    let code = exit_code(app).await;

    // Assert
    assert_eq!(reply.status(), 200);
    assert_eq!(code, 75);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_by_start_bat_goes_to_the_timeline_and_out_once_as_a_critical() {
    // Arrange: START.bat put this exe back and moved the record, leaving the progress at the check
    let rig = Rig::new("PLrealplaylist001");
    let progress = json!({
        "from": VERSION, "to": NEW_VERSION, "parts": [], "folders": [], "step": "check", "result": "running", "reason": null,
        "startedAt": "2026-11-10T10:00:00.000Z", "stepStartedAt": "2026-11-10T10:00:20.000Z", "baseline": null
    });
    rig.write("data/update-state.json", progress.to_string().as_bytes());
    rig.rolled_back(false);
    let text = format!("The update to {NEW_VERSION} failed at checking the new version: The updated StreamLoop stopped before it was confirmed. Still on {VERSION}.");

    // Act
    let app = rig.start().await;
    rig.wait_until("the critical is sent", || !rig.discord_posts().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Assert
    assert!(rig.timeline().await.contains(&text), "{:?}", rig.timeline().await);
    let posts = rig.discord_posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(posts[0].contains(&text) && posts[0].contains("CRITICAL"), "{}", posts[0]);
    let state: Value = serde_json::from_str(&std::fs::read_to_string(rig.layout().update_state).unwrap()).unwrap();
    assert_eq!(state["result"], "rolled-back");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_landed_start_that_was_not_held_relaunches_a_supervisor_that_is_down() {
    // Arrange: an on-air landing whose one launch did not bring a supervisor up
    let rig = Rig::new("PLrealplaylist001");
    rig.sup.set_status(None);
    rig.landed(VERSION, true, false);
    rig.launchable();

    // Act
    let app = rig.start().await;
    let held_at_start = rig.layout().waiting_for_start.exists();
    rig.wait_for(RELAUNCH_WITHIN, "the launcher relaunches the supervisor", || rig.spawns() > 0).await;

    // Assert
    assert!(!held_at_start, "a landing that was on air does not wait for Start");
    assert!(rig.layout().landed.exists(), "the confirmation still runs");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_by_the_keeper_brings_an_on_air_stream_back_with_auto_start_stream_off() {
    // Arrange
    let mut rig = Rig::new("PLrealplaylist001");
    rig.patch_config(json!({ "autoStartStream": false }));
    rig.vars.start = Some("rollback".into());
    rig.vars.keeper = true;
    rig.rolled_back(false);
    rig.sup.set_status(None);
    rig.launchable();

    // Act
    let app = rig.start().await;
    let held_at_start = rig.layout().waiting_for_start.exists();
    rig.wait_for(RELAUNCH_WITHIN, "the launcher relaunches the supervisor", || rig.spawns() > 0).await;

    // Assert
    assert!(!held_at_start, "the stream was on air before the update");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_by_the_keeper_keeps_a_held_stream_held_with_auto_start_stream_on() {
    // Arrange
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("rollback".into());
    rig.vars.keeper = true;
    rig.rolled_back(true);
    rig.sup.set_status(None);
    rig.launchable();

    // Act
    let app = rig.start().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Assert
    assert!(rig.layout().waiting_for_start.exists(), "the stream waited for Start before the update");
    assert_eq!(rig.get("/api/status").await["launcher"], "ready");
    assert_eq!(rig.spawns(), 0);
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn during_a_confirmation_stop_is_let_through_and_the_check_confirms_the_update() {
    // Arrange: an on-air landing whose new supervisor has not answered yet
    let rig = Rig::new("PLrealplaylist001");
    rig.sup.set_status(None);
    rig.landed(VERSION, true, false);
    rig.runner.push(Ok(RunOutput::ok("ok")));
    let app = rig.start().await;

    // Act
    let stop = rig.post("/api/stream/stop", json!({})).await;
    let stop_status = stop.status();
    let start = rig.post("/api/stream/start", json!({})).await;
    let start_status = start.status();
    let start = json_of(start).await;
    rig.wait_for(Duration::from_secs(6), "the update is confirmed", || !rig.layout().landed.exists()).await;

    // Assert
    assert_eq!(stop_status, 200);
    assert_eq!((start_status, start), (reqwest::StatusCode::CONFLICT, json!({ "error": "An update is running. Try again when it is done." })));
    assert!(rig.sup.calls().contains(&Call::Shutdown));
    assert!(rig.layout().stopped_marker.exists());
    assert_eq!(rig.runner.calls()[0].args, ["check", "--root", &rig.root.to_string_lossy()], "the check confirmed it");
    assert_eq!(rig.spawns(), 0);
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ctrl_c_during_a_landing_exits_once_the_new_supervisor_is_launched() {
    // Arrange: the new exe staged, then Update Now with the supervisor gone and a launch helper that has not handed off
    let mut rig = Rig::new("PLrealplaylist001");
    rig.offer_new_version();
    rig.runner.push(Ok(RunOutput::ok(&format!("{NEW_VERSION}\r\n"))));
    rig.launchable();
    let gate = rig.hold_launches();
    let app = rig.start().await;
    rig.post("/api/update/check", json!({})).await;
    rig.wait_until("the exe is staged", || rig.layout().staged_exe.exists()).await;
    rig.sup.set_status(None);
    let applied = rig.post("/api/update/apply", json!({})).await;
    rig.wait_until("the new exe is launched", || rig.spawns() > 0).await;

    // Act
    rig.stop.send(()).unwrap();
    let wait = app.wait();
    tokio::pin!(wait);
    let before_hand_off = tokio::time::timeout(Duration::from_millis(700), &mut wait).await;
    let exited_early = before_hand_off.is_ok();
    gate.add_permits(1);
    let code = match before_hand_off {
        Ok(code) => code,
        Err(_) => tokio::time::timeout(Duration::from_secs(10), &mut wait).await.expect("the control process exited"),
    };

    // Assert
    assert_eq!(applied.status(), 200);
    assert!(!exited_early, "the exit did not wait for the landing's launch");
    assert_eq!(code, 0);
    assert_eq!(std::fs::read(rig.layout().exe).unwrap(), NEW_EXE.as_bytes());
    assert!(rig.layout().landed.exists(), "the next start confirms the update");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_with_auto_open_admin_still_loads_and_a_save_drops_the_key() {
    // Arrange
    let rig = Rig::new("PLrealplaylist001");
    rig.patch_config(json!({ "autoOpenAdmin": true }));
    let app = rig.start().await;

    // Act
    let saved = rig.post("/api/config", json!({ "discord": { "webhookUrl": NEW_HOOK } })).await;

    // Assert
    assert_eq!(saved.status(), 200);
    let file: Value = serde_json::from_str(&std::fs::read_to_string(rig.layout().config).unwrap()).unwrap();
    assert!(file.get("autoOpenAdmin").is_none());
    drop(app);
}

/// A `detach` that did not start the keeper, with what it said.
fn detach_failed(said: &str) -> RunOutput {
    RunOutput { code: Some(1), stdout: Vec::new(), stderr: said.as_bytes().to_vec() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_control_process_under_start_bat_hands_over_at_once_when_not_confirming() {
    // Arrange: a START.bat started by hand, and a detach that starts the keeper
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("first".into());
    rig.runner.push(Ok(RunOutput::ok("")));

    // Act
    let app = rig.start().await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!(code, 0, "START.bat stays down on 0");
    let calls = rig.detach_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].program, rig.layout().exe.to_string_lossy());
    let (root, pid) = (rig.root.to_string_lossy().into_owned(), std::process::id().to_string());
    assert_eq!(calls[0].args, ["detach", "keeper", "--root", root.as_str(), "--after", pid.as_str()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_hands_over_only_after_the_confirmation_succeeds() {
    // Arrange: START.bat restarted the landed version, whose supervisor has not answered yet
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("restart".into());
    rig.sup.set_status(None);
    rig.landed(VERSION, false, false);
    rig.runner.push(Ok(RunOutput::ok("")));
    let app = rig.start().await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let tries_while_confirming = rig.detach_calls().len();

    // Act: the new supervisor answers with this version
    rig.sup.set_status(Some(playing()));
    let code = exit_code(app).await;

    // Assert
    assert_eq!(tries_while_confirming, 0);
    assert!(!rig.layout().landed.exists(), "the update was confirmed");
    assert_eq!(rig.detach_calls().len(), 1);
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_under_start_bat_does_not_hand_over() {
    // Arrange: START.bat restarted an on-air landing whose supervisor never answers, with a short window
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("restart".into());
    rig.confirm_within = Duration::from_millis(300);
    rig.sup.set_status(None);
    rig.landed(VERSION, true, false);
    rig.launchable();
    rig.write("streamloop.exe.old", b"older exe");

    // Act
    let app = rig.start().await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!(code, 75, "START.bat starts the old version again");
    assert_eq!(std::fs::read(rig.layout().exe).unwrap(), b"older exe");
    assert!(rig.detach_calls().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hand_over_leaves_the_supervisor_running() {
    // Arrange
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("restart".into());
    rig.runner.push(Ok(RunOutput::ok("")));

    // Act
    let app = rig.start().await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!(code, 0);
    assert_eq!(rig.detach_calls().len(), 1);
    assert_eq!(rig.supervisor_shutdowns(), 0, "no /shutdown reaches the supervisor");
    assert_eq!(rig.spawns(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_over_that_fails_keeps_the_control_process_up_and_says_why() {
    // Arrange: a detach that could not start the keeper
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("first".into());
    rig.runner.push(Ok(detach_failed("streamloop detach: The system cannot find the path specified. (os error 3)\r\n")));
    let app = rig.start().await;
    rig.wait_until("the hand-over is tried", || !rig.detach_calls().is_empty()).await;

    // Act
    let status = reqwest::get(rig.url("/api/status")).await.unwrap().status();
    let exited = tokio::time::timeout(Duration::from_secs(1), app.wait()).await;

    // Assert
    assert_eq!(status, 200);
    assert!(exited.is_err(), "the control process stays up under START.bat");
    let line = "Could not move off START.bat: The system cannot find the path specified. (os error 3). StreamLoop keeps running and tries again in 10 minutes.";
    assert!(captured_logs().text().contains(line));
}

/// The rig's runner, with each `detach` held until `release`.
struct HeldDetach {
    inner: Arc<FakeRunner>,
    arrived: AtomicBool,
    go: Semaphore,
}

impl HeldDetach {
    fn new(inner: Arc<FakeRunner>) -> Arc<HeldDetach> {
        Arc::new(HeldDetach { inner, arrived: AtomicBool::new(false), go: Semaphore::new(0) })
    }

    fn arrived(&self) -> bool {
        self.arrived.load(Ordering::SeqCst)
    }

    fn release(&self) {
        self.go.add_permits(1);
    }
}

#[async_trait]
impl Runner for HeldDetach {
    async fn run(&self, spec: RunSpec) -> Result<RunOutput, RunError> {
        if spec.args.first().is_some_and(|a| a == "detach") {
            self.arrived.store(true, Ordering::SeqCst);
            self.go.acquire().await.unwrap().forget();
        }
        self.inner.run(spec).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quit_while_the_hand_over_runs_is_refused_and_stops_nothing() {
    // Arrange: a START.bat started by hand, whose detach is still running when the Quit comes
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("first".into());
    rig.sup.stop_answering_on_shutdown();
    rig.runner.push(Ok(RunOutput::ok("")));
    let held = HeldDetach::new(rig.runner.clone());
    let mut wiring = rig.wiring();
    wiring.runner = held.clone();
    let app = App::start(wiring).await.unwrap_or_else(|code| panic!("the control process did not start: exit {code}"));
    rig.wait_until("the detach runs", || held.arrived()).await;

    // Act
    let quit = rig.post("/api/quit", json!({})).await;
    let status = quit.status();
    let body = json_of(quit).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    held.release();
    let code = exit_code(app).await;

    // Assert
    assert_eq!(status, 409);
    assert_eq!(body["error"], "StreamLoop is finishing a move. Try again in a moment.");
    assert_eq!(code, 0, "the hand-over's exit");
    assert_eq!(rig.supervisor_shutdowns(), 0, "the supervisor streams on under the keeper");
    assert!(!rig.timeline_on_disk().iter().any(|l| l == QUIT_LINE));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_start_bat_an_update_is_neither_staged_nor_landed() {
    // Arrange: an install under START.bat whose hand-over failed, offered a release with a new ffmpeg, and that
    // release already in `_update\` as a staging leaves it
    let mut rig = Rig::new("PLrealplaylist001");
    rig.patch_config(json!({ "autoUpdateCheck": true }));
    rig.vars.start = Some("restart".into());
    rig.runner.push(Ok(detach_failed("")));
    let ffmpeg = PartSpec::new("ffmpeg/ffmpeg.exe", b"new ffmpeg");
    rig.offer_new_version_with(std::slice::from_ref(&ffmpeg));
    rig.write("streamloop.exe", b"old exe");
    rig.write("_update/streamloop.exe", NEW_EXE.as_bytes());
    rig.write("_update/parts/ffmpeg/ffmpeg.exe", &ffmpeg.bytes);
    rig.write("_update/manifest.json", &support::release::manifest_bytes(NEW_VERSION, NEW_EXE.as_bytes(), "http://127.0.0.1:9", std::slice::from_ref(&ffmpeg)));
    let staged = json!({ "version": NEW_VERSION, "parts": ["ffmpeg/ffmpeg.exe"], "bytes": NEW_EXE.len() + ffmpeg.bytes.len() });
    rig.write("_update/staged.json", staged.to_string().as_bytes());
    let app = rig.start().await;
    rig.wait_until("the hand-over is tried", || !rig.detach_calls().is_empty()).await;

    // Act: a check, then a Stop that would land a staged update within two polls, then Update Now
    let checked = json_of(rig.post("/api/update/check", json!({})).await).await;
    rig.post("/api/stream/stop", json!({})).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let applied = rig.post("/api/update/apply", json!({})).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let update = rig.get("/api/update/status").await;

    // Assert
    assert_eq!(checked["updateAvailable"], true);
    let downloads: Vec<String> = rig.updater_http.requests().into_iter().map(|r| r.url).filter(|u| u.contains("part-") || u.ends_with(".exe")).collect();
    assert!(downloads.is_empty(), "{downloads:?}");
    assert_eq!(applied.status(), 200);
    assert_eq!(update["progress"]["reason"], "StreamLoop is finishing a move and installs updates in a moment.");
    assert!(!rig.landed_anything());
    assert_eq!(std::fs::read(rig.layout().part("ffmpeg/ffmpeg.exe")).unwrap(), b"part");
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_the_keeper_an_update_is_staged_with_its_parts_and_lands() {
    // Arrange: the same install and release, run by the keeper
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("restart".into());
    rig.vars.keeper = true;
    rig.offer_new_version_with(&[PartSpec::new("ffmpeg/ffmpeg.exe", b"new ffmpeg")]);
    rig.runner.push(Ok(RunOutput::ok(&format!("{NEW_VERSION}\r\n"))));
    rig.launchable();
    let app = rig.start().await;

    // Act
    rig.post("/api/update/check", json!({})).await;
    rig.wait_until("the update is staged", || rig.layout().staged_record.exists()).await;
    let part_staged = rig.layout().staged_part("ffmpeg/ffmpeg.exe").exists();
    rig.sup.set_status(None);
    let applied = rig.post("/api/update/apply", json!({})).await;
    let code = exit_code(app).await;

    // Assert
    assert!(part_staged);
    assert_eq!(applied.status(), 200);
    assert_eq!(code, 75);
    assert_eq!(std::fs::read(rig.layout().exe).unwrap(), NEW_EXE.as_bytes());
    assert_eq!(std::fs::read(rig.layout().part("ffmpeg/ffmpeg.exe")).unwrap(), b"new ffmpeg");
    assert!(rig.detach_calls().is_empty(), "a control process under the keeper hands over nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_bat_and_readme_are_removed_under_the_keeper_when_no_cmd_runs_them() {
    // Arrange
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("first".into());
    rig.vars.keeper = true;
    rig.write("START.bat", b"@echo off\r\n");
    rig.write("README.txt", b"read me");

    // Act
    let app = rig.start().await;

    // Assert
    assert!(!rig.layout().start_bat.exists());
    assert!(!rig.layout().readme.exists());
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn they_stay_while_a_cmd_runs_start_bat() {
    // Arrange: a START.bat window started by hand and still open
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("first".into());
    rig.vars.keeper = true;
    rig.start_bat_runs.store(true, Ordering::SeqCst);
    rig.write("START.bat", b"@echo off\r\n");
    rig.write("README.txt", b"read me");

    // Act
    let app = rig.start().await;

    // Assert
    assert!(rig.layout().start_bat.exists());
    assert!(rig.layout().readme.exists());
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn they_stay_under_start_bat_itself() {
    // Arrange: the START.bat that runs this control process, which hands over
    let mut rig = Rig::new("PLrealplaylist001");
    rig.vars.start = Some("first".into());
    rig.runner.push(Ok(RunOutput::ok("")));
    rig.write("START.bat", b"@echo off\r\n");
    rig.write("README.txt", b"read me");

    // Act
    let app = rig.start().await;
    let code = exit_code(app).await;

    // Assert
    assert_eq!(code, 0);
    assert!(rig.layout().start_bat.exists());
    assert!(rig.layout().readme.exists());
}
