use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{json, Value};
use streamloop_common::api::{ControlCmd, EncoderStatus, SupervisorStatus};
use streamloop_common::config::{self, Config};
use streamloop_control::clock::TestClock;
use streamloop_control::discord::{EmbedField, Level, Notifier};
use streamloop_control::events::{Alert, AlertLevel, DiscordKind};
use streamloop_control::http::{FakeHttp, HttpError, HttpResponse};
use streamloop_control::readback::ReadbackState;
use streamloop_control::supervisor_client::fake::{Call, FakeSupervisor};
use streamloop_control::supervisor_client::ControlResult;
use streamloop_control::twitch::{stream_key_user_id, RestartClock, TwitchChecker, TwitchOptions};
use streamloop_control::twitch_auth::{AuthDeps, TwitchAuth, CLIENT_ID};
use streamloop_control::twitch_auth_store::{self as store, AuthFile, StoredSignIn};

const START: Duration = Duration::from_secs(1_792_929_600);
const HALF_HOUR: Duration = Duration::from_secs(30 * 60);

fn config_with(overrides: Value) -> Config {
    let mut root = json!({
        "playlists": [{ "id": "PL123" }],
        "twitchClientId": "test-client-id",
        "twitchClientSecret": "test-client-secret",
        "twitchChannel": "testchannel",
        "twitchLivenessEnabled": true,
    });
    for (k, v) in overrides.as_object().unwrap() {
        root[k] = v.clone();
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, root.to_string()).unwrap();
    config::read(&path).unwrap()
}

fn config() -> Config {
    config_with(json!({}))
}

#[derive(Debug, Clone, PartialEq)]
enum Sent {
    Critical(String),
    Mismatch(String),
    Restart(String),
}

#[derive(Default)]
struct RecordingNotifier(Mutex<Vec<Sent>>, Mutex<Vec<Alert>>);

impl RecordingNotifier {
    fn sent(&self) -> Vec<Sent> {
        self.0.lock().unwrap().clone()
    }

    fn criticals(&self) -> Vec<String> {
        self.sent().into_iter().filter_map(|s| if let Sent::Critical(m) = s { Some(m) } else { None }).collect()
    }

    fn alerts(&self) -> Vec<Alert> {
        self.1.lock().unwrap().clone()
    }

    fn count(&self, pick: fn(&Sent) -> bool) -> usize {
        self.sent().iter().filter(|s| pick(s)).count()
    }
}

#[async_trait]
impl Notifier for RecordingNotifier {
    async fn notify_critical(&self, message: &str) {
        self.0.lock().unwrap().push(Sent::Critical(message.to_string()));
    }

    async fn notify_event(&self, alert: Alert) {
        self.1.lock().unwrap().push(alert);
    }

    async fn notify_twitch_mismatch(&self, channel: &str) {
        self.0.lock().unwrap().push(Sent::Mismatch(channel.to_string()));
    }

    async fn notify_twitch_restart(&self, channel: &str) {
        self.0.lock().unwrap().push(Sent::Restart(channel.to_string()));
    }

    async fn send(&self, _content: &str, _level: Level, _fields: Option<Vec<EmbedField>>) {}

    async fn flush(&self) {}
}

type Answers = Arc<Mutex<VecDeque<Result<HttpResponse, HttpError>>>>;

/// Helix as the checker sees it: queued answers for the token endpoint and for the streams endpoint.
struct Helix {
    http: Arc<FakeHttp>,
    tokens: Answers,
    streams: Answers,
}

fn queue_route(http: &FakeHttp, prefix: &str, answers: &Answers) {
    let answers = answers.clone();
    http.route(prefix, move |_| {
        answers.lock().unwrap().pop_front().unwrap_or_else(|| Err(HttpError::other("nothing queued")))
    });
}

fn json_reply(status: u16, body: Value) -> Result<HttpResponse, HttpError> {
    Ok(HttpResponse::new(status, body.to_string()))
}

impl Helix {
    fn new() -> Self {
        let http = Arc::new(FakeHttp::new());
        let (tokens, streams): (Answers, Answers) = Default::default();
        queue_route(&http, "https://id.twitch.tv/oauth2/token", &tokens);
        queue_route(&http, "https://api.twitch.tv/helix/streams", &streams);
        Self { http, tokens, streams }
    }

    fn token(&self, token: &str) -> &Self {
        self.tokens.lock().unwrap().push_back(json_reply(200, json!({ "access_token": token, "expires_in": 3600 })));
        self
    }

    fn streams(&self, reply: Result<HttpResponse, HttpError>) -> &Self {
        self.streams.lock().unwrap().push_back(reply);
        self
    }

    fn offline(&self, checks: usize) -> &Self {
        for _ in 0..checks {
            self.streams(json_reply(200, json!({ "data": [] })));
        }
        self
    }

    /// What Twitch answers a sign-in's refresh with.
    fn refreshed(&self, access: &str) -> &Self {
        self.tokens
            .lock()
            .unwrap()
            .push_back(json_reply(200, json!({ "access_token": access, "refresh_token": "NEW", "expires_in": 3600 })));
        self
    }

    fn live(&self) -> &Self {
        self.streams(json_reply(200, json!({ "data": [{ "type": "live" }] })))
    }

    fn requests_to(&self, prefix: &str) -> usize {
        self.http.requests().iter().filter(|r| r.url.starts_with(prefix)).count()
    }
}

