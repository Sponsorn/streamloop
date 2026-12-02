//! The device-code sign-in, against fake Twitch endpoints and a clock moved by hand.

mod support;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{json, Value};
use streamloop_common::config::{self, Config};
use streamloop_control::clock::TestClock;
use streamloop_control::discord::{EmbedField, Level, Notifier};
use streamloop_control::events::{Alert, AlertLevel, DiscordKind};
use streamloop_control::http::{FakeHttp, Http, HttpError, HttpRequest, HttpResponse};
use streamloop_control::twitch_auth::{AuthDeps, SignInState, TwitchAuth, CLIENT_ID, ID_URL};
use streamloop_control::twitch_auth_store::{self as store, AuthFile, StoredSignIn};
use support::captured_logs;
use tempfile::TempDir;

const START: Duration = Duration::from_secs(1_792_929_600);
const START_MS: u64 = 1_792_929_600_000;
const DEVICE: &str = "/oauth2/device";
const TOKEN: &str = "/oauth2/token";
const VALIDATE: &str = "/oauth2/validate";
const REVOKE: &str = "/oauth2/revoke";

type Answer = Result<HttpResponse, HttpError>;

/// Queued answers for one endpoint. The last one repeats; with none queued the endpoint does not answer.
#[derive(Clone, Default)]
struct Answers(Arc<Mutex<VecDeque<Answer>>>);

impl Answers {
    fn set(&self, answers: Vec<Answer>) {
        *self.0.lock().unwrap() = answers.into();
    }

    fn next(&self) -> Answer {
        let mut queue = self.0.lock().unwrap();
        if queue.len() > 1 {
            return queue.pop_front().unwrap();
        }
        queue.front().cloned().unwrap_or_else(|| Err(HttpError::connect("ECONNREFUSED", "connection refused")))
    }
}

fn reply(status: u16, body: Value) -> Answer {
    Ok(HttpResponse::new(status, body.to_string()))
}

fn code(device_code: &str, user_code: &str) -> Answer {
    reply(
        200,
        json!({
            "device_code": device_code, "expires_in": 1800, "interval": 5, "user_code": user_code,
            "verification_uri": format!("https://www.twitch.tv/activate?device-code={user_code}"),
        }),
    )
}

fn not_yet(message: &str) -> Answer {
    reply(400, json!({ "status": 400, "message": message }))
}

fn tokens(access: &str, refresh: &str) -> Answer {
    reply(200, json!({ "access_token": access, "refresh_token": refresh, "expires_in": 14400, "scope": [], "token_type": "bearer" }))
}

fn account(login: &str, user_id: &str) -> Answer {
    reply(200, json!({ "client_id": CLIENT_ID, "login": login, "user_id": user_id, "scopes": [], "expires_in": 14400 }))
}

fn config_with(overrides: Value) -> Config {
    let mut root = json!({ "playlists": [{ "id": "PL123" }], "twitchChannel": "" });
    for (k, v) in overrides.as_object().unwrap() {
        root[k] = v.clone();
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, root.to_string()).unwrap();
    config::read(&path).unwrap()
}

fn stored(login: &str) -> StoredSignIn {
    StoredSignIn {
        login: login.into(),
        user_id: "7".into(),
        refresh_token_protected: "sealed:OLD".into(),
        seen_live: true,
        not_seen_warned: false,
        lapsed: false,
        saved_at: "2026-12-01T10:00:00.000Z".into(),
    }
}

fn body(req: &HttpRequest) -> String {
    String::from_utf8(req.body.clone().unwrap_or_default()).unwrap()
}

fn header<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn refused() -> Answer {
    reply(400, json!({ "status": 400, "message": "Invalid refresh token" }))
}

/// The lapse alert as Discord gets it.
fn warning(text: &str) -> Alert {
    Alert { kind: DiscordKind::Critical, vars: vec![("message".into(), Value::String(text.into()))], level: AlertLevel::Warn }
}

const FORM: &str = "application/x-www-form-urlencoded;charset=UTF-8";
const CONNECTED: &str = "Connected to Twitch as mychannel.";
const LAPSED: &str =
    "The Twitch sign-in for mychannel ended, so StreamLoop can't see whether the channel is live. Open StreamLoop, go to Settings and press Connect Twitch.";
const LAPSED_OWN_APP: &str =
    "The Twitch sign-in for mychannel ended. The live check runs on your own Twitch app until you press Connect Twitch in Settings.";
const NOT_FINISHED: &str = "The sign-in did not finish on Twitch. Press Connect Twitch to get a new code.";

/// Keeps every alert sent through `notify_event`, across restarts.
#[derive(Clone, Default)]
struct Alerts(Arc<Mutex<Vec<Alert>>>);

#[async_trait]
impl Notifier for Alerts {
    async fn notify_critical(&self, _message: &str) {}
    async fn notify_event(&self, alert: Alert) {
        self.0.lock().unwrap().push(alert);
    }
    async fn notify_twitch_mismatch(&self, _channel: &str) {}
    async fn notify_twitch_restart(&self, _channel: &str) {}
    async fn send(&self, _content: &str, _level: Level, _fields: Option<Vec<EmbedField>>) {}
    async fn flush(&self) {}
}

/// `FakeHttp` that can hold the requests to one endpoint for a while, so a test can act while one is out. A held
/// request reaches `FakeHttp`, and its record, only when the hold ends.
struct Held {
    http: Arc<FakeHttp>,
    hold: Mutex<Option<(String, Duration)>>,
}

#[async_trait]
impl Http for Held {
    async fn send(&self, req: HttpRequest) -> Answer {
        let hold = self.hold.lock().unwrap().clone().filter(|(url, _)| req.url.starts_with(url.as_str()));
        if let Some((_, delay)) = hold {
            tokio::time::sleep(delay).await;
        }
        self.http.send(req).await
    }

    async fn download(&self, url: &str, dest: &Path) -> Result<u64, HttpError> {
        self.http.download(url, dest).await
    }
}

struct Rig {
    auth: Arc<TwitchAuth>,
    make_deps: Box<dyn Fn() -> AuthDeps>,
    http: Arc<FakeHttp>,
    held: Arc<Held>,
    clock: Arc<TestClock>,
    file: PathBuf,
    patches: Arc<Mutex<Vec<Value>>>,
    failing_saves: Arc<Mutex<Option<String>>>,
    timeline: Arc<Mutex<Vec<String>>>,
    alerts: Alerts,
    device: Answers,
    tokens: Answers,
    validate: Answers,
    _dir: TempDir,
}

