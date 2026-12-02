//! Signing in to Twitch with the channel's own account, by device code: Twitch hands out a code, the person enters
//! it at twitch.tv/activate, and the sign-in goes to `data\twitch-auth.json` with its refresh token protected. The
//! access token stays in memory. No token or device code reaches a log line, an error text or a reply.
//!
//! The sign-in is kept alive by refreshing the access token 5 min before it expires and validating it every hour.
//! Twitch's refresh tokens work once, so one refresh runs at a time and its new refresh token is saved before the new
//! access token is used. A refresh Twitch refuses lapses the sign-in, once, with an alert.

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
use crate::events::{Alert, AlertLevel, DiscordKind};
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
/// A cached access token is refreshed once it has this little left.
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);
/// Twitch asks apps that keep a sign-in to validate it at start and hourly.
const VALIDATE_EVERY: Duration = Duration::from_secs(60 * 60);
/// For the refresh request alone: Twitch has rotated the refresh token by the time it answers, so an answer given up
/// on lapses the sign-in at the next refresh.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

const NO_ANSWER: &str = "Twitch did not answer. Try again.";
const NO_ANSWER_AFTER_APPROVAL: &str = "Twitch did not answer. Press Connect Twitch to try again.";
const REFUSED: &str = "The sign-in was refused on Twitch.";
const EXPIRED: &str = "The code expired. Press Connect Twitch to get a new one.";
const NOT_FINISHED: &str = "The sign-in did not finish on Twitch. Press Connect Twitch to get a new code.";
pub(crate) const NOTHING_TO_CONFIRM: &str = "Nothing to confirm.";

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
    expires_at: SystemTime,
}

struct Token {
    value: String,
    expires_at: SystemTime,
}

/// How far a Connect has got.
enum Flow {
    Idle,
    Waiting { user_code: String, verification_uri: String, expires_at: SystemTime },
    Confirm { approved: Approved, channel: String },
}

struct State {
    /// What `data\twitch-auth.json` holds. After a failed write it holds what the file should, and the next write
    /// carries it.
    file: AuthFile,
    flow: Flow,
    error: Option<String>,
    /// Moves on whenever a wait ends or is replaced, so a poll task that lost the race finishes nothing.
    generation: u64,
    poll: Option<JoinHandle<()>>,
    /// The stored sign-in's access token, kept in memory only.
    access_token: Option<Token>,
    /// The warning that the stream key streams to another account went out for this sign-in.
    key_warned: bool,
}

impl State {
    fn working(&self) -> Option<&StoredSignIn> {
        self.file.channel.as_ref().filter(|s| !s.lapsed)
    }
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
    /// Any other 400: the code is no good.
    Failed,
    Tokens { access_token: String, refresh_token: String, expires_in: u64 },
}

/// What validate said about a token.
enum Checked {
    Account { login: String, user_id: String },
    /// A 401: the token is dead.
    Rejected,
    NoAnswer,
}

enum Refreshed {
    Token(String),
    /// No answer, an answer that is no use, or no working sign-in; nothing changed.
    Nothing,
    /// Twitch refused, and the sign-in of `login` is now lapsed.
    Lapsed { login: String },
}

/// A token Twitch handed to the poll that no sign-in keeps yet. Dropped, it is revoked from a task of its own, so a
/// poll that a Cancel, Connect or Disconnect aborts at any await leaves no working token behind.
struct Unkept {
    http: Arc<dyn Http>,
    token: Option<String>,
}

impl Unkept {
    fn token(&self) -> &str {
        self.token.as_deref().unwrap_or_default()
    }

    fn keep(mut self) -> String {
        self.token.take().unwrap_or_default()
    }
}

impl Drop for Unkept {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            revoke_later(self.http.clone(), token);
        }
    }
}

pub struct TwitchAuth {
    deps: AuthDeps,
    state: Mutex<State>,
    /// Held across a whole refresh, so a second caller waits and then finds the new token.
    refreshing: tokio::sync::Mutex<()>,
    /// The hourly validate.
    keep_alive: Mutex<Option<JoinHandle<()>>>,
}

impl TwitchAuth {
    /// Starts from the file: signed in, lapsed or signed out. A code that was out before a restart is gone.
    pub fn new(deps: AuthDeps) -> Arc<Self> {
        let file = store::load(&deps.file);
        let state = State { file, flow: Flow::Idle, error: None, generation: 0, poll: None, access_token: None, key_warned: false };
        Arc::new(Self { deps, state: Mutex::new(state), refreshing: tokio::sync::Mutex::new(()), keep_alive: Mutex::new(None) })
    }