struct Rig {
    checker: TwitchChecker,
    supervisor: Arc<FakeSupervisor>,
    notifier: Arc<RecordingNotifier>,
    clock: Arc<TestClock>,
    events: Arc<Mutex<Vec<String>>>,
}

fn status_with_encoder(alive: bool) -> SupervisorStatus {
    SupervisorStatus { state: Some("playing".into()), encoder: Some(EncoderStatus { alive: Some(alive), ..EncoderStatus::default() }), ..SupervisorStatus::default() }
}

fn supervisor(alive: bool) -> Arc<FakeSupervisor> {
    let s = Arc::new(FakeSupervisor::new());
    s.set_status(Some(status_with_encoder(alive)));
    s
}

fn rig_with(config: &Config, helix: &Helix, alive: bool, restart_clock: Option<RestartClock>, mut opts: TwitchOptions) -> Rig {
    let supervisor = supervisor(alive);
    let notifier = Arc::new(RecordingNotifier::default());
    let clock = Arc::new(TestClock::new(UNIX_EPOCH + START));
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    opts.add_event = Some(Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_string())));
    opts.restart_clock = restart_clock;
    let checker = TwitchChecker::new(config, supervisor.clone(), notifier.clone(), helix.http.clone(), clock.clone(), opts);
    Rig { checker, supervisor, notifier, clock, events }
}

fn rig(helix: &Helix, alive: bool) -> Rig {
    rig_with(&config(), helix, alive, None, TwitchOptions::default())
}

fn control_calls(rig: &Rig) -> Vec<Call> {
    rig.supervisor.calls().into_iter().filter(|c| matches!(c, Call::Control { .. })).collect()
}


#[test]
fn is_not_enabled_when_the_toggle_is_off() {
    // Arrange
    let r = rig_with(&config_with(json!({ "twitchLivenessEnabled": false })), &Helix::new(), false, None, TwitchOptions::default());
    // Act + Assert
    assert!(!r.checker.enabled());
}

#[test]
fn is_not_enabled_when_the_client_id_is_empty() {
    let r = rig_with(&config_with(json!({ "twitchClientId": "" })), &Helix::new(), false, None, TwitchOptions::default());
    assert!(!r.checker.enabled());
}

#[test]
fn is_not_enabled_when_the_client_secret_is_empty() {
    let r = rig_with(&config_with(json!({ "twitchClientSecret": "" })), &Helix::new(), false, None, TwitchOptions::default());
    assert!(!r.checker.enabled());
}

#[test]
fn is_not_enabled_when_the_channel_is_empty() {
    let r = rig_with(&config_with(json!({ "twitchChannel": "" })), &Helix::new(), false, None, TwitchOptions::default());
    assert!(!r.checker.enabled());
}

#[tokio::test]
async fn needs_no_helix_credentials_with_a_test_hls_url_and_never_asks_twitch() {
    // Arrange
    let helix = Helix::new();
    let cfg = config_with(json!({ "twitchClientId": "", "twitchClientSecret": "" }));
    let r = rig_with(&cfg, &helix, true, None, TwitchOptions { test_hls_url: Some("http://127.0.0.1:8899/index.m3u8".into()), ..TwitchOptions::default() });
    // Act
    r.checker.check().await;
    // Assert
    assert!(r.checker.enabled());
    assert_eq!(r.checker.status().channel_live, Some(true));
    assert!(helix.http.requests().is_empty());
}

#[test]
fn stays_off_without_credentials_when_the_test_hls_url_is_empty() {
    // Arrange
    let cfg = config_with(json!({ "twitchClientId": "", "twitchClientSecret": "" }));
    let r = rig_with(&cfg, &Helix::new(), false, None, TwitchOptions { test_hls_url: Some(String::new()), ..TwitchOptions::default() });
    // Act + Assert
    assert!(!r.checker.enabled());
}

#[test]
fn is_enabled_when_all_credentials_are_present_and_the_toggle_is_on() {
    let r = rig(&Helix::new(), false);
    assert!(r.checker.enabled());
}


#[test]
fn reports_the_initial_status_structure() {
    // Arrange
    let r = rig(&Helix::new(), false);
    // Act
    let status = serde_json::to_value(r.checker.status()).unwrap();
    // Assert
    assert_eq!(
        status,
        json!({
            "enabled": true,
            "channelLive": null,
            "encoderAlive": null,
            "consecutiveMismatches": 0,
            "mismatchThreshold": 3,
            "lastCheckAt": null,
            "lastRestartAt": null,
            "restartCount": 0,
            "readback": { "lastCheckAt": null, "lastDiff": null, "state": "off" },
        })
    );
}

#[test]
fn reports_enabled_false_when_disabled() {
    let r = rig_with(&config_with(json!({ "twitchLivenessEnabled": false })), &Helix::new(), false, None, TwitchOptions::default());
    assert!(!r.checker.status().enabled);
}


#[tokio::test]
async fn start_sets_up_the_timers_and_stop_clears_them() {
    // Arrange
    let r = rig(&Helix::new(), false);
    // Act
    r.checker.start();
    r.checker.stop();
    // Assert
    assert!(r.supervisor.calls().is_empty());
}

