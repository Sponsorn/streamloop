//! The UI tests' window on a `FakeApi`: opening the app, reading what a window painted, and canned answers.

use std::{
    cell::RefCell,
    fs, io,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use gpui::{AnyWindowHandle, AppContext, ElementId, Entity, TestAppContext, VisualTestContext};
use gpui_kit::{base::test_support::texts, component::Root, test::TestWindowExt};
use serde_json::{Value, json};

use crate::{
    Shell,
    api::{client::Client, fake::FakeApi},
    app::AppView,
    follow::Spawn,
    start::StartedKeeper,
    tray::{TrayColour, TrayFeed, TrayOutput},
};

/// A shell on `fake` without a root, so the window state stays in memory and the app never follows an update,
/// and without a tray icon. Its starts all fail, so no test starts a process.
pub fn shell(fake: Arc<FakeApi>) -> Shell {
    Shell {
        client: Client(fake),
        root: None,
        state_path: None,
        tray: TrayFeed::default(),
        port: None,
        followed: None,
        version: streamloop_common::version::VERSION,
        spawn: Rc::new(NoStart),
    }
}

struct NoStart;

impl Spawn for NoStart {
    fn spawn(&self, _exe: &Path, _args: &[String]) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// `shell` with its window state in `path`.
pub fn saving_to(fake: Arc<FakeApi>, path: &Path) -> Shell {
    Shell {
        state_path: Some(path.to_path_buf()),
        ..shell(fake)
    }
}

/// A folder of this test process alone for `window.json`, removed when the test ends.
pub struct StateDir(PathBuf);

impl StateDir {
    pub fn new(name: &str) -> StateDir {
        let dir = std::env::temp_dir().join(format!("sl-ui-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        StateDir(dir)
    }

    pub fn file(&self) -> PathBuf {
        self.0.join("window.json")
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// What the tray icon was asked, in order. `dropped` once the app let go of it.
#[derive(Default, Debug)]
pub struct TrayLog {
    pub shown: Vec<(TrayColour, String)>,
    pub notes: Vec<(String, String)>,
    pub dropped: bool,
}

impl TrayLog {
    /// The colour and tooltip the icon shows now.
    pub fn now(&self) -> (TrayColour, &str) {
        let (colour, tooltip) = self.shown.last().expect("the tray showed something");
        (*colour, tooltip.as_str())
    }
}

struct RecordingTray(Rc<RefCell<TrayLog>>);

impl TrayOutput for RecordingTray {
    fn show(&mut self, colour: TrayColour, tooltip: &str) {
        self.0
            .borrow_mut()
            .shown
            .push((colour, tooltip.to_string()));
    }

    fn notify(&self, title: &str, text: &str) {
        self.0
            .borrow_mut()
            .notes
            .push((title.to_string(), text.to_string()));
    }
}

impl Drop for RecordingTray {
    fn drop(&mut self) {
        self.0.borrow_mut().dropped = true;
    }
}

/// Gives `shell` a tray icon that records what it is asked.
pub fn record_tray(shell: &Shell) -> Rc<RefCell<TrayLog>> {
    let log = Rc::new(RefCell::new(TrayLog::default()));
    shell.tray.attach(Box::new(RecordingTray(log.clone())));
    log
}

/// Opens the app window on `fake` and runs until it waits for a timer.
/// Drive it with `cx.update_window` and `TestWindowExt`; move time with `cx.executor().advance_clock`.
pub fn open_app(cx: &mut TestAppContext, fake: Arc<FakeApi>) -> (Entity<AppView>, AnyWindowHandle) {
    open_shell(cx, &shell(fake), None)
}

/// `open_app` for an app that started the keeper in `root` `ago` before its window opened, as `run` opens it.
pub fn open_app_started(
    cx: &mut TestAppContext,
    fake: Arc<FakeApi>,
    root: PathBuf,
    ago: Duration,
) -> (Entity<AppView>, AnyWindowHandle) {
    open_shell(cx, &shell(fake), Some((root, ago)))
}

/// `open_app` on `shell`, through `open_main_window` as `run` opens the window.
pub fn open_shell(
    cx: &mut TestAppContext,
    shell: &Shell,
    started_keeper: Option<(PathBuf, Duration)>,
) -> (Entity<AppView>, AnyWindowHandle) {
    // Init gets its own update: in the window's update, its effects draw the new window a second time.
    cx.update(gpui_kit::init);
    cx.update(crate::theme::init);
    let now = cx.update(|cx| crate::app::now_ms(cx));
    let started_keeper = started_keeper.map(|(root, ago)| StartedKeeper {
        root,
        at_ms: now - ago.as_millis() as i64,
    });
    cx.update(|cx| crate::set_started_keeper(cx, started_keeper));
    let window = cx.update(|cx| crate::open_main_window(cx, shell));
    cx.run_until_parked();
    (app_view(cx, window), window)
}

/// The app's view inside `window`.
pub fn app_view(cx: &mut TestAppContext, window: AnyWindowHandle) -> Entity<AppView> {
    cx.update(|cx| {
        let root = window.downcast::<Root>().expect("the window holds a Root");
        let view = root.read(cx).expect("the window is open").view().clone();
        view.downcast::<AppView>().ok().expect("the Root holds the app")
    })
}

/// The window's close button: runs the close callback the window registered, as Windows' WM_CLOSE does.
pub fn close(cx: &mut TestAppContext, window: AnyWindowHandle) {
    let mut visual = VisualTestContext::from_window(window, cx);
    // `simulate_close` hands the callback back to the window after it ran, which panics with "window not
    // found" once the callback has removed the window. Only that panic is contained.
    if let Err(panic) = catch_unwind(AssertUnwindSafe(|| visual.simulate_close())) {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        if !message.contains("window not found") {
            resume_unwind(panic);
        }
    }
    cx.run_until_parked();
}

/// Scrolls the dashboard's page so `id` sits in its middle, with the wheel over the first of `landmarks` the page
/// shows: the window draws only part of a tab. A control in the save bar is in view already.
pub fn reveal_in_page(
    window: &mut gpui::Window,
    cx: &mut gpui::App,
    id: &ElementId,
    landmarks: impl IntoIterator<Item = ElementId>,
) {
    window.render_frame(cx);
    let target = window.find(id.clone());
    if target.path().contains(&ElementId::from("save-bar")) {
        return;
    }
    let page = window.find("dashboard-scrollbar").bounds();
    let in_page = |y: gpui::Pixels| y > page.top() && y < page.bottom();
    let dy = page.center().y - target.bounds().center().y;
    let on_screen = landmarks
        .into_iter()
        .find(|c| {
            window
                .try_find(c.clone())
                .is_some_and(|e| in_page(e.bounds().center().y))
        })
        .expect("a control on screen");
    window.scroll(
        on_screen,
        gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), dy)),
        cx,
    );
    window.render_frame(cx);
    let y = window.find(id.clone()).bounds().center().y;
    assert!(in_page(y), "{id:?} on screen after the scroll");
}

/// Draws a frame and returns the text it painted inside the window, in paint order.
pub fn painted(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<String> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        texts(window)
            .into_iter()
            .filter(|t| t.visible())
            .map(|t| t.text().to_string())
            .collect()
    })
    .expect("the window is open")
}

pub fn shows(cx: &mut TestAppContext, window: AnyWindowHandle, text: &str) -> bool {
    painted(cx, window).iter().any(|t| t == text)
}

/// Presses each of `keys` in turn, with a frame drawn before each.
pub fn press(cx: &mut TestAppContext, window: AnyWindowHandle, keys: &[&str]) {
    for key in keys {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.press(key, cx);
        })
        .expect("the window is open");
        cx.run_until_parked();
    }
}

