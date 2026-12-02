//! Signing in to Twitch with the channel's own account, by device code: Twitch hands out a code, the person enters
//! it at twitch.tv/activate, and the sign-in goes to `data\twitch-auth.json` with its refresh token protected. The
//! access token stays in memory. No token or device code reaches a log line, an error text or a reply.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use streamloop_common::config::Config;
use streamloop_common::time::iso;
use tokio::task::JoinHandle;

use crate::api::GetNotifier;
use crate::clock::Clock;
use crate::http::{Http, HttpRequest};
use crate::readback::form_encode;
use crate::twitch::{scrub, AddEvent, REQUEST_TIMEOUT};
use crate::twitch_auth_store::{self as store, AuthFile, StoredSignIn};

/// StreamLoop's own Twitch app, a Public one owned by Streamloopbot. A Public app's Client ID is not a secret.
pub const CLIENT_ID: &str = "zyrti1zjqs4e950w7fphxzocs4f36s";
/// None: Get Streams needs no scope, so the sign-in can do nothing on the channel.
pub const SCOPES: &str = "";
pub const ID_URL: &str = "https://id.twitch.tv";

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// What each `slow_down` adds to the poll interval (RFC 8628).
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);
/// RFC 8628's interval when Twitch names none.
const DEFAULT_INTERVAL_S: u64 = 5;
const FORM: &str = "application/x-www-form-urlencoded;charset=UTF-8";

const NO_ANSWER: &str = "Twitch did not answer. Try again.";
const NO_ANSWER_AFTER_APPROVAL: &str = "Twitch did not answer. Press Connect Twitch to try again.";
const REFUSED: &str = "The sign-in was refused on Twitch.";
const EXPIRED: &str = "The code expired. Press Connect Twitch to get a new one.";
const NOTHING_TO_CONFIRM: &str = "Nothing to confirm.";

/// Protects or unprotects a secret; the same shape as `api::Protect`.
pub type Seal = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
/// Saves a config patch and applies it.
pub type SaveConfig = Arc<dyn Fn(Value) -> Result<(), String> + Send + Sync>;

pub struct AuthDeps {
    pub http: Arc<dyn Http>,
    pub clock: Arc<dyn Clock>,
    /// `ROOT\data\twitch-auth.json`.
    pub file: PathBuf,
    pub protect: Seal,
    pub unprotect: Seal,
    pub config: Arc<dyn Fn() -> Config + Send + Sync>,
    pub save_config: SaveConfig,
    pub notifier: GetNotifier,
    pub add_event: AddEvent,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SignInState {
    SignedOut,
    /// A code is out, waiting to be entered on Twitch.
    Waiting,
    /// Signed in as another account than the channel the config checks; nothing is saved until `confirm`.
    Confirm,
    SignedIn,
    /// Twitch ended the sign-in.
    Lapsed,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignInView {
    pub state: SignInState,
    /// The signed-in account, or in `Confirm` the newly signed-in one.
    pub login: Option<String>,
    /// `Confirm` only: the channel the config checks now.
    pub channel: Option<String>,
    /// `Waiting` only.
    pub user_code: Option<String>,
    /// `Waiting` only.
    pub verification_uri: Option<String>,
    /// `Waiting` only: when the code expires, in ms since the epoch.
    pub expires_at: Option<u64>,
    pub seen_live: bool,
    /// Why the last Connect ended without a sign-in.
    pub error: Option<String>,
}

/// A sign-in Twitch approved, with the account validate named.
struct Approved {
    access_token: String,
    refresh_token: String,
    login: String,
    user_id: String,
}

/// How far a Connect has got.
enum Flow {
    Idle,
    Waiting { user_code: String, verification_uri: String, expires_at: SystemTime },
    Confirm { approved: Approved, channel: String },
}

struct State {
    /// What `data\twitch-auth.json` holds.
    file: AuthFile,
    flow: Flow,
    error: Option<String>,
    /// Moves on whenever a wait ends or is replaced, so a poll task that lost the race finishes nothing.
    generation: u64,
    poll: Option<JoinHandle<()>>,
    /// The stored sign-in's access token, kept in memory only.
    access_token: Option<String>,
}

impl State {
    /// Ends whatever Connect started and stops its poll. Returns a sign-in held for `confirm`, which the caller
    /// keeps or revokes.
    fn end_flow(&mut self) -> Option<Approved> {
        self.generation += 1;
        if let Some(poll) = self.poll.take() {
            poll.abort();
        }
        match std::mem::replace(&mut self.flow, Flow::Idle) {
            Flow::Confirm { approved, .. } => Some(approved),
            _ => None,
        }
    }
}

struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: u64,
}

enum TokenReply {
    Wait,
    SlowDown,
    Refused,
    Expired,
    Tokens { access_token: String, refresh_token: String },
}

pub struct TwitchAuth {
    deps: AuthDeps,
    state: Mutex<State>,
}

impl TwitchAuth {
    /// Starts from the file: signed in, lapsed or signed out. A code that was out before a restart is gone.
    pub fn new(deps: AuthDeps) -> Arc<Self> {
        let file = store::load(&deps.file);
        let state = State { file, flow: Flow::Idle, error: None, generation: 0, poll: None, access_token: None };
        Arc::new(Self { deps, state: Mutex::new(state) })
    }