#[tokio::test]
async fn start_does_nothing_when_disabled() {
    // Arrange
    let r = rig_with(&config_with(json!({ "twitchLivenessEnabled": false })), &Helix::new(), false, None, TwitchOptions::default());
    // Act
    r.checker.start();
    r.checker.stop();
    // Assert
    assert!(r.supervisor.calls().is_empty());
}

/// Moves time on after the timer task has had a turn to start its sleep, then lets it run.
async fn pass(d: Duration) {
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(d).await;
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_first_check_runs_15_s_after_start_and_then_every_poll_interval() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(3);
    let r = rig(&helix, false);
    // Act
    r.checker.start();
    pass(Duration::from_secs(14)).await;
    let before = helix.requests_to("https://api.twitch.tv/");
    pass(Duration::from_secs(1)).await;
    let first = helix.requests_to("https://api.twitch.tv/");
    pass(Duration::from_secs(60)).await;
    let second = helix.requests_to("https://api.twitch.tv/");
    r.checker.stop();
    // Assert
    assert_eq!((before, first, second), (0, 1, 2));
}


#[tokio::test]
async fn counts_a_mismatch_when_the_encoder_is_up_and_twitch_is_offline() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(1);
    let r = rig(&helix, true);
    // Act
    r.checker.check().await;
    // Assert
    assert_eq!(r.checker.status().consecutive_mismatches, 1);
}

#[tokio::test]
async fn resets_the_count_when_both_are_streaming() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(1).live();
    let r = rig(&helix, true);
    r.checker.check().await;
    assert_eq!(r.checker.status().consecutive_mismatches, 1);
    // Act
    r.checker.check().await;
    // Assert
    assert_eq!(r.checker.status().consecutive_mismatches, 0);
}

#[tokio::test]
async fn resets_the_count_when_the_encoder_is_down() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(1);
    let r = rig(&helix, false);
    // Act
    r.checker.check().await;
    // Assert
    assert_eq!(r.checker.status().consecutive_mismatches, 0);
}

#[tokio::test]
async fn restarts_the_encoder_at_the_threshold_of_three_mismatches() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(3);
    let r = rig(&helix, true);
    // Act
    r.checker.check().await;
    assert_eq!(r.checker.status().consecutive_mismatches, 1);
    r.checker.check().await;
    assert_eq!(r.checker.status().consecutive_mismatches, 2);
    assert!(control_calls(&r).is_empty());
    r.checker.check().await;
    // Assert
    assert_eq!(r.checker.status().consecutive_mismatches, 0);
    let calls = control_calls(&r);
    assert_eq!(calls.len(), 1);
    let Call::Control { cmd, index, reason, id } = &calls[0] else { unreachable!() };
    assert_eq!((*cmd, *index, id.as_ref()), (ControlCmd::RestartEncoder, None, None));
    assert_eq!(reason.as_deref(), Some("Twitch shows the channel offline"));
    assert_eq!(r.notifier.count(|s| matches!(s, Sent::Mismatch(c) if c == "testchannel")), 1);
    assert_eq!(r.notifier.count(|s| matches!(s, Sent::Restart(c) if c == "testchannel")), 1);
    assert_eq!(r.checker.status().restart_count, 1);
}

#[tokio::test]
async fn names_a_missing_stream_key_in_plain_words_when_the_encoder_cannot_restart() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(3);
    let r = rig(&helix, true);
    r.supervisor.set_control_result(ControlResult { ok: false, error: Some("needs-stream-key: no encoder runs until a reload brings a working key".into()), already_restarting: false });
    // Act
    for _ in 0..3 {
        r.checker.check().await;
    }
    // Assert
    assert_eq!(r.notifier.count(|s| matches!(s, Sent::Restart(_))), 0);
    assert!(r.notifier.criticals().iter().any(|m| m.contains("no stream key is set")));
    assert_eq!(r.checker.status().restart_count, 0);
}

#[tokio::test]
async fn treats_a_supervisor_that_does_not_answer_as_encoder_down() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(1);
    let r = rig(&helix, true);
    r.supervisor.set_status(None);
    // Act
    r.checker.check().await;
    // Assert
    let status = r.checker.status();
    assert_eq!((status.encoder_alive, status.consecutive_mismatches), (Some(false), 0));
}


#[tokio::test]
async fn leaves_the_count_alone_on_an_api_error() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").streams(Ok(HttpResponse::new(500, "")));
    let r = rig(&helix, true);
    // Act
    r.checker.check().await;
    // Assert
    assert_eq!(r.checker.status().consecutive_mismatches, 0);
    assert_eq!(r.checker.status().channel_live, None);
}

#[tokio::test]
async fn leaves_the_count_alone_when_the_request_fails() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").streams(Err(HttpError::other("network error")));
    let r = rig(&helix, true);
    // Act
    r.checker.check().await;
    // Assert
    assert_eq!(r.checker.status().consecutive_mismatches, 0);
}


#[tokio::test]
async fn fetches_a_token_on_the_first_check() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(1);
    let r = rig(&helix, false);
    // Act
    r.checker.check().await;
    // Assert
    let requests = helix.http.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().any(|q| q.url == "https://id.twitch.tv/oauth2/token" && q.method == "POST"));
}

#[tokio::test]
async fn reuses_the_cached_token_for_later_checks() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(2);
    let r = rig(&helix, false);
    // Act
    r.checker.check().await;
    r.checker.check().await;
    // Assert: the first check fetches the token and the streams, the second only the streams
    assert_eq!(helix.http.requests().len(), 3);
    assert_eq!(helix.requests_to("https://id.twitch.tv/"), 1);
}