/// The one of `ids` that has the keyboard focus.
pub fn focused_of(cx: &mut TestAppContext, window: AnyWindowHandle, ids: &[&'static str]) -> Option<&'static str> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        ids.iter()
            .copied()
            .find(|id| window.try_find(*id).is_some_and(|e| e.focused() == Some(true)))
    })
    .expect("the window is open")
}

/// The confirm dialog's title and its detail, empty without one; `None` while no dialog shows.
pub fn asked(cx: &mut TestAppContext) -> Option<(String, String)> {
    let window = cx.windows()[0];
    let text_in = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            texts(window)
                .into_iter()
                .filter(|t| t.visible() && t.path().contains(&ElementId::from(id)))
                .map(|t| t.text().to_string())
                .next()
        })
        .expect("the window is open")
    };
    let title = text_in(cx, "confirm-title")?;
    Some((title, text_in(cx, "confirm-detail").unwrap_or_default()))
}

/// Clicks the confirm dialog's button that reads `label`.
pub fn answer_confirm(cx: &mut TestAppContext, label: &str) {
    let window = cx.windows()[0];
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let id = ["confirm-ok", "confirm-cancel"]
            .into_iter()
            .find(|id| window.try_find(*id).is_some_and(|b| b.label() == Some(label)))
            .unwrap_or_else(|| panic!("no dialog with a {label} button"));
        window.click(id, cx);
    })
    .expect("the window is open");
    cx.run_until_parked();
}