impl Rig {
    /// `config` overrides the rig's config (no channel, no pasted credentials); `sign_in` is written to the file first.
    fn new(config: Value, sign_in: Option<StoredSignIn>) -> Rig {
        captured_logs();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data").join("twitch-auth.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        if let Some(sign_in) = sign_in {
            store::save(&file, &AuthFile { channel: Some(sign_in), ..AuthFile::default() }).unwrap();
        }
        let http = Arc::new(FakeHttp::new());
        let (device, tokens, validate) = (Answers::default(), Answers::default(), Answers::default());
        device.set(vec![code("D", "RDZRQQPW")]);
        for (path, answers) in [(DEVICE, &device), (TOKEN, &tokens), (VALIDATE, &validate)] {
            let answers = answers.clone();
            http.route(&format!("{ID_URL}{path}"), move |_| answers.next());
        }
        http.respond(&format!("{ID_URL}{REVOKE}"), 200, "");
        let held = Arc::new(Held { http: http.clone(), hold: Mutex::new(None) });
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + START));
        let config = Arc::new(Mutex::new(config_with(config)));
        let patches = Arc::new(Mutex::new(Vec::new()));
        let failing_saves = Arc::new(Mutex::new(None::<String>));
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let alerts = Alerts::default();
        let make_deps = {
            let (held, clock, file) = (held.clone(), clock.clone(), file.clone());
            let (config, patches, failing_saves, timeline) = (config.clone(), patches.clone(), failing_saves.clone(), timeline.clone());
            let alerts = alerts.clone();
            Box::new(move || {
                let notifier: Arc<dyn Notifier> = Arc::new(alerts.clone());
                let (read, written, patches, failing_saves, timeline) =
                    (config.clone(), config.clone(), patches.clone(), failing_saves.clone(), timeline.clone());
                AuthDeps {
                    http: held.clone(),
                    clock: clock.clone(),
                    file: file.clone(),
                    protect: Arc::new(|s: &str| Ok(format!("sealed:{s}"))),
                    unprotect: Arc::new(|s: &str| s.strip_prefix("sealed:").map(str::to_string).ok_or_else(|| "not sealed".to_string())),
                    config: Arc::new(move || read.lock().unwrap().clone()),
                    save_config: Arc::new(move |patch: Value| {
                        if let Some(why) = failing_saves.lock().unwrap().clone() {
                            return Err(why);
                        }
                        let mut config = written.lock().unwrap();
                        if let Some(channel) = patch.get("twitchChannel").and_then(Value::as_str) {
                            config.twitch_channel = channel.to_string();
                        }
                        if let Some(on) = patch.get("twitchLivenessEnabled").and_then(Value::as_bool) {
                            config.twitch_liveness_enabled = on;
                        }
                        patches.lock().unwrap().push(patch);
                        Ok(())
                    }),
                    notifier: Arc::new(move || notifier.clone()),
                    add_event: Arc::new(move |m: &str| timeline.lock().unwrap().push(m.to_string())),
                }
            }) as Box<dyn Fn() -> AuthDeps>
        };
        let auth = TwitchAuth::new(make_deps());
        Rig { auth, make_deps, http, held, clock, file, patches, failing_saves, timeline, alerts, device, tokens, validate, _dir: dir }
    }

    /// A new `TwitchAuth` on the same file and fakes, as the next start of the control process builds it.
    fn restart(&self) -> Arc<TwitchAuth> {
        TwitchAuth::new((self.make_deps)())
    }

    /// Twitch answers the first poll with "pending" and the next with tokens for `login`.
    fn approve_as(&self, login: &str) {
        self.tokens.set(vec![not_yet("authorization_pending"), tokens("A", "R")]);
        self.validate.set(vec![account(login, "42")]);
    }

    async fn sign_in_as(&self, login: &str) {
        self.approve_as(login);
        self.auth.connect().await.unwrap();
        self.pass(10).await;
        assert_eq!(self.auth.view().state, SignInState::SignedIn);
    }

    /// Moves tokio's paused time and the test clock together, a second at a time.
    async fn pass(&self, secs: u64) {
        for _ in 0..secs {
            settle().await;
            self.clock.advance(Duration::from_secs(1));
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        settle().await;
    }

    fn requests_to(&self, path: &str) -> Vec<HttpRequest> {
        self.http.requests().into_iter().filter(|r| r.url.starts_with(&format!("{ID_URL}{path}"))).collect()
    }

    fn stored(&self) -> Option<StoredSignIn> {
        store::load(&self.file).channel
    }

    fn patches(&self) -> Vec<Value> {
        self.patches.lock().unwrap().clone()
    }

    fn timeline(&self) -> Vec<String> {
        self.timeline.lock().unwrap().clone()
    }

    fn alerts(&self) -> Vec<Alert> {
        self.alerts.0.lock().unwrap().clone()
    }

    /// Requests to `path` wait `secs` of tokio's time before they reach the fake.
    fn hold(&self, path: &str, secs: u64) {
        *self.held.hold.lock().unwrap() = Some((format!("{ID_URL}{path}"), Duration::from_secs(secs)));
    }
}

/// Lets spawned tasks run up to their next timer.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn connect_shows_the_code_twitch_gave() {
    // Arrange
    let r = Rig::new(json!({}), None);

    // Act
    let view = r.auth.connect().await.unwrap();

    // Assert
    assert_eq!(view.state, SignInState::Waiting);
    assert_eq!(view.user_code.as_deref(), Some("RDZRQQPW"));
    assert_eq!(view.verification_uri.as_deref(), Some("https://www.twitch.tv/activate?device-code=RDZRQQPW"));
    assert_eq!(view.expires_at, Some(START_MS + 1_800_000));
    let asked = r.requests_to(DEVICE);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].method, "POST");
    assert_eq!(header(&asked[0], "content-type"), Some(FORM));
    assert_eq!(body(&asked[0]), "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&scopes=");
}

#[tokio::test(start_paused = true)]
async fn connect_fails_when_twitch_does_not_answer() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    let silent = r.auth.view();

    // Act
    r.device.set(vec![]);
    let no_answer = r.auth.connect().await;
    r.device.set(vec![reply(500, json!({ "status": 500, "message": "Internal Server Error" }))]);
    let server_error = r.auth.connect().await;

    // Assert
    assert_eq!(no_answer, Err("Twitch did not answer. Try again.".to_string()));
    assert_eq!(server_error, Err("Twitch did not answer. Try again.".to_string()));
    assert_eq!(r.auth.view(), silent);
    assert_eq!(r.auth.view().state, SignInState::SignedIn);
}