#[tokio::test]
async fn asks_for_a_new_token_five_minutes_before_the_old_one_expires() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(1).token("tok456").offline(1);
    let r = rig(&helix, false);
    r.checker.check().await;
    // Act
    r.clock.advance(Duration::from_secs(3600 - 5 * 60 - 1));
    r.checker.check().await;
    let before = helix.requests_to("https://id.twitch.tv/");
    r.clock.advance(Duration::from_secs(2));
    helix.offline(1);
    r.checker.check().await;
    // Assert
    assert_eq!((before, helix.requests_to("https://id.twitch.tv/")), (1, 2));
}

#[tokio::test]
async fn refreshes_the_token_on_a_401_and_retries_once() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").streams(Ok(HttpResponse::new(401, ""))).token("tok456").live();
    let r = rig(&helix, false);
    // Act
    r.checker.check().await;
    // Assert
    assert_eq!(helix.http.requests().len(), 4);
    assert_eq!(r.checker.status().channel_live, Some(true));
    let auth: Vec<String> = helix
        .http
        .requests()
        .iter()
        .filter(|q| q.url.starts_with("https://api.twitch.tv/"))
        .map(|q| q.headers.iter().find(|(k, _)| k == "Authorization").unwrap().1.clone())
        .collect();
    assert_eq!(auth, ["Bearer tok123", "Bearer tok456"]);
}


#[tokio::test]
async fn restarts_at_most_once_per_30_min_and_only_alerts_in_between() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(9);
    let r = rig(&helix, true);
    // Act: a restart, then a second mismatch streak inside 30 min
    for _ in 0..6 {
        r.checker.check().await;
    }
    // Assert
    assert_eq!(control_calls(&r).len(), 1);
    assert_eq!(r.notifier.criticals().len(), 1);
    // Act: a third streak after 30 min
    r.clock.advance(HALF_HOUR);
    for _ in 0..3 {
        r.checker.check().await;
    }
    // Assert
    assert_eq!(control_calls(&r).len(), 2);
}

#[tokio::test]
async fn a_third_streak_inside_the_window_sends_no_discord_call_and_goes_to_the_timeline() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(9);
    let r = rig(&helix, true);
    for _ in 0..6 {
        r.checker.check().await;
    }
    let criticals_after_second = r.notifier.criticals().len();
    // Act
    for _ in 0..3 {
        r.checker.check().await;
    }
    // Assert
    assert_eq!(criticals_after_second, 1);
    assert_eq!(r.notifier.criticals().len(), 1);
    assert_eq!(control_calls(&r).len(), 1);
    assert!(r.events.lock().unwrap().iter().any(|m| m.contains("already restarted")));
}

#[tokio::test]
async fn sends_exactly_one_critical_per_30_min_window_across_helix_and_read_back_triggers() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(12);
    let r = rig(&helix, true);
    let discord_calls = || r.notifier.sent().len();

    // Act: window 1 opens with a Helix restart, then four more triggers inside it
    for _ in 0..3 {
        r.checker.check().await; // restart: mismatch + restart notices
    }
    r.checker.handle_frozen().await; // first cap hit: one critical
    for _ in 0..3 {
        r.checker.check().await; // timeline only
    }
    r.checker.handle_frozen().await; // timeline only
    let in_first_window = discord_calls();
    // window 2 opens with a read-back restart, then one Helix streak inside it
    r.clock.advance(HALF_HOUR);
    r.checker.handle_frozen().await; // restart, no Discord notice
    for _ in 0..3 {
        r.checker.check().await; // first cap hit: one critical
    }
    r.checker.handle_frozen().await; // timeline only

    // Assert
    assert_eq!(in_first_window, 3);
    assert_eq!(discord_calls(), 4);
    assert_eq!(r.notifier.criticals().len(), 2);
    assert_eq!(control_calls(&r).len(), 2);
}

#[tokio::test]
async fn a_frozen_read_back_restarts_the_encoder_and_shares_the_30_min_limit() {
    // Arrange
    let r = rig(&Helix::new(), true);
    // Act
    r.checker.handle_frozen().await;
    r.checker.handle_frozen().await;
    // Assert
    let calls = control_calls(&r);
    assert_eq!(calls.len(), 1);
    let Call::Control { cmd, index, reason, id } = &calls[0] else { unreachable!() };
    assert_eq!((*cmd, *index, id.as_ref()), (ControlCmd::RestartEncoder, None, None));
    assert!(reason.as_deref().unwrap().contains("frozen"));
    assert!(r.events.lock().unwrap().iter().any(|m| m.contains("frozen")));
    assert_eq!(r.notifier.criticals().len(), 1);
}

#[tokio::test]
async fn an_unavailable_read_back_only_records_a_timeline_event() {
    // Arrange
    let r = rig(&Helix::new(), true);
    // Act
    r.checker.handle_unavailable("the channel playlist could not be fetched");
    // Assert
    let events = r.events.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert!(events[0].contains("the channel playlist could not be fetched"));
    assert!(control_calls(&r).is_empty());
    assert!(r.notifier.sent().is_empty());
}