    pub fn view(&self) -> SignInView {
        view_of(&self.state.lock().unwrap())
    }

    /// Asks Twitch for a code and polls for its approval. A code already out is replaced; when Twitch does not
    /// answer, nothing changes.
    pub async fn connect(self: &Arc<Self>) -> Result<SignInView, String> {
        let code = self.ask_for_code().await.ok_or_else(|| NO_ANSWER.to_string())?;
        let expires_at = self.deps.clock.now() + Duration::from_secs(code.expires_in);
        let (view, held) = {
            let mut st = self.state.lock().unwrap();
            let held = st.end_flow();
            st.error = None;
            st.flow = Flow::Waiting { user_code: code.user_code, verification_uri: code.verification_uri, expires_at };
            let poll = self.clone().poll(st.generation, code.device_code, Duration::from_secs(code.interval), expires_at);
            st.poll = Some(tokio::spawn(poll));
            (view_of(&st), held)
        };
        tracing::info!("Twitch sign-in: waiting for the code to be entered on Twitch");
        if let Some(held) = held {
            revoke(&*self.deps.http, &held.access_token).await;
        }
        Ok(view)
    }

    /// Back to the state before Connect; a sign-in held for `confirm` is revoked.
    pub fn cancel(&self) {
        let held = {
            let mut st = self.state.lock().unwrap();
            if matches!(st.flow, Flow::Idle) {
                return;
            }
            st.end_flow()
        };
        tracing::info!("Twitch sign-in cancelled");
        if let Some(held) = held {
            let http = self.deps.http.clone();
            tokio::spawn(async move { revoke(&*http, &held.access_token).await });
        }
    }

    /// `use_it` keeps the sign-in held in `Confirm` and points the check at its account; otherwise it is revoked
    /// and any earlier sign-in stays as it was.
    pub async fn confirm(self: &Arc<Self>, use_it: bool) -> Result<SignInView, String> {
        let (held, kept) = {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.flow, Flow::Confirm { .. }) {
                return Err(NOTHING_TO_CONFIRM.into());
            }
            let held = st.end_flow().expect("a confirm holds a sign-in");
            let kept = use_it.then(|| self.keep(&mut st, &held));
            (held, kept)
        };
        match kept {
            Some(kept) => self.finish(held, kept).await?,
            None => {
                tracing::info!("Twitch sign-in as another account dropped");
                revoke(&*self.deps.http, &held.access_token).await;
            }
        }
        Ok(self.view())
    }