#[tokio::test(start_paused = true)]
async fn approval_signs_in_and_sets_the_channel() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.approve_as("mychannel");

    // Act
    r.auth.connect().await.unwrap();
    r.pass(10).await;

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedIn);
    assert_eq!(view.login.as_deref(), Some("mychannel"));
    assert_eq!(view.user_code, None);
    let saved = r.stored().unwrap();
    assert_eq!(saved.login, "mychannel");
    assert_eq!(saved.user_id, "42");
    assert_eq!(saved.refresh_token_protected, "sealed:R");
    assert!(!saved.seen_live && !saved.lapsed);
    assert_eq!(r.patches(), vec![json!({ "twitchChannel": "mychannel", "twitchLivenessEnabled": true })]);
    assert!(r.timeline().contains(&CONNECTED.to_string()));
    let polls = r.requests_to(TOKEN);
    assert_eq!(polls.len(), 2);
    assert_eq!(header(&polls[0], "content-type"), Some(FORM));
    assert_eq!(
        body(&polls[0]),
        "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&scopes=&device_code=D&grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"
    );
    let checks = r.requests_to(VALIDATE);
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].method, "GET");
    assert_eq!(header(&checks[0], "Authorization"), Some("OAuth A"));
    assert!(r.http.requests().iter().all(|q| q.timeout == Some(Duration::from_secs(10))));
}

#[tokio::test(start_paused = true)]
async fn the_poll_waits_for_twitch_s_interval() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![not_yet("authorization_pending")]);
    r.auth.connect().await.unwrap();

    // Act
    r.pass(4).await;
    let before = r.requests_to(TOKEN).len();
    r.pass(1).await;
    let after = r.requests_to(TOKEN).len();

    // Assert
    assert_eq!((before, after), (0, 1));
}

#[tokio::test(start_paused = true)]
async fn slow_down_polls_less_often() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![not_yet("slow_down"), not_yet("authorization_pending")]);
    r.auth.connect().await.unwrap();
    r.pass(5).await;
    assert_eq!(r.requests_to(TOKEN).len(), 1);

    // Act
    r.pass(9).await;
    let at_nine = r.requests_to(TOKEN).len();
    r.pass(1).await;
    let at_ten = r.requests_to(TOKEN).len();

    // Assert
    assert_eq!((at_nine, at_ten), (1, 2));
}

#[tokio::test(start_paused = true)]
async fn a_poll_with_no_answer_keeps_waiting() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![Err(HttpError::timeout("operation timed out")), not_yet("authorization_pending")]);
    r.auth.connect().await.unwrap();

    // Act
    r.pass(10).await;

    // Assert
    assert_eq!(r.requests_to(TOKEN).len(), 2);
    assert_eq!(r.auth.view().state, SignInState::Waiting);
}

#[tokio::test(start_paused = true)]
async fn a_refused_sign_in_ends_with_the_reason() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![not_yet("access_denied")]);
    r.auth.connect().await.unwrap();

    // Act
    r.pass(5).await;

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedOut);
    assert_eq!(view.error.as_deref(), Some("The sign-in was refused on Twitch."));
    assert_eq!(view.user_code, None);
    assert!(!r.file.exists());
}

#[tokio::test(start_paused = true)]
async fn an_expired_code_ends_with_the_reason() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![not_yet("authorization_pending")]);
    r.auth.connect().await.unwrap();
    r.pass(1795).await;
    assert_eq!(r.auth.view().state, SignInState::Waiting);

    // Act
    r.pass(5).await;

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedOut);
    assert_eq!(view.error.as_deref(), Some("The code expired. Press Connect Twitch to get a new one."));
    let polls = r.requests_to(TOKEN).len();
    r.pass(60).await;
    assert_eq!(r.requests_to(TOKEN).len(), polls);
}

#[tokio::test(start_paused = true)]
async fn twitch_calling_the_code_expired_ends_the_wait() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![not_yet("expired_token")]);
    r.auth.connect().await.unwrap();

    // Act
    r.pass(5).await;

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedOut);
    assert_eq!(view.error.as_deref(), Some("The code expired. Press Connect Twitch to get a new one."));
}

#[tokio::test(start_paused = true)]
async fn a_failed_token_check_after_approval_ends_signed_out_and_revokes() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.approve_as("mychannel");
    r.validate.set(vec![reply(401, json!({ "status": 401, "message": "invalid access token" }))]);
    r.auth.connect().await.unwrap();

    // Act
    r.pass(10).await;

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedOut);
    assert_eq!(view.error.as_deref(), Some("Twitch did not answer. Press Connect Twitch to try again."));
    let revokes = r.requests_to(REVOKE);
    assert_eq!(revokes.len(), 1);
    assert_eq!(body(&revokes[0]), "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&token=A");
    assert!(!r.file.exists());
    assert!(r.patches().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_failed_config_save_keeps_the_sign_in_and_says_why() {
    // Arrange
    let r = Rig::new(json!({}), None);
    *r.failing_saves.lock().unwrap() = Some("the disk is full".into());
    r.approve_as("mychannel");
    r.auth.connect().await.unwrap();

    // Act
    r.pass(10).await;

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedIn);
    assert_eq!(view.error.as_deref(), Some("Signed in, but StreamLoop could not turn the check on: the disk is full"));
    assert_eq!(r.stored().unwrap().login, "mychannel");
}