#[tokio::test]
async fn keeps_the_30_min_limit_across_a_config_reload() {
    // Arrange: the app passes the same restart clock to every new checker
    let helix = Helix::new();
    let shared = RestartClock::new();
    let first = rig_with(&config(), &helix, true, Some(shared.clone()), TwitchOptions::default());
    first.checker.handle_frozen().await;
    // Act: the cap hit and its critical, then a later hit after another reload
    let second = rig_with(&config(), &helix, true, Some(shared.clone()), TwitchOptions::default());
    second.checker.handle_frozen().await;
    let third = rig_with(&config(), &helix, true, Some(shared.clone()), TwitchOptions::default());
    third.checker.handle_frozen().await;
    // Assert
    let restarts = control_calls(&first).len() + control_calls(&second).len() + control_calls(&third).len();
    let criticals = first.notifier.criticals().len() + second.notifier.criticals().len() + third.notifier.criticals().len();
    assert_eq!((restarts, criticals), (1, 1));
    assert!(shared.last_attempt_at().is_some());
}

#[tokio::test]
async fn a_still_whole_frame_only_records_a_timeline_event() {
    // Arrange
    let r = rig(&Helix::new(), true);
    // Act
    r.checker.handle_still();
    // Assert
    assert_eq!(r.events.lock().unwrap().len(), 1);
    assert!(control_calls(&r).is_empty());
    assert!(r.notifier.sent().is_empty());
}

#[test]
fn runs_no_read_back_without_an_ffmpeg_path() {
    // Arrange
    let r = rig_with(&config(), &Helix::new(), true, None, TwitchOptions { ffmpeg_path: None, ..TwitchOptions::default() });
    // Act + Assert
    assert_eq!(r.checker.status().readback.state, ReadbackState::Off);
}


#[test]
fn runs_a_read_back_when_an_ffmpeg_path_is_given() {
    // Arrange
    let r = rig_with(&config(), &Helix::new(), true, None, TwitchOptions { ffmpeg_path: Some("ffmpeg.exe".into()), ..TwitchOptions::default() });
    // Act + Assert
    assert_eq!(r.checker.status().readback.state, ReadbackState::Ok);
}

#[tokio::test]
async fn a_control_call_from_a_second_checker_inside_the_window_alerts_once_with_the_reason() {
    // Arrange
    let shared = RestartClock::new();
    let helix = Helix::new();
    let r = rig_with(&config(), &helix, true, Some(shared), TwitchOptions::default());
    r.checker.handle_frozen().await;
    // Act
    r.checker.handle_frozen().await;
    // Assert
    assert_eq!(r.notifier.criticals(), ["Twitch shows a frozen picture, and the encoder was already restarted in the last 30 minutes. Check the stream."]);
}


#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Capture {
        self.clone()
    }
}

/// One process-wide capture at TRACE, as in discord.rs: a per-test subscriber can be blinded by tracing's call-site cache.
fn captured_logs() -> &'static Capture {
    static LOGS: OnceLock<Capture> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Capture::default();
        let subscriber = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).with_max_level(tracing::Level::TRACE).finish();
        tracing::subscriber::set_global_default(subscriber).expect("no other test installs a global subscriber");
        logs
    })
}

#[tokio::test]
async fn the_client_secret_and_the_app_token_never_reach_a_log_line() {
    // Arrange
    let logs = captured_logs();
    let (secret, token) = ("SECRET-VALUE-Q7Z", "APP-TOKEN-K3M");
    let helix = Helix::new();
    helix
        .tokens
        .lock()
        .unwrap()
        .extend([json_reply(200, json!({ "access_token": token, "expires_in": 3600 })), Err(HttpError::other(format!("token request failed for {secret}")))]);
    helix.streams(Err(HttpError::other(format!("connection to Helix with {token} and {secret} dropped")))).streams(Ok(HttpResponse::new(401, "")));
    let r = rig_with(&config_with(json!({ "twitchClientSecret": secret })), &helix, true, None, TwitchOptions::default());
    // Act: a failed streams request, then a 401 whose token refresh also fails
    r.checker.check().await;
    r.checker.check().await;
    // Assert
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("Twitch API request failed") && logged.contains("Twitch token request failed"), "{logged}");
    assert!(!logged.contains(secret) && !logged.contains(token), "a credential reached the log");
    let sent: String = r.notifier.sent().iter().map(|s| format!("{s:?}")).collect();
    assert!(!sent.contains(secret) && !sent.contains(token));
}


#[tokio::test]
async fn start_names_both_ways_to_set_the_check_up_when_it_has_nothing_to_run_on() {
    // Arrange: the check is on, with no sign-in and no pasted credentials
    let logs = captured_logs();
    let cfg = config_with(json!({ "twitchClientId": "", "twitchClientSecret": "" }));
    let r = rig_with(&cfg, &Helix::new(), false, None, TwitchOptions::default());

    // Act
    r.checker.start();

    // Assert
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let line = "Twitch liveness checker enabled but missing credentials (connect Twitch in Settings, or enter Client ID, Client Secret and Channel)";
    assert!(logged.contains(line), "{logged}");
}

/// A stored Twitch sign-in for `mychannel` (account 42) on a temp file, with a fake seal.
struct SignIn {
    auth: Arc<TwitchAuth>,
    clock: Arc<TestClock>,
    _dir: tempfile::TempDir,
}