    pub fn view(&self) -> SignInView {
        view_of(&self.state.lock().unwrap())
    }

    /// A stored sign-in that has not lapsed.
    pub fn is_working(&self) -> bool {
        self.state.lock().unwrap().working().is_some()
    }

    pub fn user_id(&self) -> Option<String> {
        self.state.lock().unwrap().file.channel.as_ref().map(|s| s.user_id.clone())
    }

    /// The stored sign-in's login.
    pub fn channel(&self) -> Option<String> {
        self.state.lock().unwrap().file.channel.as_ref().map(|s| s.login.clone())
    }

    /// `None` unless the sign-in works and a token is at hand or a refresh gets one. The caller treats `None` as
    /// "can't tell", never as offline.
    pub async fn access_token(self: &Arc<Self>) -> Option<String> {
        self.token(true).await
    }

    /// Helix answered 401 with `token`: it is dropped if it is still the cached one, so the next caller refreshes.
    pub fn token_rejected(&self, token: &str) {
        let mut st = self.state.lock().unwrap();
        if st.access_token.as_ref().is_some_and(|t| t.value == token) {
            st.access_token = None;
        }
    }

    pub fn seen_live(&self) -> bool {
        self.state.lock().unwrap().file.channel.as_ref().is_some_and(|s| s.seen_live)
    }

    /// Saves that the check saw the channel live on this sign-in; only the first sighting writes the file.
    pub fn mark_seen_live(&self) {
        let mut st = self.state.lock().unwrap();
        if !st.file.channel.as_ref().is_some_and(|s| !s.seen_live) {
            return;
        }
        match self.change_stored(&mut st, |s| s.seen_live = true) {
            Ok(()) => tracing::info!("Saw the channel live on Twitch"),
            Err(e) => tracing::warn!(error = %e, "Saw the channel live on Twitch, but could not save it"),
        }
    }

    /// True once per stored sign-in. The flag is saved with it, so a restart does not warn again.
    pub fn take_not_seen_warning(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        if !st.working().is_some_and(|s| !s.not_seen_warned) {
            return false;
        }
        if let Err(e) = self.change_stored(&mut st, |s| s.not_seen_warned = true) {
            tracing::warn!(error = %e, "StreamLoop could not save that the not-seen-live warning went out");
        }
        true
    }

    /// True once per sign-in in this process.
    pub fn take_key_warning(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.working().is_none() || st.key_warned {
            return false;
        }
        st.key_warned = true;
        true
    }