#[tokio::test(start_paused = true)]
async fn another_account_waits_for_a_confirm() {
    // Arrange
    let r = Rig::new(json!({ "twitchChannel": "mychannel" }), None);
    r.approve_as("streamloopbot");
    r.auth.connect().await.unwrap();

    // Act
    r.pass(10).await;

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::Confirm);
    assert_eq!(view.login.as_deref(), Some("streamloopbot"));
    assert_eq!(view.channel.as_deref(), Some("mychannel"));
    assert!(!r.file.exists());
    assert!(r.patches().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_same_channel_in_other_letters_needs_no_confirm() {
    // Arrange
    let r = Rig::new(json!({ "twitchChannel": "MyChannel" }), None);
    r.approve_as("mychannel");
    r.auth.connect().await.unwrap();

    // Act
    r.pass(10).await;

    // Assert
    assert_eq!(r.auth.view().state, SignInState::SignedIn);
}

#[tokio::test(start_paused = true)]
async fn confirming_takes_the_new_account() {
    // Arrange
    let r = Rig::new(json!({ "twitchChannel": "mychannel" }), None);
    r.approve_as("streamloopbot");
    r.auth.connect().await.unwrap();
    r.pass(10).await;

    // Act
    let view = r.auth.confirm(true).await.unwrap();

    // Assert
    assert_eq!(view.state, SignInState::SignedIn);
    assert_eq!(view.login.as_deref(), Some("streamloopbot"));
    assert_eq!(view.channel, None);
    assert_eq!(r.patches(), vec![json!({ "twitchChannel": "streamloopbot", "twitchLivenessEnabled": true })]);
    assert_eq!(r.stored().unwrap().login, "streamloopbot");
    assert!(r.timeline().contains(&"Connected to Twitch as streamloopbot.".to_string()));
    assert!(r.requests_to(REVOKE).is_empty());
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_confirm_keeps_the_old_sign_in() {
    // Arrange
    let r = Rig::new(json!({ "twitchChannel": "mychannel" }), Some(stored("mychannel")));
    let before = std::fs::read(&r.file).unwrap();
    r.approve_as("streamloopbot");
    r.auth.connect().await.unwrap();
    r.pass(10).await;
    assert_eq!(r.auth.view().state, SignInState::Confirm);

    // Act
    let view = r.auth.confirm(false).await.unwrap();

    // Assert
    assert_eq!(view.state, SignInState::SignedIn);
    assert_eq!(view.login.as_deref(), Some("mychannel"));
    assert_eq!(std::fs::read(&r.file).unwrap(), before);
    let revokes = r.requests_to(REVOKE);
    assert_eq!(revokes.len(), 1);
    assert_eq!(body(&revokes[0]), "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&token=A");
    assert!(r.patches().is_empty());
}

#[tokio::test(start_paused = true)]
async fn confirm_outside_a_confirm_is_refused() {
    // Arrange
    let r = Rig::new(json!({}), None);

    // Act
    let refused = r.auth.confirm(true).await;

    // Assert
    assert_eq!(refused, Err("Nothing to confirm.".to_string()));
}

#[tokio::test(start_paused = true)]
async fn a_second_connect_replaces_the_waiting_code() {
    // Arrange: each code is approved at its second poll, the first as another account
    let r = Rig::new(json!({}), None);
    r.device.set(vec![code("D1", "FIRST"), code("D2", "SECOND")]);
    let (first, second) = (Answers::default(), Answers::default());
    first.set(vec![not_yet("authorization_pending"), tokens("A1", "R1")]);
    second.set(vec![not_yet("authorization_pending"), tokens("A2", "R2")]);
    r.http.route(&format!("{ID_URL}{TOKEN}"), move |req| if body(req).contains("device_code=D1") { first.next() } else { second.next() });
    r.http.route(&format!("{ID_URL}{VALIDATE}"), |req| {
        if header(req, "Authorization") == Some("OAuth A1") { account("firstaccount", "1") } else { account("mychannel", "42") }
    });
    r.auth.connect().await.unwrap();
    r.pass(5).await;
    let polled_before = r.requests_to(TOKEN).len();

    // Act
    let view = r.auth.connect().await.unwrap();
    r.pass(70).await;

    // Assert
    assert_eq!(view.user_code.as_deref(), Some("SECOND"));
    assert_eq!(r.auth.view().login.as_deref(), Some("mychannel"));
    let later = &r.requests_to(TOKEN)[polled_before..];
    assert!(!later.is_empty());
    assert!(later.iter().all(|q| body(q).contains("device_code=D2")));
    assert_eq!(r.timeline().iter().filter(|m| m.starts_with("Connected to Twitch as")).count(), 1);
    assert_eq!(r.patches().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn cancel_stops_the_poll() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![not_yet("authorization_pending")]);
    r.auth.connect().await.unwrap();
    r.pass(5).await;
    let polled = r.requests_to(TOKEN).len();

    // Act
    r.auth.cancel();
    r.pass(60).await;

    // Assert
    assert_eq!(r.requests_to(TOKEN).len(), polled);
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedOut);
    assert_eq!(view.user_code, None);
}

#[tokio::test(start_paused = true)]
async fn cancel_goes_back_to_the_stored_sign_in() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    r.tokens.set(vec![not_yet("authorization_pending")]);
    r.auth.connect().await.unwrap();

    // Act
    r.auth.cancel();

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedIn);
    assert_eq!(view.login.as_deref(), Some("mychannel"));
}

#[tokio::test(start_paused = true)]
async fn disconnect_forgets_the_sign_in() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;

    // Act
    let view = r.auth.disconnect().await.unwrap();

    // Assert
    assert_eq!(view.state, SignInState::SignedOut);
    assert_eq!(view.login, None);
    assert!(!r.file.exists());
    let revokes = r.requests_to(REVOKE);
    assert_eq!(revokes.len(), 1);
    assert_eq!(header(&revokes[0], "content-type"), Some(FORM));
    assert_eq!(body(&revokes[0]), "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&token=A");
    assert_eq!(r.patches().last(), Some(&json!({ "twitchLivenessEnabled": false })));
    assert!(r.timeline().contains(&"Disconnected from Twitch.".to_string()));
}

#[tokio::test(start_paused = true)]
async fn disconnect_keeps_the_check_on_with_pasted_credentials() {
    // Arrange
    let r = Rig::new(json!({ "twitchClientId": "id", "twitchClientSecret": "secret", "twitchChannel": "mychannel" }), Some(stored("mychannel")));

    // Act
    r.auth.disconnect().await.unwrap();

    // Assert
    assert!(r.patches().is_empty());
    assert!(!r.file.exists());
    assert!(r.timeline().contains(&"Disconnected from Twitch.".to_string()));
}

#[tokio::test(start_paused = true)]
async fn a_new_auth_never_starts_in_waiting() {
    // Arrange
    let waiting = Rig::new(json!({}), None);
    waiting.auth.connect().await.unwrap();
    let signed_in = Rig::new(json!({}), Some(stored("mychannel")));
    signed_in.auth.connect().await.unwrap();

    // Act
    let fresh = waiting.restart().view();
    let kept = signed_in.restart().view();

    // Assert
    assert_eq!(fresh.state, SignInState::SignedOut);
    assert_eq!(fresh.user_code, None);
    assert_eq!(kept.state, SignInState::SignedIn);
    assert_eq!(kept.login.as_deref(), Some("mychannel"));
    assert!(kept.seen_live);
}

#[tokio::test(start_paused = true)]
async fn a_lapsed_sign_in_loads_as_lapsed() {
    // Arrange
    let r = Rig::new(json!({}), Some(StoredSignIn { lapsed: true, ..stored("mychannel") }));

    // Act
    let view = r.auth.view();

    // Assert
    assert_eq!(view.state, SignInState::Lapsed);
    assert_eq!(view.login.as_deref(), Some("mychannel"));
}

