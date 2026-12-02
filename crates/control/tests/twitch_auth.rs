//! The device-code sign-in, against fake Twitch endpoints and a clock moved by hand.

mod support;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};
use streamloop_common::config::{self, Config};
use streamloop_control::clock::TestClock;
use streamloop_control::discord::Notifier;
use streamloop_control::http::{FakeHttp, HttpError, HttpRequest, HttpResponse};
use streamloop_control::twitch_auth::{AuthDeps, SignInState, TwitchAuth, CLIENT_ID, ID_URL};
use streamloop_control::twitch_auth_store::{self as store, AuthFile, StoredSignIn};
use support::{captured_logs, RecordingNotifier};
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

const FORM: &str = "application/x-www-form-urlencoded;charset=UTF-8";
const CONNECTED: &str = "Connected to Twitch as mychannel.";

struct Rig {
    auth: Arc<TwitchAuth>,
    make_deps: Box<dyn Fn() -> AuthDeps>,
    http: Arc<FakeHttp>,
    clock: Arc<TestClock>,
    file: PathBuf,
    patches: Arc<Mutex<Vec<Value>>>,
    failing_saves: Arc<Mutex<Option<String>>>,
    timeline: Arc<Mutex<Vec<String>>>,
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
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + START));
        let config = Arc::new(Mutex::new(config_with(config)));
        let patches = Arc::new(Mutex::new(Vec::new()));
        let failing_saves = Arc::new(Mutex::new(None::<String>));
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let make_deps = {
            let (http, clock, file) = (http.clone(), clock.clone(), file.clone());
            let (config, patches, failing_saves, timeline) = (config.clone(), patches.clone(), failing_saves.clone(), timeline.clone());
            Box::new(move || {
                let notifier: Arc<dyn Notifier> = Arc::new(RecordingNotifier::default());
                let (read, written, patches, failing_saves, timeline) =
                    (config.clone(), config.clone(), patches.clone(), failing_saves.clone(), timeline.clone());
                AuthDeps {
                    http: http.clone(),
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
        Rig { auth, make_deps, http, clock, file, patches, failing_saves, timeline, device, tokens, validate, _dir: dir }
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