fn sign_in(helix: &Helix, seen_live: bool, lapsed: bool) -> SignIn {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("twitch-auth.json");
    let stored = StoredSignIn {
        login: "mychannel".into(),
        user_id: "42".into(),
        refresh_token_protected: "sealed:OLD".into(),
        seen_live,
        not_seen_warned: false,
        lapsed,
        saved_at: "2026-12-01T10:00:00.000Z".into(),
    };
    store::save(&file, &AuthFile { channel: Some(stored), ..AuthFile::default() }).unwrap();
    let clock = Arc::new(TestClock::new(UNIX_EPOCH + START));
    let notifier: Arc<dyn Notifier> = Arc::new(RecordingNotifier::default());
    let cfg = config_with(json!({}));
    let auth = TwitchAuth::new(AuthDeps {
        http: helix.http.clone(),
        clock: clock.clone(),
        file,
        protect: Arc::new(|s: &str| Ok(format!("sealed:{s}"))),
        unprotect: Arc::new(|s: &str| s.strip_prefix("sealed:").map(str::to_string).ok_or_else(|| "not sealed".to_string())),
        config: Arc::new(move || cfg.clone()),
        save_config: Arc::new(|_| Ok(())),
        notifier: Arc::new(move || notifier.clone()),
        add_event: Arc::new(|_| {}),
    });
    SignIn { auth, clock, _dir: dir }
}

fn no_pasted_credentials() -> Config {
    config_with(json!({ "twitchClientId": "", "twitchClientSecret": "", "twitchChannel": "mychannel" }))
}

fn with_auth(auth: &SignIn) -> TwitchOptions {
    TwitchOptions { auth: Some(auth.auth.clone()), ..TwitchOptions::default() }
}

fn set_uptime(r: &Rig, uptime_s: u64) {
    let mut status = status_with_encoder(true);
    status.encoder.as_mut().unwrap().uptime_s = Some(Some(uptime_s));
    r.supervisor.set_status(Some(status));
}

#[test]
fn is_enabled_with_a_sign_in_and_no_pasted_credentials() {
    // Arrange
    let helix = Helix::new();
    let auth = sign_in(&helix, true, false);

    // Act
    let r = rig_with(&no_pasted_credentials(), &helix, false, None, with_auth(&auth));

    // Assert
    assert!(r.checker.enabled());
}

#[test]
fn is_not_enabled_with_a_lapsed_sign_in_and_no_pasted_credentials() {
    // Arrange
    let helix = Helix::new();
    let auth = sign_in(&helix, true, true);

    // Act
    let r = rig_with(&no_pasted_credentials(), &helix, false, None, with_auth(&auth));

    // Assert
    assert!(!r.checker.enabled());
}

#[tokio::test]
async fn falls_back_to_pasted_credentials_when_the_sign_in_has_lapsed() {
    // Arrange
    let helix = Helix::new();
    helix.token("tok123").offline(1);
    let auth = sign_in(&helix, true, true);
    let r = rig_with(&config(), &helix, true, None, with_auth(&auth));

    // Act
    r.checker.check().await;

    // Assert
    let token_requests: Vec<String> = helix
        .http
        .requests()
        .iter()
        .filter(|q| q.url.starts_with("https://id.twitch.tv/oauth2/token"))
        .map(|q| String::from_utf8(q.body.clone().unwrap_or_default()).unwrap())
        .collect();
    assert_eq!(token_requests.len(), 1);
    assert!(token_requests[0].contains("grant_type=client_credentials"));
    assert_eq!(r.checker.status().consecutive_mismatches, 1);
}

#[tokio::test]
async fn asks_helix_by_user_id_with_the_bundled_client_id() {
    // Arrange
    let helix = Helix::new();
    helix.refreshed("ACCESS").live();
    let auth = sign_in(&helix, true, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth(&auth));

    // Act
    r.checker.check().await;

    // Assert
    let asked: Vec<_> = helix.http.requests().into_iter().filter(|q| q.url.starts_with("https://api.twitch.tv/helix/streams")).collect();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].url.ends_with("?user_id=42"), "{}", asked[0].url);
    let header = |name: &str| asked[0].headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
    assert_eq!(header("Client-ID").as_deref(), Some(CLIENT_ID));
    assert_eq!(header("Authorization").as_deref(), Some("Bearer ACCESS"));
    assert_eq!(r.checker.status().channel_live, Some(true));
}

#[tokio::test]
async fn does_not_count_a_mismatch_before_the_channel_was_seen_live() {
    // Arrange
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(3);
    let auth = sign_in(&helix, false, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth(&auth));

    // Act
    for _ in 0..3 {
        r.checker.check().await;
    }

    // Assert
    assert_eq!(r.checker.status().consecutive_mismatches, 0);
    assert!(control_calls(&r).is_empty());
}

#[tokio::test]
async fn counts_mismatches_once_the_channel_was_seen_live() {
    // Arrange
    let helix = Helix::new();
    helix.refreshed("ACCESS").live().offline(3);
    let auth = sign_in(&helix, false, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth(&auth));

    // Act
    for _ in 0..4 {
        r.checker.check().await;
    }

    // Assert
    assert!(auth.auth.seen_live());
    let restarts = control_calls(&r);
    assert_eq!(restarts.len(), 1);
    assert!(matches!(&restarts[0], Call::Control { cmd: ControlCmd::RestartEncoder, .. }), "{restarts:?}");
}