#[tokio::test(start_paused = true)]
async fn no_token_or_code_reaches_the_log() {
    // Arrange: every failure echoes what was sent, the way a careless error text would
    let r = Rig::new(json!({}), None);
    let echo = |req: &HttpRequest| -> Answer { Err(HttpError::other(format!("failed to send {}", body(req)))) };
    r.device.set(vec![code("device-code-XYZ", "LOGCHECK")]);
    let polls = Answers::default();
    polls.set(vec![not_yet("authorization_pending"), tokens("access-token-XYZ", "refresh-token-XYZ")]);
    let first = Mutex::new(true);
    r.http.route(&format!("{ID_URL}{TOKEN}"), move |req| if std::mem::take(&mut *first.lock().unwrap()) { echo(req) } else { polls.next() });
    r.validate.set(vec![account("logcheckchannel", "99")]);
    r.http.route(&format!("{ID_URL}{REVOKE}"), echo);

    // Act
    r.auth.connect().await.unwrap();
    r.pass(15).await;
    assert_eq!(r.auth.view().state, SignInState::SignedIn);
    r.auth.disconnect().await.unwrap();

    // Assert
    let log = captured_logs().text();
    assert!(log.contains("logcheckchannel"), "the sign-in should be in the log");
    for secret in ["device-code-XYZ", "access-token-XYZ", "refresh-token-XYZ"] {
        assert!(!log.contains(secret), "{secret} reached the log");
    }
}

#[tokio::test(start_paused = true)]
async fn disconnect_after_a_restart_revokes_a_fresh_access_token() {
    // Arrange: no access token in memory, as after a restart
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    r.tokens.set(vec![tokens("A2", "R2")]);

    // Act
    let view = r.auth.disconnect().await.unwrap();

    // Assert
    assert_eq!(view.state, SignInState::SignedOut);
    let refreshes = r.requests_to(TOKEN);
    assert_eq!(refreshes.len(), 1);
    assert!(body(&refreshes[0]).contains("refresh_token=OLD"));
    let revokes = r.requests_to(REVOKE);
    assert_eq!(revokes.len(), 1);
    assert_eq!(body(&revokes[0]), "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&token=A2");
    assert!(!r.file.exists());
}

#[tokio::test(start_paused = true)]
async fn disconnect_with_no_access_token_to_be_had_skips_the_revoke_and_still_forgets() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    r.tokens.set(vec![refused()]);

    // Act
    let view = r.auth.disconnect().await.unwrap();

    // Assert
    assert_eq!(view.state, SignInState::SignedOut);
    assert!(r.requests_to(REVOKE).is_empty());
    assert!(!r.file.exists());
    assert!(r.alerts().is_empty());
    assert_eq!(r.timeline(), vec!["Disconnected from Twitch.".to_string()]);
}

#[tokio::test(start_paused = true)]
async fn an_unexpected_refusal_ends_the_wait() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![not_yet("invalid device code")]);
    r.auth.connect().await.unwrap();

    // Act
    r.pass(5).await;

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedOut);
    assert_eq!(view.error.as_deref(), Some(NOT_FINISHED));
    assert_eq!(view.user_code, None);
    let polls = r.requests_to(TOKEN).len();
    r.pass(30).await;
    assert_eq!(r.requests_to(TOKEN).len(), polls);
}

#[tokio::test(start_paused = true)]
async fn an_unexpected_refusal_goes_back_to_the_stored_sign_in() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    r.tokens.set(vec![reply(400, json!({ "status": 400 }))]);
    r.auth.connect().await.unwrap();

    // Act
    r.pass(5).await;

    // Assert
    let view = r.auth.view();
    assert_eq!(view.state, SignInState::SignedIn);
    assert_eq!(view.login.as_deref(), Some("mychannel"));
    assert_eq!(view.error.as_deref(), Some(NOT_FINISHED));
}

#[tokio::test(start_paused = true)]
async fn a_poll_cancelled_while_it_checks_the_account_revokes_its_token() {
    // Arrange: Twitch approves at 10 s, and the account check is still out when Cancel comes
    let r = Rig::new(json!({}), None);
    r.approve_as("mychannel");
    r.hold(VALIDATE, 3);
    r.auth.connect().await.unwrap();
    r.pass(10).await;

    // Act
    r.auth.cancel();
    r.pass(5).await;

    // Assert
    let revokes = r.requests_to(REVOKE);
    assert_eq!(revokes.len(), 1);
    assert_eq!(body(&revokes[0]), "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&token=A");
    assert_eq!(r.auth.view().state, SignInState::SignedOut);
    assert!(r.requests_to(VALIDATE).is_empty());
    assert!(!r.file.exists());
}

#[tokio::test(start_paused = true)]
async fn a_poll_replaced_by_connect_while_it_checks_the_account_revokes_its_token() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.approve_as("mychannel");
    r.hold(VALIDATE, 3);
    r.auth.connect().await.unwrap();
    r.pass(10).await;
    r.tokens.set(vec![not_yet("authorization_pending")]);

    // Act
    r.auth.connect().await.unwrap();
    r.pass(1).await;

    // Assert
    let revokes = r.requests_to(REVOKE);
    assert_eq!(revokes.len(), 1);
    assert_eq!(body(&revokes[0]), "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&token=A");
    assert_eq!(r.auth.view().state, SignInState::Waiting);
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_confirm_revokes_the_held_token() {
    // Arrange
    let r = Rig::new(json!({ "twitchChannel": "mychannel" }), None);
    r.approve_as("streamloopbot");
    r.auth.connect().await.unwrap();
    r.pass(10).await;
    assert_eq!(r.auth.view().state, SignInState::Confirm);

    // Act
    r.auth.cancel();
    r.pass(1).await;

    // Assert
    let revokes = r.requests_to(REVOKE);
    assert_eq!(revokes.len(), 1);
    assert_eq!(body(&revokes[0]), "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&token=A");
    assert_eq!(r.auth.view().state, SignInState::SignedOut);
}

#[tokio::test(start_paused = true)]
async fn disconnect_clears_the_error() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![not_yet("access_denied")]);
    r.auth.connect().await.unwrap();
    r.pass(5).await;
    assert!(r.auth.view().error.is_some());

    // Act
    let view = r.auth.disconnect().await.unwrap();

    // Assert
    assert_eq!(view.error, None);
    assert_eq!(r.auth.view().error, None);
}

#[tokio::test(start_paused = true)]
async fn a_failed_code_request_logs_no_held_token() {
    // Arrange: signed in, and the code request fails with an error that quotes the token
    let r = Rig::new(json!({}), None);
    r.tokens.set(vec![not_yet("authorization_pending"), tokens("held-token-XYZ", "R")]);
    r.validate.set(vec![account("mychannel", "42")]);
    r.auth.connect().await.unwrap();
    r.pass(10).await;
    assert_eq!(r.auth.view().state, SignInState::SignedIn);
    r.device.set(vec![Err(HttpError::other("proxy-refusal-XYZ: Authorization: OAuth held-token-XYZ"))]);

    // Act
    let refused = r.auth.connect().await;

    // Assert
    assert!(refused.is_err());
    let log = captured_logs().text();
    assert!(log.contains("proxy-refusal-XYZ"), "the error should be in the log");
    assert!(!log.contains("held-token-XYZ"), "the token reached the log");
}