/// The banners' own texts from the top: the Twitch sign-in's, then the update banner's and its Node notice,
/// without the buttons' labels; empty while no banner shows.
pub fn banner_texts(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<String> {
    let (banners, buttons) = (
        [
            ElementId::from("twitch-lapse-banner"),
            ElementId::from("update-banner"),
        ],
        [ElementId::from("update-btn"), ElementId::from("update-later")],
    );
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        texts(window)
            .into_iter()
            .filter(|t| {
                t.visible()
                    && banners.iter().any(|banner| t.path().contains(banner))
                    && !buttons.iter().any(|button| t.path().contains(button))
            })
            .map(|t| t.text().to_string())
            .collect()
    })
    .expect("the window is open")
}

/// The top banner's text; `None` while no banner shows.
pub fn banner_text(cx: &mut TestAppContext, window: AnyWindowHandle) -> Option<String> {
    banner_texts(cx, window).into_iter().next()
}

pub fn count(fake: &FakeApi, method: &str, path: &str) -> usize {
    fake.requests()
        .iter()
        .filter(|r| r.method == method && r.path == path)
        .count()
}

/// Scripts the dashboard's poll: a live stream, three events, no update.
pub fn answer_polls(fake: &FakeApi) {
    fake.reply("GET", "/api/status", Ok(status_json("live", false)));
    fake.reply("GET", "/api/events", Ok(events_json(3)));
    fake.reply("GET", "/api/update/status", Ok(update_json("idle")));
}

/// `GET /api/status` with the stream in `state`; the supervisor is gone when it is `stopped`.
pub fn status_json(state: &str, first_run: bool) -> Value {
    let supervisor = (state != "stopped").then(|| {
        json!({
            "playing": {
                "index": 2, "playlistId": "PLmain", "id": "vid-three", "title": "Third video",
                "source": "file", "position": 61.0, "duration": 3600.0
            },
            "encoder": { "alive": true, "speed": 1.0, "restarts": 0 },
            "youtube": { "breaker": "closed", "retryAt": null, "cookieProblem": null },
            "playlistCount": 10
        })
    });
    json!({
        "stream": { "state": state, "reason": null },
        "supervisor": supervisor,
        "launcher": if state == "stopped" { "stopped" } else { "running" },
        "twitch": { "enabled": false, "signIn": sign_in_json("signed-out", None) },
        "firstRun": first_run,
        "uptimeMs": 65_000
    })
}

/// `GET /api/twitch/auth` in `state`, signed in as `login`. `waiting` has the code `RDZRQQPW` out, and only
/// `signed-in` has seen the channel live.
pub fn sign_in_json(state: &str, login: Option<&str>) -> Value {
    let waiting = state == "waiting";
    json!({
        "state": state,
        "login": login,
        "channel": null,
        "userCode": waiting.then_some("RDZRQQPW"),
        "verificationUri": waiting.then_some("https://www.twitch.tv/activate?public=true&device-code=RDZRQQPW"),
        "expiresAt": waiting.then_some(1_764_680_400_000u64),
        "seenLive": state == "signed-in",
        "error": null
    })
}

/// `GET /api/config` as Node masks it: secrets as `********`, the key only as `streamKeySet`.
pub fn config_json() -> Value {
    json!({
        "playlists": [{ "id": "PLmain", "name": "Main" }, { "id": "PLsecond", "name": "Second" }],
        "port": 7654,
        "discord": {
            "webhookUrl": "********", "botName": "", "avatarUrl": "", "rolePing": "",
            "events": {
                "error": true, "skip": true, "recovery": true, "critical": true, "resume": true,
                "streamDrop": true, "streamRestart": true, "outputFrozen": true,
                "twitchMismatch": true, "twitchRestart": true
            },
            "templates": {}
        },
        "supervisor": {
            "ingestUrl": "rtmp://live.twitch.tv/app", "encoder": "h264_nvenc", "cacheBudgetMb": 300,
            "readAheadSeconds": 20, "playerClient": "mweb,web_embedded", "overlay": true,
            "freezeSeconds": 20, "silenceSeconds": 30, "streamKeySet": true
        },
        "autoUpdateCheck": true,
        "updateCheckIntervalMs": 21_600_000,
        "autoUpdateYtdlp": true,
        "autoStartStream": true,
        "twitchClientId": "",
        "twitchClientSecret": "",
        "twitchChannel": "",
        "twitchLivenessEnabled": false,
        "twitchPollIntervalMs": 60_000,
        "ytdlCookiesFromBrowser": ""
    })
}