#[tokio::test]
async fn warns_once_when_the_channel_was_not_seen_live_after_ten_minutes_of_encoder() {
    // Arrange
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(3);
    let auth = sign_in(&helix, false, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth(&auth));
    set_uptime(&r, 599);
    let text = "StreamLoop has not seen mychannel live on Twitch, so the live check can't restart the stream yet. Check that you connected the channel you stream to.";

    // Act
    r.checker.check().await;
    let too_early = r.notifier.alerts().len();
    set_uptime(&r, 600);
    r.checker.check().await;
    r.checker.check().await;

    // Assert
    assert_eq!(too_early, 0);
    assert_eq!(r.events.lock().unwrap().clone(), vec![text.to_string()]);
    assert_eq!(
        r.notifier.alerts(),
        vec![Alert { kind: DiscordKind::Critical, vars: vec![("message".into(), Value::String(text.into()))], level: AlertLevel::Warn }]
    );
}

#[tokio::test]
async fn a_lapsed_sign_in_never_counts_as_offline() {
    // Arrange
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(1);
    helix.tokens.lock().unwrap().push_back(json_reply(400, json!({ "status": 400, "message": "Invalid refresh token" })));
    let auth = sign_in(&helix, true, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth(&auth));
    r.checker.check().await;
    let before = r.checker.status().consecutive_mismatches;

    // Act
    auth.clock.advance(Duration::from_secs(2 * 60 * 60));
    r.checker.check().await;

    // Assert
    assert_eq!(before, 1);
    let status = r.checker.status();
    assert_eq!(status.channel_live, None);
    assert_eq!(status.consecutive_mismatches, 1);
    assert!(control_calls(&r).is_empty());
}

/// The sign-in's account is `mychannel`; the config checks another name, as after a hand edit.
fn config_naming_another_channel() -> Config {
    config_with(json!({ "twitchClientId": "", "twitchClientSecret": "", "twitchChannel": "otherchannel" }))
}

#[tokio::test]
async fn the_alerts_name_the_sign_in_s_channel_while_it_works() {
    // Arrange
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(3);
    let auth = sign_in(&helix, true, false);
    let r = rig_with(&config_naming_another_channel(), &helix, true, None, with_auth(&auth));

    // Act
    for _ in 0..3 {
        r.checker.check().await;
    }

    // Assert
    assert_eq!(r.notifier.sent(), vec![Sent::Mismatch("mychannel".into()), Sent::Restart("mychannel".into())]);
}

#[tokio::test]
async fn the_not_seen_warning_names_the_sign_in_s_channel() {
    // Arrange
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(1);
    let auth = sign_in(&helix, false, false);
    let r = rig_with(&config_naming_another_channel(), &helix, true, None, with_auth(&auth));
    set_uptime(&r, 600);

    // Act
    r.checker.check().await;

    // Assert
    let text = "StreamLoop has not seen mychannel live on Twitch, so the live check can't restart the stream yet. Check that you connected the channel you stream to.";
    assert_eq!(r.events.lock().unwrap().clone(), vec![text.to_string()]);
}

#[tokio::test]
async fn without_a_working_sign_in_the_alerts_name_the_configured_channel() {
    // Arrange: the sign-in for mychannel lapsed, and the pasted credentials check otherchannel
    let helix = Helix::new();
    helix.token("tok123").offline(3);
    let auth = sign_in(&helix, true, true);
    let cfg = config_with(json!({ "twitchChannel": "otherchannel" }));
    let r = rig_with(&cfg, &helix, true, None, with_auth(&auth));

    // Act
    for _ in 0..3 {
        r.checker.check().await;
    }

    // Assert
    assert_eq!(r.notifier.sent(), vec![Sent::Mismatch("otherchannel".into()), Sent::Restart("otherchannel".into())]);
}