#[tokio::test(start_paused = true)]
async fn a_fresh_token_is_reused_until_five_minutes_before_expiry() {
    // Arrange: the token arrived just now and lasts 14400 s
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.tokens.set(vec![tokens("A2", "R2")]);
    let polls = r.requests_to(TOKEN).len();

    // Act
    let first = r.auth.access_token().await;
    let second = r.auth.access_token().await;
    r.clock.advance(Duration::from_secs(14400 - 301));
    let with_301_s_left = r.auth.access_token().await;
    let refreshes_before = r.requests_to(TOKEN).len() - polls;
    r.clock.advance(Duration::from_secs(2));
    let with_299_s_left = r.auth.access_token().await;

    // Assert
    assert_eq!(first.as_deref(), Some("A"));
    assert_eq!(second.as_deref(), Some("A"));
    assert_eq!(with_301_s_left.as_deref(), Some("A"));
    assert_eq!(refreshes_before, 0);
    assert_eq!(with_299_s_left.as_deref(), Some("A2"));
    assert_eq!(r.requests_to(TOKEN).len() - polls, 1);
}

#[tokio::test(start_paused = true)]
async fn a_refresh_saves_the_new_refresh_token_before_using_the_access_token() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.tokens.set(vec![tokens("A2", "R2")]);
    r.clock.advance(Duration::from_secs(14400));
    let polls = r.requests_to(TOKEN).len();

    // Act
    let token = r.auth.access_token().await;
    let saved = r.stored().unwrap();

    // Assert
    assert_eq!(token.as_deref(), Some("A2"));
    assert_eq!(saved.refresh_token_protected, "sealed:R2");
    let refreshes = &r.requests_to(TOKEN)[polls..];
    assert_eq!(refreshes.len(), 1);
    assert_eq!(refreshes[0].method, "POST");
    assert_eq!(header(&refreshes[0], "content-type"), Some(FORM));
    assert_eq!(body(&refreshes[0]), "client_id=zyrti1zjqs4e950w7fphxzocs4f36s&grant_type=refresh_token&refresh_token=R");
    assert!(!body(&refreshes[0]).contains("client_secret"));
    assert_eq!(refreshes[0].timeout, Some(Duration::from_secs(30)));
    let others: Vec<_> = r.http.requests().into_iter().filter(|q| !body(q).contains("grant_type=refresh_token")).collect();
    assert!(others.iter().all(|q| q.timeout == Some(Duration::from_secs(10))), "{others:?}");
}

#[tokio::test(start_paused = true)]
async fn settle_waits_for_a_refresh_under_way_to_save_its_token() {
    // Arrange: Twitch takes 3 s to answer a refresh that has begun
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.tokens.set(vec![tokens("A2", "R2")]);
    r.hold(TOKEN, 3);
    r.clock.advance(Duration::from_secs(14400));
    let auth = r.auth.clone();
    let caller = tokio::spawn(async move { auth.access_token().await });
    settle().await;
    let before = tokio::time::Instant::now();

    // Act
    r.auth.settle().await;

    // Assert
    assert_eq!(before.elapsed(), Duration::from_secs(3));
    assert_eq!(r.stored().unwrap().refresh_token_protected, "sealed:R2");
    assert_eq!(caller.await.unwrap().as_deref(), Some("A2"));
}