    /// Revokes the sign-in and forgets it. The check goes off with it unless pasted credentials can run it.
    pub async fn disconnect(&self) -> Result<SignInView, String> {
        let (held, signed_in, token) = {
            let mut st = self.state.lock().unwrap();
            let held = st.end_flow();
            let access_token = st.access_token.take();
            let stored = st.file.channel.clone();
            // After a restart no access token is at hand, so the refresh token is what can be revoked.
            let token = access_token.or_else(|| stored.as_ref().and_then(|s| (self.deps.unprotect)(&s.refresh_token_protected).ok()));
            (held, stored.is_some(), token)
        };
        if let Some(held) = held {
            revoke(&*self.deps.http, &held.access_token).await;
        }
        if !signed_in {
            return Ok(self.view());
        }
        if let Some(token) = token {
            revoke(&*self.deps.http, &token).await;
        }
        self.forget()?;
        let config = (self.deps.config)();
        if config.twitch_client_id.is_empty() || config.twitch_client_secret.is_empty() {
            if let Err(why) = (self.deps.save_config)(json!({ "twitchLivenessEnabled": false })) {
                tracing::warn!(error = %why, "Disconnected from Twitch, but the config save failed");
            }
        }
        tracing::info!("Disconnected from Twitch");
        (self.deps.add_event)("Disconnected from Twitch.");
        Ok(self.view())
    }

    async fn poll(self: Arc<Self>, generation: u64, device_code: String, mut interval: Duration, expires_at: SystemTime) {
        loop {
            tokio::time::sleep(interval).await;
            if self.state.lock().unwrap().generation != generation {
                return;
            }
            if self.deps.clock.now() >= expires_at {
                return self.end_wait(generation, EXPIRED);
            }
            match self.ask_for_tokens(&device_code).await {
                TokenReply::Wait => {}
                TokenReply::SlowDown => interval += SLOW_DOWN_STEP,
                TokenReply::Refused => return self.end_wait(generation, REFUSED),
                TokenReply::Expired => return self.end_wait(generation, EXPIRED),
                TokenReply::Tokens { access_token, refresh_token } => return self.approved(generation, access_token, refresh_token).await,
            }
        }
    }