    /// Validates now and then every hour, until `stop`.
    pub fn start(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            loop {
                match me.upgrade() {
                    Some(auth) => auth.check_sign_in().await,
                    None => return,
                }
                tokio::time::sleep(VALIDATE_EVERY).await;
            }
        });
        if let Some(old) = self.keep_alive.lock().unwrap().replace(task) {
            old.abort();
        }
    }

    pub fn stop(&self) {
        if let Some(task) = self.keep_alive.lock().unwrap().take() {
            task.abort();
        }
    }

    /// Waits for a refresh under way to save its new refresh token, at most as long as its request may take, so an
    /// exit does not lose a token Twitch has already rotated.
    pub async fn settle(&self) {
        let _ = tokio::time::timeout(REFRESH_TIMEOUT, self.refreshing.lock()).await;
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
            revoke_later(self.deps.http.clone(), held.access_token);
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
    pub async fn disconnect(self: &Arc<Self>) -> Result<SignInView, String> {
        let (held, signed_in) = {
            let mut st = self.state.lock().unwrap();
            st.error = None;
            (st.end_flow(), st.file.channel.is_some())
        };
        if let Some(held) = held {
            revoke(&*self.deps.http, &held.access_token).await;
        }
        if !signed_in {
            return Ok(self.view());
        }
        // Twitch revokes access tokens only, so a refresh gets one when none is in memory. Without one the sign-in is
        // forgotten unrevoked, and a lapse found here alerts no one.
        let token = self.token(false).await;
        self.forget()?;
        if let Some(token) = token {
            revoke(&*self.deps.http, &token).await;
        }
        if !has_pasted_credentials(&(self.deps.config)()) {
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
                TokenReply::Failed => return self.end_wait(generation, NOT_FINISHED),
                TokenReply::Tokens { access_token, refresh_token, expires_in } => {
                    let token = Unkept { http: self.deps.http.clone(), token: Some(access_token) };
                    let expires_at = self.deps.clock.now() + Duration::from_secs(expires_in);
                    return self.approved(generation, token, refresh_token, expires_at).await;
                }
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
    /// otherwise holds them for `confirm`. A token that ends in neither is revoked as `token` drops.
    async fn approved(&self, generation: u64, token: Unkept, refresh_token: String, expires_at: SystemTime) {
        let Checked::Account { login, user_id } = self.validate(token.token()).await else {
            return self.end_wait(generation, NO_ANSWER_AFTER_APPROVAL);
        };
        let channel = (self.deps.config)().twitch_channel;
        let same = channel.is_empty() || channel.eq_ignore_ascii_case(&login);
        let (approved, kept) = {
            let Some(mut st) = self.own(generation) else { return };
            let approved = Approved { access_token: token.keep(), refresh_token, login, user_id, expires_at };
            if !same {
                tracing::info!(login = %approved.login, channel = %channel, "Signed in to Twitch as another account than the channel; waiting for a confirm");
                st.flow = Flow::Confirm { approved, channel };
                return;
            }
            st.end_flow();
            let kept = self.keep(&mut st, &approved);
            (approved, kept)
        };
        let _ = self.finish(approved, kept).await;
    }

    /// Writes `approved` to the file as the channel's sign-in and makes it the current one. The caller holds the
    /// state lock, so no Cancel or Connect can land between its check and the write.
    fn keep(&self, st: &mut State, approved: &Approved) -> Result<(), String> {
        let kept = self.write_sign_in(st, approved);
        match &kept {
            Ok(()) => {
                st.access_token = Some(Token { value: approved.access_token.clone(), expires_at: approved.expires_at });
                st.key_warned = false;
            }
            Err(why) => st.error = Some(why.clone()),
        }
        kept
    }

    fn write_sign_in(&self, st: &mut State, approved: &Approved) -> Result<(), String> {
        let sealed = (self.deps.protect)(&approved.refresh_token)
            .map_err(|e| format!("StreamLoop could not protect the Twitch sign-in: {}", scrub(&e, &[&approved.refresh_token])))?;
        let mut file = st.file.clone();
        // Reconnecting the same account, after a lapse most often, keeps what the check learned about it.
        let (seen_live, not_seen_warned) = match &file.channel {
            Some(old) if old.user_id == approved.user_id => (old.seen_live, old.not_seen_warned),
            _ => (false, false),
        };
        file.channel = Some(StoredSignIn {
            login: approved.login.clone(),
            user_id: approved.user_id.clone(),
            refresh_token_protected: sealed,
            seen_live,
            not_seen_warned,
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
        st.access_token = None;
        Ok(())
    }

    /// Changes the stored sign-in and writes the file. Memory keeps the change when the write fails.
    fn change_stored(&self, st: &mut State, change: impl FnOnce(&mut StoredSignIn)) -> std::io::Result<()> {
        let Some(stored) = st.file.channel.as_mut() else { return Ok(()) };
        change(stored);
        stored.saved_at = iso(epoch_ms(self.deps.clock.now()));
        store::save(&self.deps.file, &st.file)
    }

    /// The cached access token while the sign-in works and the token has more than 5 min left.
    fn cached(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        let token = st.access_token.as_ref()?;
        let fresh = st.working().is_some() && self.deps.clock.now() + REFRESH_MARGIN < token.expires_at;
        fresh.then(|| token.value.clone())
    }

    /// `access_token`, minus the lapse alert for `disconnect`. The refresh runs on its own task holding `refreshing`, so a
    /// caller dropped mid-way cannot lose Twitch's answer, whose refresh token is then the only one that works.
    async fn token(self: &Arc<Self>, report_lapse: bool) -> Option<String> {
        if let Some(token) = self.cached() {
            return Some(token);
        }
        if !self.is_working() {
            return None;
        }
        let me = self.clone();
        let task = tokio::spawn(async move {
            let refreshed = {
                let _one = me.refreshing.lock().await;
                // A caller that waited here finds the token the previous holder got.
                match me.cached() {
                    Some(token) => Refreshed::Token(token),
                    None => me.refresh().await,
                }
            };
            match refreshed {
                Refreshed::Token(token) => Some(token),
                Refreshed::Nothing => None,
                Refreshed::Lapsed { login } => {
                    if report_lapse {
                        me.report_lapse(&login).await;
                    }
                    None
                }
            }
        });
        task.await.unwrap_or(None)
    }

    /// Trades the stored refresh token for new tokens. The caller holds `refreshing`.
    async fn refresh(&self) -> Refreshed {
        let sealed = match self.state.lock().unwrap().working() {
            Some(stored) => stored.refresh_token_protected.clone(),
            None => return Refreshed::Nothing,
        };
        let refresh_token = match (self.deps.unprotect)(&sealed) {
            Ok(token) => token,
            Err(why) => {
                tracing::error!(error = %why, "StreamLoop could not read the stored Twitch sign-in");
                return self.lapse(&sealed);
            }
        };
        let form = [("client_id", CLIENT_ID), ("grant_type", "refresh_token"), ("refresh_token", refresh_token.as_str())];
        let mut req = form_post("/oauth2/token", &form);
        req.timeout = Some(REFRESH_TIMEOUT);
        let res = match self.deps.http.send(req).await {
            Ok(res) => res,
            Err(e) => {
                tracing::warn!(error = %scrub(&e.message, &[&refresh_token]), "Twitch did not answer the sign-in refresh");
                return Refreshed::Nothing;
            }
        };
        if matches!(res.status, 400 | 401) {
            tracing::warn!(status = res.status, "Twitch refused to refresh the sign-in");
            return self.lapse(&sealed);
        }
        let json = if res.status == 200 { res.json() } else { None };
        let Some((access_token, new_refresh_token, expires_in)) = json.as_ref().and_then(tokens_in) else {
            tracing::warn!(status = res.status, "Twitch sent no tokens for the sign-in refresh");
            return Refreshed::Nothing;
        };
        let sealed_new = match (self.deps.protect)(&new_refresh_token) {
            Ok(sealed) => sealed,
            Err(e) => {
                let why = scrub(&e, &[&new_refresh_token, &access_token]);
                tracing::error!(error = %why, "StreamLoop could not protect the refreshed Twitch sign-in");
                return Refreshed::Nothing;
            }
        };
        let mut st = self.state.lock().unwrap();
        if st.working().map(|s| s.refresh_token_protected.as_str()) != Some(sealed.as_str()) {
            // A Disconnect or a new sign-in replaced this one while Twitch answered.
            revoke_later(self.deps.http.clone(), access_token);
            return Refreshed::Nothing;
        }
        if let Err(e) = self.change_stored(&mut st, |s| s.refresh_token_protected = sealed_new) {
            tracing::error!(error = %e, "StreamLoop could not save the refreshed Twitch sign-in");
            return Refreshed::Nothing;
        }
        st.access_token = Some(Token { value: access_token.clone(), expires_at: self.deps.clock.now() + Duration::from_secs(expires_in) });
        drop(st);
        tracing::info!("Refreshed the Twitch sign-in");
        Refreshed::Token(access_token)
    }

    /// Marks the sign-in whose refresh token is `sealed` as lapsed, unless it is gone or lapsed already.
    fn lapse(&self, sealed: &str) -> Refreshed {
        let mut st = self.state.lock().unwrap();
        let login = match st.working() {
            Some(stored) if stored.refresh_token_protected == sealed => stored.login.clone(),
            _ => return Refreshed::Nothing,
        };
        st.access_token = None;
        if let Err(e) = self.change_stored(&mut st, |s| s.lapsed = true) {
            tracing::error!(error = %e, "StreamLoop could not save that the Twitch sign-in lapsed");
        }
        Refreshed::Lapsed { login }
    }

    async fn report_lapse(&self, login: &str) {
        let text = lapse_text(login, has_pasted_credentials(&(self.deps.config)()));
        tracing::warn!("{text}");
        (self.deps.add_event)(&text);
        let alert = Alert { kind: DiscordKind::Critical, vars: vec![("message".into(), Value::String(text))], level: AlertLevel::Warn };
        (self.deps.notifier)().notify_event(alert).await;
    }

    /// Validate: a token Twitch calls dead is dropped and refreshed, and a renamed channel is followed.
    async fn check_sign_in(self: &Arc<Self>) {
        let Some(token) = self.access_token().await else { return };
        match self.validate(&token).await {
            Checked::Account { login, user_id } => self.follow_rename(&login, &user_id),
            Checked::Rejected => {
                self.token_rejected(&token);
                self.access_token().await;
            }
            Checked::NoAnswer => {}
        }
    }

    fn follow_rename(&self, login: &str, user_id: &str) {
        {
            let mut st = self.state.lock().unwrap();
            // Another user id means a new sign-in replaced this one while validate ran.
            let from = match st.file.channel.as_ref() {
                Some(stored) if stored.user_id == user_id && stored.login != login => stored.login.clone(),
                _ => return,
            };
            tracing::info!(from = %from, to = %login, "The Twitch channel was renamed");
            if let Err(e) = self.change_stored(&mut st, |s| s.login = login.to_string()) {
                tracing::warn!(error = %e, "StreamLoop could not save the renamed Twitch channel");
            }
        }
        if let Err(why) = (self.deps.save_config)(json!({ "twitchChannel": login })) {
            tracing::warn!(error = %why, "The Twitch channel was renamed, but the config save failed");
        }
    }

    /// `scrub` against the access tokens in memory.
    fn scrub_held(&self, text: &str) -> String {
        let st = self.state.lock().unwrap();
        let cached = st.access_token.as_ref().map_or("", |t| t.value.as_str());
        let held = match &st.flow {
            Flow::Confirm { approved, .. } => approved.access_token.as_str(),
            _ => "",
        };
        scrub(text, &[cached, held])
    }

    async fn ask_for_code(&self) -> Option<DeviceCode> {
        let req = form_post("/oauth2/device", &[("client_id", CLIENT_ID), ("scopes", SCOPES)]);
        let res = match self.deps.http.send(req).await {
            Ok(res) => res,
            Err(e) => {
                tracing::warn!(error = %self.scrub_held(&e.message), "Twitch did not answer the request for a sign-in code");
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
            if let Some((access_token, refresh_token, expires_in)) = tokens_in(&json) {
                return TokenReply::Tokens { access_token, refresh_token, expires_in };
            }
            tracing::warn!("Twitch approved the sign-in but sent no tokens");
            return TokenReply::Wait;
        }
        match json.get("message").and_then(Value::as_str) {
            Some("authorization_pending") => TokenReply::Wait,
            Some("slow_down") => TokenReply::SlowDown,
            Some("access_denied") => TokenReply::Refused,
            Some("expired_token") => TokenReply::Expired,
            message if res.status == 400 => {
                tracing::warn!(message = %scrub(message.unwrap_or_default(), &[device_code]), "Twitch ended the sign-in poll");
                TokenReply::Failed
            }
            _ => {
                tracing::debug!(status = res.status, "Twitch answered the sign-in poll with an error");
                TokenReply::Wait
            }
        }
    }

    /// The account the token belongs to, as login and user id.
    async fn validate(&self, access_token: &str) -> Checked {
        let mut req = HttpRequest::get(&format!("{ID_URL}/oauth2/validate"));
        req.headers = vec![("Authorization".into(), format!("OAuth {access_token}"))];
        req.timeout = Some(REQUEST_TIMEOUT);
        let res = match self.deps.http.send(req).await {
            Ok(res) => res,
            Err(e) => {
                tracing::warn!(error = %scrub(&e.message, &[access_token]), "Twitch did not answer the token check");
                return Checked::NoAnswer;
            }
        };
        let json = if res.status == 200 { res.json() } else { None };
        match json.and_then(|j| Some((text(&j, "login")?, text(&j, "user_id")?))) {
            Some((login, user_id)) => Checked::Account { login, user_id },
            None => {
                tracing::warn!(status = res.status, "Twitch did not name the signed-in account");
                if res.status == 401 { Checked::Rejected } else { Checked::NoAnswer }
            }
        }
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

/// `revoke` on a task of its own, so an abort of the caller cannot cut it short.
fn revoke_later(http: Arc<dyn Http>, token: String) {
    // Without a runtime the process is going down, and the token dies on its own within hours.
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move { revoke(&*http, &token).await });
    }
}

/// A token reply's access token, refresh token and lifetime in seconds; no lifetime counts as expired.
fn tokens_in(json: &Value) -> Option<(String, String, u64)> {
    let expires_in = json.get("expires_in").and_then(Value::as_u64).unwrap_or(0);
    Some((text(json, "access_token")?, text(json, "refresh_token")?, expires_in))
}

fn has_pasted_credentials(config: &Config) -> bool {
    !config.twitch_client_id.is_empty() && !config.twitch_client_secret.is_empty()
}

fn lapse_text(channel: &str, pasted_credentials: bool) -> String {
    if pasted_credentials {
        format!("The Twitch sign-in for {channel} ended. The live check runs on your own Twitch app until you press Connect Twitch in Settings.")
    } else {
        format!(
            "The Twitch sign-in for {channel} ended, so StreamLoop can't see whether the channel is live. Open StreamLoop, go to Settings and press Connect Twitch."
        )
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