#[tokio::test(start_paused = true)]
async fn settle_returns_at_once_when_no_refresh_runs() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    let before = tokio::time::Instant::now();

    // Act
    r.auth.settle().await;

    // Assert
    assert_eq!(before.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn settle_waits_no_longer_than_the_refresh_may_take() {
    // Arrange: Twitch holds the refresh for a minute
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.tokens.set(vec![tokens("A2", "R2")]);
    r.hold(TOKEN, 60);
    r.clock.advance(Duration::from_secs(14400));
    let auth = r.auth.clone();
    let _caller = tokio::spawn(async move { auth.access_token().await });
    settle().await;
    let before = tokio::time::Instant::now();

    // Act
    r.auth.settle().await;

    // Assert
    assert_eq!(before.elapsed(), Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn a_refreshed_token_that_cannot_be_saved_is_not_used() {
    // Arrange: a folder where the file's temp copy goes makes the save fail
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.tokens.set(vec![tokens("A2", "R2"), tokens("A3", "R3")]);
    r.clock.advance(Duration::from_secs(14400));
    let blocker = r.file.with_extension("json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    let polls = r.requests_to(TOKEN).len();

    // Act
    let unsaved = r.auth.access_token().await;
    std::fs::remove_dir(&blocker).unwrap();
    let saved = r.auth.access_token().await;

    // Assert
    assert_eq!(unsaved, None);
    assert_eq!(saved.as_deref(), Some("A3"));
    let refreshes = &r.requests_to(TOKEN)[polls..];
    assert_eq!(refreshes.len(), 2);
    assert!(body(&refreshes[1]).ends_with("refresh_token=R2"));
    assert_eq!(r.stored().unwrap().refresh_token_protected, "sealed:R3");
    assert_eq!(r.auth.view().state, SignInState::SignedIn);
}

#[tokio::test(start_paused = true)]
async fn two_callers_needing_a_token_make_one_refresh() {
    // Arrange: Twitch takes a second to answer the refresh
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.tokens.set(vec![tokens("A2", "R2"), tokens("A3", "R3")]);
    r.hold(TOKEN, 1);
    r.clock.advance(Duration::from_secs(14400));
    let polls = r.requests_to(TOKEN).len();

    // Act
    let (one, two) = tokio::join!(r.auth.access_token(), r.auth.access_token());

    // Assert
    assert_eq!(one.as_deref(), Some("A2"));
    assert_eq!(two.as_deref(), Some("A2"));
    assert_eq!(r.requests_to(TOKEN).len() - polls, 1);
}

#[tokio::test(start_paused = true)]
async fn a_caller_dropped_during_a_refresh_does_not_lose_the_new_token() {
    // Arrange: Twitch takes 3 s to answer, and the caller gives up after 1 s
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.tokens.set(vec![tokens("A2", "R2"), tokens("A3", "R3")]);
    r.hold(TOKEN, 3);
    r.clock.advance(Duration::from_secs(14400));
    let polls = r.requests_to(TOKEN).len();

    // Act
    let gave_up = tokio::time::timeout(Duration::from_secs(1), r.auth.access_token()).await;
    r.pass(5).await;
    let saved = r.stored().unwrap();
    let next = r.auth.access_token().await;

    // Assert
    assert!(gave_up.is_err());
    assert_eq!(saved.refresh_token_protected, "sealed:R2");
    assert_eq!(next.as_deref(), Some("A2"));
    assert_eq!(r.requests_to(TOKEN).len() - polls, 1);
}

#[tokio::test(start_paused = true)]
async fn a_refresh_with_no_answer_keeps_the_sign_in() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    r.tokens.set(vec![Err(HttpError::timeout("operation timed out"))]);
    let before = std::fs::read(&r.file).unwrap();

    // Act
    let no_answer = r.auth.access_token().await;
    r.tokens.set(vec![reply(503, json!({ "status": 503, "message": "Service Unavailable" }))]);
    let server_error = r.auth.access_token().await;

    // Assert
    assert_eq!(no_answer, None);
    assert_eq!(server_error, None);
    assert_eq!(r.auth.view().state, SignInState::SignedIn);
    assert!(r.auth.is_working());
    assert_eq!(std::fs::read(&r.file).unwrap(), before);
    assert!(r.alerts().is_empty());
    assert!(r.timeline().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_refused_refresh_lapses_with_one_alert() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    r.tokens.set(vec![refused()]);

    // Act
    let token = r.auth.access_token().await;
    let again = r.auth.access_token().await;

    // Assert
    assert_eq!(token, None);
    assert_eq!(again, None);
    assert_eq!(r.auth.view().state, SignInState::Lapsed);
    assert!(!r.auth.is_working());
    assert!(r.stored().unwrap().lapsed);
    assert_eq!(r.alerts(), vec![warning(LAPSED)]);
    assert_eq!(r.timeline(), vec![LAPSED.to_string()]);
    assert_eq!(r.requests_to(TOKEN).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_refresh_answered_401_lapses_too() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    r.tokens.set(vec![reply(401, json!({ "status": 401, "message": "invalid client" }))]);

    // Act
    let token = r.auth.access_token().await;

    // Assert
    assert_eq!(token, None);
    assert_eq!(r.auth.view().state, SignInState::Lapsed);
    assert_eq!(r.alerts(), vec![warning(LAPSED)]);
}

#[tokio::test(start_paused = true)]
async fn a_sign_in_that_cannot_be_unsealed_lapses_with_one_alert() {
    // Arrange: the rig's `unprotect` refuses anything not sealed by its `protect`
    let r = Rig::new(json!({}), Some(StoredSignIn { refresh_token_protected: "garbage".into(), ..stored("mychannel") }));

    // Act
    let token = r.auth.access_token().await;

    // Assert
    assert_eq!(token, None);
    assert!(r.requests_to(TOKEN).is_empty());
    assert_eq!(r.auth.view().state, SignInState::Lapsed);
    assert!(r.stored().unwrap().lapsed);
    assert_eq!(r.alerts(), vec![warning(LAPSED)]);
    assert_eq!(r.timeline(), vec![LAPSED.to_string()]);
}

#[tokio::test(start_paused = true)]
async fn a_lapse_with_pasted_credentials_says_the_check_goes_on() {
    // Arrange
    let r = Rig::new(json!({ "twitchClientId": "id", "twitchClientSecret": "secret", "twitchChannel": "mychannel" }), Some(stored("mychannel")));
    r.tokens.set(vec![refused()]);

    // Act
    r.auth.access_token().await;

    // Assert
    assert_eq!(r.auth.view().state, SignInState::Lapsed);
    assert_eq!(r.alerts(), vec![warning(LAPSED_OWN_APP)]);
    assert_eq!(r.timeline(), vec![LAPSED_OWN_APP.to_string()]);
}

#[tokio::test(start_paused = true)]
async fn a_lapse_alerts_once_and_not_again_after_a_restart() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));
    r.tokens.set(vec![refused()]);
    r.auth.access_token().await;

    // Act
    let restarted = r.restart();
    let token = restarted.access_token().await;
    restarted.start();
    r.pass(1).await;

    // Assert
    assert_eq!(restarted.view().state, SignInState::Lapsed);
    assert_eq!(token, None);
    assert_eq!(r.alerts().len(), 1);
    assert_eq!(r.timeline().len(), 1);
    assert_eq!(r.requests_to(TOKEN).len(), 1);
    assert!(r.requests_to(VALIDATE).is_empty());
}

#[tokio::test(start_paused = true)]
async fn token_rejected_forces_a_refresh_only_for_the_rejected_token() {
    // Arrange: A2 is the cached token
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.tokens.set(vec![tokens("A2", "R2"), tokens("A3", "R3")]);
    r.auth.token_rejected("A");
    assert_eq!(r.auth.access_token().await.as_deref(), Some("A2"));
    let polls = r.requests_to(TOKEN).len();

    // Act
    r.auth.token_rejected("old");
    let kept = r.auth.access_token().await;
    r.auth.token_rejected("A2");
    let replaced = r.auth.access_token().await;

    // Assert
    assert_eq!(kept.as_deref(), Some("A2"));
    assert_eq!(replaced.as_deref(), Some("A3"));
    assert_eq!(r.requests_to(TOKEN).len() - polls, 1);
}

#[tokio::test(start_paused = true)]
async fn validate_runs_at_start_and_every_hour() {
    // Arrange: no access token in memory, so the first validate refreshes first
    let r = Rig::new(json!({ "twitchChannel": "mychannel" }), Some(stored("mychannel")));
    r.tokens.set(vec![tokens("A2", "R2")]);
    r.validate.set(vec![account("mychannel", "7")]);

    // Act
    r.auth.start();
    r.pass(1).await;
    let at_start = r.requests_to(VALIDATE).len();
    r.pass(3600).await;
    let after_an_hour = r.requests_to(VALIDATE).len();

    // Assert
    assert_eq!((at_start, after_an_hour), (1, 2));
    let checks = r.requests_to(VALIDATE);
    assert!(checks.iter().all(|q| header(q, "Authorization") == Some("OAuth A2")));
    assert_eq!(r.requests_to(TOKEN).len(), 1);
    assert!(r.patches().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stop_ends_the_hourly_validate() {
    // Arrange
    let r = Rig::new(json!({ "twitchChannel": "mychannel" }), Some(stored("mychannel")));
    r.tokens.set(vec![tokens("A2", "R2")]);
    r.validate.set(vec![account("mychannel", "7")]);
    r.auth.start();
    r.pass(1).await;

    // Act
    r.auth.stop();
    r.pass(3601).await;

    // Assert
    assert_eq!(r.requests_to(VALIDATE).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_token_validate_refuses_is_refreshed() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.validate.set(vec![reply(401, json!({ "status": 401, "message": "invalid access token" }))]);
    r.tokens.set(vec![tokens("A2", "R2")]);
    let polls = r.requests_to(TOKEN).len();

    // Act
    r.auth.start();
    r.pass(1).await;

    // Assert
    assert_eq!(r.requests_to(TOKEN).len() - polls, 1);
    assert_eq!(r.auth.access_token().await.as_deref(), Some("A2"));
    assert_eq!(r.auth.view().state, SignInState::SignedIn);
}

#[tokio::test(start_paused = true)]
async fn a_renamed_channel_follows_twitch() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    r.validate.set(vec![account("newname", "42")]);

    // Act
    r.auth.start();
    r.pass(1).await;

    // Assert
    assert_eq!(r.patches().last(), Some(&json!({ "twitchChannel": "newname" })));
    assert_eq!(r.stored().unwrap().login, "newname");
    assert_eq!(r.auth.channel().as_deref(), Some("newname"));
}

#[tokio::test(start_paused = true)]
async fn validate_naming_another_account_renames_nothing() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;
    let patches = r.patches().len();
    r.validate.set(vec![account("someoneelse", "99")]);

    // Act
    r.auth.start();
    r.pass(1).await;

    // Assert
    assert_eq!(r.patches().len(), patches);
    assert_eq!(r.stored().unwrap().login, "mychannel");
}

#[tokio::test(start_paused = true)]
async fn the_sign_in_s_account_is_at_hand() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));

    // Act
    let (working, user_id, channel) = (r.auth.is_working(), r.auth.user_id(), r.auth.channel());

    // Assert
    assert!(working);
    assert_eq!(user_id.as_deref(), Some("7"));
    assert_eq!(channel.as_deref(), Some("mychannel"));
}