    /// Locks the state for the poll task of `generation`, or `None` when a later Connect, Cancel or Disconnect has
    /// replaced that wait. The task's own handle is let go first, so ending the flow does not abort the task itself.
    fn own(&self, generation: u64) -> Option<MutexGuard<'_, State>> {
        let mut st = self.state.lock().unwrap();
        if st.generation != generation {
            return None;
        }
        drop(st.poll.take());
        Some(st)
    }

    fn end_wait(&self, generation: u64, why: &str) {
        let Some(mut st) = self.own(generation) else { return };
        st.end_flow();
        st.error = Some(why.to_string());
        drop(st);
        tracing::info!(reason = why, "Twitch sign-in ended without a sign-in");
    }

    /// Twitch sent tokens: keeps them when the account is the channel the config checks (or none is set),
    /// otherwise holds them for `confirm`.
    async fn approved(&self, generation: u64, access_token: String, refresh_token: String) {
        let Some((login, user_id)) = self.validate(&access_token).await else {
            self.end_wait(generation, NO_ANSWER_AFTER_APPROVAL);
            revoke(&*self.deps.http, &access_token).await;
            return;
        };
        let approved = Approved { access_token, refresh_token, login, user_id };
        let channel = (self.deps.config)().twitch_channel;
        let same = channel.is_empty() || channel.eq_ignore_ascii_case(&approved.login);
        let kept = match self.own(generation) {
            None => None,
            Some(mut st) if same => {
                st.end_flow();
                Some(self.keep(&mut st, &approved))
            }
            Some(mut st) => {
                tracing::info!(login = %approved.login, channel = %channel, "Signed in to Twitch as another account than the channel; waiting for a confirm");
                st.flow = Flow::Confirm { approved, channel };
                return;
            }
        };
        match kept {
            Some(kept) => {
                let _ = self.finish(approved, kept).await;
            }
            None => revoke(&*self.deps.http, &approved.access_token).await,
        }
    }

    /// Writes `approved` to the file as the channel's sign-in and makes it the current one. The caller holds the
    /// state lock, so no Cancel or Connect can land between its check and the write.
    fn keep(&self, st: &mut State, approved: &Approved) -> Result<(), String> {
        let kept = self.write_sign_in(st, approved);
        match &kept {
            Ok(()) => st.access_token = Some(approved.access_token.clone()),
            Err(why) => st.error = Some(why.clone()),
        }
        kept
    }

    fn write_sign_in(&self, st: &mut State, approved: &Approved) -> Result<(), String> {
        let sealed = (self.deps.protect)(&approved.refresh_token)
            .map_err(|e| format!("StreamLoop could not protect the Twitch sign-in: {}", scrub(&e, &[&approved.refresh_token])))?;
        let mut file = st.file.clone();
        file.channel = Some(StoredSignIn {
            login: approved.login.clone(),
            user_id: approved.user_id.clone(),
            refresh_token_protected: sealed,
            seen_live: false,
            lapsed: false,
            saved_at: iso(epoch_ms(self.deps.clock.now())),
        });
        store::save(&self.deps.file, &file).map_err(|e| format!("StreamLoop could not save the Twitch sign-in: {e}"))?;
        st.file = file;
        Ok(())
    }

    /// After `keep`: a kept sign-in turns the check on for its account; one that could not be kept is revoked.
    async fn finish(&self, approved: Approved, kept: Result<(), String>) -> Result<(), String> {
        if let Err(why) = kept {
            tracing::error!(error = %why, "Could not keep the Twitch sign-in");
            revoke(&*self.deps.http, &approved.access_token).await;
            return Err(why);
        }
        let login = &approved.login;
        tracing::info!(login = %login, "Signed in to Twitch");
        if let Err(why) = (self.deps.save_config)(json!({ "twitchChannel": login, "twitchLivenessEnabled": true })) {
            tracing::warn!(error = %why, "Signed in to Twitch, but the config save failed");
            self.state.lock().unwrap().error = Some(format!("Signed in, but StreamLoop could not turn the check on: {why}"));
        }
        (self.deps.add_event)(&format!("Connected to Twitch as {login}."));
        Ok(())
    }

    /// Drops the channel's sign-in from the file; the file goes when nothing else is in it.
    fn forget(&self) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        let mut file = st.file.clone();
        file.channel = None;
        let written = if file.other.is_empty() { store::remove(&self.deps.file) } else { store::save(&self.deps.file, &file) };
        written.map_err(|e| format!("StreamLoop could not remove the Twitch sign-in: {e}"))?;
        st.file = file;
        Ok(())
    }

    async fn ask_for_code(&self) -> Option<DeviceCode> {
        let req = form_post("/oauth2/device", &[("client_id", CLIENT_ID), ("scopes", SCOPES)]);
        let res = match self.deps.http.send(req).await {
            Ok(res) => res,
            Err(e) => {
                tracing::warn!(error = %e.message, "Twitch did not answer the request for a sign-in code");
                return None;
            }
        };
        let json = if res.status == 200 { res.json() } else { None };
        let code = json.and_then(|j| {
            Some(DeviceCode {
                device_code: text(&j, "device_code")?,
                user_code: text(&j, "user_code")?,
                verification_uri: text(&j, "verification_uri")?,
                expires_in: j.get("expires_in")?.as_u64()?,
                interval: j.get("interval").and_then(Value::as_u64).unwrap_or(DEFAULT_INTERVAL_S).max(1),
            })
        });
        if code.is_none() {
            tracing::warn!(status = res.status, "Twitch gave no sign-in code");
        }
        code
    }

    async fn ask_for_tokens(&self, device_code: &str) -> TokenReply {
        let form = [("client_id", CLIENT_ID), ("scopes", SCOPES), ("device_code", device_code), ("grant_type", DEVICE_GRANT)];
        let res = match self.deps.http.send(form_post("/oauth2/token", &form)).await {
            Ok(res) => res,
            Err(e) => {
                tracing::debug!(error = %scrub(&e.message, &[device_code]), "Twitch did not answer the sign-in poll");
                return TokenReply::Wait;
            }
        };
        let json = res.json().unwrap_or_default();
        if res.status == 200 {
            if let (Some(access_token), Some(refresh_token)) = (text(&json, "access_token"), text(&json, "refresh_token")) {
                return TokenReply::Tokens { access_token, refresh_token };
            }
            tracing::warn!("Twitch approved the sign-in but sent no tokens");
            return TokenReply::Wait;
        }
        match json.get("message").and_then(Value::as_str) {
            Some("authorization_pending") => TokenReply::Wait,
            Some("slow_down") => TokenReply::SlowDown,
            Some("access_denied") => TokenReply::Refused,
            Some("expired_token") => TokenReply::Expired,
            _ => {
                tracing::debug!(status = res.status, "Twitch answered the sign-in poll with an error");
                TokenReply::Wait
            }
        }
    }

    /// The account the token belongs to, as login and user id; `None` when Twitch does not say.
    async fn validate(&self, access_token: &str) -> Option<(String, String)> {
        let mut req = HttpRequest::get(&format!("{ID_URL}/oauth2/validate"));
        req.headers = vec![("Authorization".into(), format!("OAuth {access_token}"))];
        req.timeout = Some(REQUEST_TIMEOUT);
        let res = match self.deps.http.send(req).await {
            Ok(res) => res,
            Err(e) => {
                tracing::warn!(error = %scrub(&e.message, &[access_token]), "Twitch did not answer the token check");
                return None;
            }
        };
        let json = if res.status == 200 { res.json() } else { None };
        let account = json.and_then(|j| Some((text(&j, "login")?, text(&j, "user_id")?)));
        if account.is_none() {
            tracing::warn!(status = res.status, "Twitch did not name the signed-in account");
        }
        account
    }
}