#[tokio::test(start_paused = true)]
async fn the_read_back_reads_the_sign_in_s_channel() {
    // Arrange: Twitch's player answers the token query, and no channel has a playlist
    let helix = Helix::new();
    helix.http.respond("https://gql.twitch.tv/", 200, r#"{"data":{"streamPlaybackAccessToken":{"value":"{\"t\":1}","signature":"sig"}}}"#);
    helix.http.respond("https://usher.ttvnw.net/", 404, "not found");
    let auth = sign_in(&helix, true, false);
    let opts = TwitchOptions { ffmpeg_path: Some("ffmpeg.exe".into()), ..with_auth(&auth) };
    let r = rig_with(&config_naming_another_channel(), &helix, true, None, opts);

    // Act: the read-back's first look comes 5 min after the start
    r.checker.start();
    pass(Duration::from_secs(5 * 60)).await;
    r.checker.stop();

    // Assert
    let masters: Vec<String> = helix.http.requests().into_iter().map(|q| q.url).filter(|u| u.starts_with("https://usher.ttvnw.net/")).collect();
    assert_eq!(masters.len(), 1, "{masters:?}");
    assert!(masters[0].contains("/hls/mychannel.m3u8?"), "{}", masters[0]);
}

#[test]
fn reads_the_user_id_from_a_twitch_stream_key() {
    // Arrange
    let keys = ["live_123456_abc", "live__abc", "live_12a_x", "live_123", "live_123_", "abc", ""];

    // Act
    let ids: Vec<Option<String>> = keys.iter().map(|k| stream_key_user_id(k)).collect();

    // Assert
    assert_eq!(ids, vec![Some("123456".to_string()), None, None, None, None, None, None]);
}

const KEY_ELSEWHERE: &str = "StreamLoop is signed in to Twitch as mychannel, but its stream key belongs to another channel, so the live check can't restart the stream. Open Settings, press Disconnect and connect the channel you stream to.";

/// The sign-in (account 42) and the user id the stream key names.
fn with_auth_and_key(auth: &SignIn, key_user_id: &str) -> TwitchOptions {
    TwitchOptions { stream_key_user_id: Some(key_user_id.into()), ..with_auth(auth) }
}

fn warning(text: &str) -> Alert {
    Alert { kind: DiscordKind::Critical, vars: vec![("message".into(), Value::String(text.into()))], level: AlertLevel::Warn }
}

#[tokio::test]
async fn a_stream_key_of_another_channel_never_counts_a_mismatch_even_once_seen_live() {
    // Arrange
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(4);
    let auth = sign_in(&helix, true, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth_and_key(&auth, "99"));

    // Act
    for _ in 0..4 {
        r.checker.check().await;
    }

    // Assert
    assert_eq!(r.checker.status().consecutive_mismatches, 0);
    assert_eq!(r.checker.status().channel_live, Some(false));
    assert!(control_calls(&r).is_empty());
    assert_eq!(r.notifier.sent(), vec![]);
}

#[tokio::test]
async fn a_stream_key_of_another_channel_warns_once_at_the_first_check_with_the_encoder_up() {
    // Arrange: the encoder is down at the first check
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(4);
    let auth = sign_in(&helix, true, false);
    let r = rig_with(&no_pasted_credentials(), &helix, false, None, with_auth_and_key(&auth, "99"));

    // Act
    r.checker.check().await;
    let encoder_down = r.notifier.alerts().len();
    r.supervisor.set_status(Some(status_with_encoder(true)));
    for _ in 0..3 {
        r.checker.check().await;
    }

    // Assert
    assert_eq!(encoder_down, 0);
    assert_eq!(r.events.lock().unwrap().clone(), vec![KEY_ELSEWHERE.to_string()]);
    assert_eq!(r.notifier.alerts(), vec![warning(KEY_ELSEWHERE)]);
}

#[tokio::test]
async fn a_stream_key_of_another_channel_is_the_only_warning() {
    // Arrange: never seen live, and the encoder past its 10 min
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(2);
    let auth = sign_in(&helix, false, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth_and_key(&auth, "99"));
    set_uptime(&r, 600);

    // Act
    r.checker.check().await;
    r.checker.check().await;

    // Assert
    assert_eq!(r.notifier.alerts(), vec![warning(KEY_ELSEWHERE)]);
}

#[tokio::test]
async fn a_stream_key_of_the_signed_in_channel_changes_nothing() {
    // Arrange: not seen live yet, so the first streak is not counted
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(3).live().offline(3);
    let auth = sign_in(&helix, false, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth_and_key(&auth, "42"));

    // Act
    for _ in 0..3 {
        r.checker.check().await;
    }
    let before_the_sighting = control_calls(&r).len();
    for _ in 0..4 {
        r.checker.check().await;
    }

    // Assert
    assert_eq!(before_the_sighting, 0);
    assert_eq!(control_calls(&r).len(), 1);
    assert!(r.notifier.alerts().is_empty());
    assert!(r.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn no_user_id_in_the_stream_key_changes_nothing() {
    // Arrange
    let helix = Helix::new();
    helix.refreshed("ACCESS").offline(3);
    let auth = sign_in(&helix, true, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth(&auth));

    // Act
    for _ in 0..3 {
        r.checker.check().await;
    }

    // Assert
    assert_eq!(control_calls(&r).len(), 1);
    assert!(r.notifier.alerts().is_empty());
}

#[tokio::test]
async fn pasted_credentials_restart_whatever_account_the_stream_key_names() {
    // Arrange: the sign-in lapsed, so the check runs on the pasted credentials
    let helix = Helix::new();
    helix.token("tok123").offline(3);
    let auth = sign_in(&helix, true, true);
    let r = rig_with(&config(), &helix, true, None, with_auth_and_key(&auth, "99"));

    // Act
    for _ in 0..3 {
        r.checker.check().await;
    }

    // Assert
    assert_eq!(control_calls(&r).len(), 1);
    assert!(r.notifier.alerts().is_empty());
}

#[tokio::test]
async fn a_frozen_read_back_restarts_nothing_on_a_stream_key_of_another_channel() {
    // Arrange
    let helix = Helix::new();
    let auth = sign_in(&helix, true, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth_and_key(&auth, "99"));

    // Act
    r.checker.handle_frozen().await;

    // Assert
    assert!(control_calls(&r).is_empty());
    assert!(r.notifier.sent().is_empty());
}

#[tokio::test]
async fn the_sign_in_token_never_reaches_a_log_line() {
    // Arrange
    let logs = captured_logs();
    let token = "SIGN-IN-TOKEN-W4P";
    let helix = Helix::new();
    helix.refreshed(token).streams(Err(HttpError::other(format!("connection to Helix with {token} dropped"))));
    let auth = sign_in(&helix, true, false);
    let r = rig_with(&no_pasted_credentials(), &helix, true, None, with_auth(&auth));

    // Act
    r.checker.check().await;

    // Assert
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("Twitch API request failed"), "{logged}");
    assert!(!logged.contains(token), "the sign-in token reached the log");
}