#[tokio::test(start_paused = true)]
async fn seen_live_is_saved_once() {
    // Arrange
    let r = Rig::new(json!({}), Some(StoredSignIn { seen_live: false, ..stored("mychannel") }));
    assert!(!r.auth.seen_live());

    // Act
    r.auth.mark_seen_live();
    let first = r.stored().unwrap();
    r.clock.advance(Duration::from_secs(60));
    r.auth.mark_seen_live();
    let second = r.stored().unwrap();

    // Assert
    assert!(r.auth.seen_live());
    assert!(first.seen_live);
    assert_ne!(first.saved_at, "2026-12-01T10:00:00.000Z");
    assert_eq!(second.saved_at, first.saved_at);
    assert!(r.restart().seen_live());
}

#[tokio::test(start_paused = true)]
async fn the_not_seen_warning_is_given_once_per_account() {
    // Arrange
    let r = Rig::new(json!({}), None);
    r.sign_in_as("mychannel").await;

    // Act
    let first = r.auth.take_not_seen_warning();
    let second = r.auth.take_not_seen_warning();
    r.approve_as("mychannel");
    r.validate.set(vec![account("mychannel", "43")]);
    r.auth.connect().await.unwrap();
    r.pass(10).await;
    let after_another_account = r.auth.take_not_seen_warning();

    // Assert
    assert!(first);
    assert!(!second);
    assert_eq!(r.stored().unwrap().user_id, "43");
    assert!(after_another_account);
}

#[tokio::test(start_paused = true)]
async fn the_not_seen_warning_is_not_given_again_after_a_restart() {
    // Arrange
    let r = Rig::new(json!({}), Some(StoredSignIn { seen_live: false, ..stored("mychannel") }));
    let first = r.auth.take_not_seen_warning();

    // Act
    let restarted = r.restart();
    let after_the_restart = restarted.take_not_seen_warning();

    // Assert
    assert!(first);
    assert!(r.stored().unwrap().not_seen_warned);
    assert!(!after_the_restart);
}

#[tokio::test(start_paused = true)]
async fn the_stream_key_warning_is_given_once_per_sign_in_in_each_process() {
    // Arrange
    let r = Rig::new(json!({}), Some(stored("mychannel")));

    // Act
    let first = r.auth.take_key_warning();
    let second = r.auth.take_key_warning();
    let in_the_next_process = r.restart().take_key_warning();
    r.sign_in_as("mychannel").await;
    let after_a_new_sign_in = r.auth.take_key_warning();

    // Assert
    assert!(first);
    assert!(!second);
    assert!(in_the_next_process);
    assert!(after_a_new_sign_in);
}

#[tokio::test(start_paused = true)]
async fn reconnecting_the_same_account_keeps_what_was_seen() {
    // Arrange: account 42's sign-in lapsed after it had been seen live and warned about
    let lapsed = StoredSignIn { user_id: "42".into(), seen_live: true, not_seen_warned: true, lapsed: true, ..stored("mychannel") };
    let r = Rig::new(json!({}), Some(lapsed));

    // Act
    r.sign_in_as("mychannel").await;

    // Assert
    let saved = r.stored().unwrap();
    assert!(!saved.lapsed);
    assert!(saved.seen_live);
    assert!(saved.not_seen_warned);
    assert!(r.auth.seen_live());
    assert!(!r.auth.take_not_seen_warning());
}

#[tokio::test(start_paused = true)]
async fn another_account_starts_unseen_and_unwarned() {
    // Arrange: account 7 was seen live and warned about
    let r = Rig::new(json!({}), Some(StoredSignIn { not_seen_warned: true, ..stored("mychannel") }));

    // Act: account 42 signs in
    r.sign_in_as("mychannel").await;

    // Assert
    let saved = r.stored().unwrap();
    assert_eq!(saved.user_id, "42");
    assert!(!saved.seen_live);
    assert!(!saved.not_seen_warned);
    assert!(!r.auth.seen_live());
}

#[tokio::test(start_paused = true)]
async fn no_refresh_token_reaches_the_log() {
    // Arrange: the refresh fails with an error that echoes what was sent
    let sign_in = StoredSignIn { refresh_token_protected: "sealed:refresh-secret-XYZ".into(), ..stored("mychannel") };
    let r = Rig::new(json!({}), Some(sign_in));
    r.http.route(&format!("{ID_URL}{TOKEN}"), |req| Err(HttpError::other(format!("refresh-failure-XYZ {}", body(req)))));

    // Act
    let token = r.auth.access_token().await;

    // Assert
    assert_eq!(token, None);
    let log = captured_logs().text();
    assert!(log.contains("refresh-failure-XYZ"), "the error should be in the log");
    assert!(!log.contains("refresh-secret-XYZ"), "the refresh token reached the log");
}