/// Best effort: a failure is logged and otherwise ignored.
async fn revoke(http: &dyn Http, token: &str) {
    match http.send(form_post("/oauth2/revoke", &[("client_id", CLIENT_ID), ("token", token)])).await {
        Ok(res) if res.status == 200 => tracing::debug!("Revoked a Twitch token"),
        Ok(res) => tracing::warn!(status = res.status, "Twitch did not revoke the token"),
        Err(e) => tracing::warn!(error = %scrub(&e.message, &[token]), "Could not revoke the Twitch token"),
    }
}

fn form_post(path: &str, pairs: &[(&str, &str)]) -> HttpRequest {
    let mut req = HttpRequest::get(&format!("{ID_URL}{path}"));
    req.method = "POST".into();
    req.headers = vec![("content-type".into(), FORM.into())];
    req.body = Some(form_encode(pairs).into_bytes());
    req.timeout = Some(REQUEST_TIMEOUT);
    req
}

fn text(json: &Value, key: &str) -> Option<String> {
    json.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn epoch_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn view_of(st: &State) -> SignInView {
    let stored = st.file.channel.as_ref();
    let mut view = SignInView {
        state: match stored {
            Some(s) if s.lapsed => SignInState::Lapsed,
            Some(_) => SignInState::SignedIn,
            None => SignInState::SignedOut,
        },
        login: stored.map(|s| s.login.clone()),
        channel: None,
        user_code: None,
        verification_uri: None,
        expires_at: None,
        seen_live: stored.is_some_and(|s| s.seen_live),
        error: st.error.clone(),
    };
    match &st.flow {
        Flow::Idle => {}
        Flow::Waiting { user_code, verification_uri, expires_at } => {
            view.state = SignInState::Waiting;
            view.user_code = Some(user_code.clone());
            view.verification_uri = Some(verification_uri.clone());
            view.expires_at = Some(epoch_ms(*expires_at));
        }
        Flow::Confirm { approved, channel } => {
            view.state = SignInState::Confirm;
            view.login = Some(approved.login.clone());
            view.channel = Some(channel.clone());
        }
    }
    view
}