/// A setup check report: NVENC works, 4096 MB recommended, ffmpeg found and Deno missing (listed found first).
pub fn setup_report_json() -> Value {
    json!({
        "at": "2026-11-08T12:34:00.000Z",
        "encoder": { "chosen": "h264_nvenc", "tried": ["h264_nvenc"], "software": false, "works": true },
        "cache": { "freeMb": 120_000, "recommendedMb": 4096, "warning": null },
        "dependencies": [
            { "name": "ffmpeg", "ok": true, "path": r"C:\StreamLoop3\streamloop\ffmpeg\ffmpeg.exe" },
            { "name": "Deno", "ok": false, "path": r"C:\StreamLoop3\streamloop\yt-dlp\deno.exe" }
        ]
    })
}

/// `POST /api/config`'s answer after a reload that worked.
pub fn saved_json(restart_required: bool) -> Value {
    json!({
        "ok": true, "config": config_json(), "restartRequired": restart_required,
        "reloadError": null, "reloadErrorCode": null
    })
}

/// `GET /api/events`, oldest first, one second apart: "Event 1" to "Event n".
pub fn events_json(n: usize) -> Value {
    let events: Vec<Value> = (1..=n)
        .map(|i| json!({ "timestamp": format!("2026-11-08T12:{:02}:{:02}.000Z", i / 60, i % 60), "message": format!("Event {i}") }))
        .collect();
    Value::Array(events)
}

/// `GET /api/update/status`; any `status` but `idle` has 3.0.6 waiting, and `error` carries its message.
pub fn update_json(status: &str) -> Value {
    let available = status != "idle";
    json!({
        "currentVersion": "3.0.5",
        "latestVersion": if available { "3.0.6" } else { "3.0.5" },
        "updateAvailable": available,
        "status": status,
        "error": if status == "error" { Some("Checksum mismatch") } else { None },
        "isDevMode": false,
        "notice": null
    })
}

/// `GET /api/update/status` with 3.0.6 waiting, also in `idle`, the state after a check found it.
pub fn offered_json(status: &str) -> Value {
    let mut update = update_json(status);
    update["updateAvailable"] = json!(true);
    update["latestVersion"] = json!("3.0.6");
    update
}

/// Node's 409 for a change while an update runs (api.ts `UPDATE_RUNNING`).
pub const UPDATE_RUNNING: &str = "An update is running. Try again when it is done.";

/// `update-state.json` for the full update from 3.0.5 to 3.0.6 of Node and ffmpeg, at `step` with
/// `result`; the step started `ago_s` seconds before the test clock's now.
pub fn progress_json(cx: &mut TestAppContext, step: &str, result: &str, ago_s: f64) -> Value {
    let now = cx.update(|cx| crate::app::now_ms(cx));
    let at = chrono::DateTime::from_timestamp_millis(now - (ago_s * 1000.0) as i64)
        .expect("a time in range")
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    json!({
        "from": "3.0.5", "to": "3.0.6", "parts": ["node", "ffmpeg"], "folders": ["node", "ffmpeg"],
        "step": step, "result": result, "reason": null, "startedAt": at, "stepStartedAt": at,
        "baseline": null
    })
}

/// `GET /api/update/status` with the full update of Node and ffmpeg to 3.0.6 on offer in `status`,
/// `progress` as Node reads it from `update-state.json` and an empty swap log.
pub fn full_offer_json(status: &str, progress: Value) -> Value {
    let mut update = offered_json(status);
    update["kind"] = json!("full");
    update["parts"] = json!(["node", "ffmpeg"]);
    update["sameVersion"] = json!(false);
    update["downloadPercent"] = Value::Null;
    update["progress"] = progress;
    update["swapLog"] = json!([]);
    update
}
