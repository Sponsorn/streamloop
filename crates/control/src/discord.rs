//! The Discord webhook notifier: templates, the 5 s batch window, criticals sent at once, the 429 wait, and the
//! alerts held back while Discord cannot be reached, sent as one summary once it answers.
//! The webhook URL is a secret, so nothing here puts it in a log line or an error message.

use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use streamloop_common::config::ordered::Value as Json;
use streamloop_common::config::{Discord, DiscordEvents, DiscordTemplates};
use streamloop_common::time::iso;

use crate::clock::Clock;
pub use crate::events::AlertLevel as Level;
use crate::events::{Alert, DiscordKind};
use crate::http::{Http, HttpError, HttpErrorKind, HttpRequest};

/// A template variable: a string or a number.
pub type AlertVar = serde_json::Value;

const BATCH_WINDOW: Duration = Duration::from_secs(5);
const RATE_LIMIT_DEFAULT_WAIT: Duration = Duration::from_secs(10);
const RATE_LIMIT_MAX_WAIT: Duration = Duration::from_secs(30);
const POST_TIMEOUT: Duration = Duration::from_secs(30);
/// Held-back alerts the summary keeps; later ones are only counted.
const HELD_MAX: usize = 25;
/// Discord's limit on an embed's description, counted in UTF-16 units, never fewer than Discord's own count.
const DESCRIPTION_MAX: usize = 4096;
/// The waits between tries of the held-back summary; the last one repeats.
const HELD_RETRY: [Duration; 4] = [Duration::from_secs(30), Duration::from_secs(60), Duration::from_secs(120), Duration::from_secs(300)];

const COLOR_INFO: f64 = 3_447_003.0;
const COLOR_WARN: f64 = 16_776_960.0;
const COLOR_ERROR: f64 = 15_158_332.0;

#[derive(Debug, Clone, PartialEq)]
pub struct EmbedField {
    pub name: String,
    pub value: String,
    pub inline: Option<bool>,
}

/// What the Twitch checks, the event bridge and the landing send through.
#[async_trait]
pub trait Notifier: Send + Sync {
    async fn notify_critical(&self, message: &str);
    async fn notify_event(&self, alert: Alert);
    async fn notify_twitch_mismatch(&self, channel: &str);
    async fn notify_twitch_restart(&self, channel: &str);
    async fn send(&self, content: &str, level: Level, fields: Option<Vec<EmbedField>>);
    /// Sends the held-back summary, if any, and whatever is batched now, and waits for the posts to finish.
    async fn flush(&self);
}

/// `{name}` (ASCII letters, digits and underscore) is replaced by its variable; an unknown name stays as written.
pub fn render_template(template: &str, vars: &[(String, AlertVar)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let name_len = after.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
        if name_len > 0 && after.as_bytes().get(name_len) == Some(&b'}') {
            let name = &after[..name_len];
            match vars.iter().rev().find(|(k, _)| k == name) {
                Some((_, v)) => out.push_str(&var_text(v)),
                None => {
                    out.push('{');
                    out.push_str(name);
                    out.push('}');
                }
            }
            rest = &after[name_len + 1..];
        } else {
            out.push('{');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn var_text(v: &AlertVar) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(u)) => u.to_string(),
            _ => n.as_f64().map_or_else(|| n.to_string(), |f| f.to_string()),
        },
        other => other.to_string(),
    }
}

fn format_uptime(ms: u64) -> String {
    let s = ms / 1000;
    let (h, m) = (s / 3600, s % 3600 / 60);
    if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {}s", s % 60)
    } else {
        format!("{s}s")
    }
}

/// `Number.prototype.toFixed(1)`: a tie rounds up, where Rust's formatter rounds it to even.
fn to_fixed_1(v: f64) -> String {
    let t = v * 10.0;
    if t.fract() == 0.5 {
        format!("{:.1}", t.ceil() / 10.0)
    } else {
        format!("{v:.1}")
    }
}

fn memory_field(total: u64, free: u64) -> EmbedField {
    const GIB: f64 = 1_073_741_824.0;
    let used = total.saturating_sub(free) as f64;
    let total = total as f64;
    let percent = if total > 0.0 { (used / total * 100.0 + 0.5).floor() } else { 0.0 };
    EmbedField { name: "RAM".into(), value: format!("{}/{} GB ({percent}%)", to_fixed_1(used / GIB), to_fixed_1(total / GIB)), inline: Some(true) }
}

/// Total and free physical memory in bytes.
#[cfg(windows)]
pub(crate) fn system_memory() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: an all-zero MEMORYSTATUSEX is a valid value, and the call needs only its length field set.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `status` is a live, correctly sized struct.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return (0, 0);
    }
    (status.ullTotalPhys, status.ullAvailPhys)
}

#[cfg(not(windows))]
pub(crate) fn system_memory() -> (u64, u64) {
    (0, 0)
}

fn priority(l: Level) -> u8 {
    match l {
        Level::Info => 0,
        Level::Warn => 1,
        Level::Error => 2,
    }
}

fn higher(a: Level, b: Level) -> Level {
    if priority(b) > priority(a) {
        b
    } else {
        a
    }
}

fn emoji(l: Level) -> &'static str {
    match l {
        Level::Info => "\u{2139}\u{FE0F}",
        Level::Warn => "\u{26A0}\u{FE0F}",
        Level::Error => "\u{1F6A8}",
    }
}

fn template_for(t: &DiscordTemplates, kind: DiscordKind) -> &str {
    match kind {
        DiscordKind::Error => &t.error,
        DiscordKind::Skip => &t.skip,
        DiscordKind::Recovery => &t.recovery,
        DiscordKind::Critical => &t.critical,
        DiscordKind::Resume => &t.resume,
        DiscordKind::StreamDrop => &t.stream_drop,
        DiscordKind::StreamRestart => &t.stream_restart,
        DiscordKind::OutputFrozen => &t.output_frozen,
        DiscordKind::TwitchMismatch => &t.twitch_mismatch,
        DiscordKind::TwitchRestart => &t.twitch_restart,
    }
}

fn toggle(e: &DiscordEvents, kind: DiscordKind) -> bool {
    match kind {
        DiscordKind::Error => e.error,
        DiscordKind::Skip => e.skip,
        DiscordKind::Recovery => e.recovery,
        DiscordKind::Critical => e.critical,
        DiscordKind::Resume => e.resume,
        DiscordKind::StreamDrop => e.stream_drop,
        DiscordKind::StreamRestart => e.stream_restart,
        DiscordKind::OutputFrozen => e.output_frozen,
        DiscordKind::TwitchMismatch => e.twitch_mismatch,
        DiscordKind::TwitchRestart => e.twitch_restart,
    }
}

fn text(t: &str) -> Json {
    Json::String(t.to_string())
}

fn field_json(f: &EmbedField) -> Json {
    let mut o = vec![("name".to_string(), text(&f.name)), ("value".into(), text(&f.value))];
    if let Some(inline) = f.inline {
        o.push(("inline".into(), Json::Bool(inline)));
    }
    Json::Object(o)
}

/// A transport error's message can carry the request URL, so only its kind is logged.
fn failure_kind(e: &HttpError) -> String {
    match &e.kind {
        HttpErrorKind::Timeout => "timeout".into(),
        HttpErrorKind::Connect { code } => format!("connect {code}"),
        HttpErrorKind::NoAnswer => "no answer".into(),
        HttpErrorKind::Other => "request failed".into(),
    }
}

/// The `retry-after` wait as Node reads it with `parseFloat`: a leading number, a missing header meaning 10 s,
/// anything unreadable or negative meaning none. Capped so a hostile value cannot hold up exit.
fn retry_wait(header: Option<&str>) -> Duration {
    let Some(raw) = header.filter(|h| !h.is_empty()) else { return RATE_LIMIT_DEFAULT_WAIT };
    let secs = parse_float_prefix(raw);
    if secs.is_nan() || secs <= 0.0 {
        return Duration::ZERO;
    }
    Duration::try_from_secs_f64(secs.min(RATE_LIMIT_MAX_WAIT.as_secs_f64())).unwrap_or(RATE_LIMIT_MAX_WAIT)
}

/// `parseFloat`: the longest leading decimal number, NaN when there is none.
fn parse_float_prefix(raw: &str) -> f64 {
    let t = raw.trim_start();
    let b = t.as_bytes();
    let mut i = 0;
    if matches!(b.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let int = digits(i);
    i += int;
    let mut frac = 0;
    if b.get(i) == Some(&b'.') {
        frac = digits(i + 1);
        if int > 0 || frac > 0 {
            i += 1 + frac;
        }
    }
    if int == 0 && frac == 0 {
        return f64::NAN;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let exp = digits(j);
        if exp > 0 {
            i = j + exp;
        }
    }
    t[..i].parse().unwrap_or(f64::NAN)
}

struct Queued {
    content: String,
    level: Level,
    fields: Option<Vec<EmbedField>>,
    /// When it was queued, the time the summary shows for a held-back alert.
    at_ms: u64,
}

#[derive(Default)]
struct Batch {
    queue: Vec<Queued>,
    /// Bumped by every flush; a timer armed under an older number does nothing.
    generation: u64,
    timer_armed: bool,
}

struct Inner {
    discord: Discord,
    version: String,
    uptime_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    http: Arc<dyn Http>,
    clock: Arc<dyn Clock>,
    batch: Mutex<Batch>,
    /// Held across a post and its 429 wait, so `flush` waits for a send already under way. Every change to the
    /// held-back alerts happens under it too.
    sending: tokio::sync::Mutex<()>,
    held: HeldBack,
}

pub struct DiscordNotifier {
    inner: Arc<Inner>,
}

/// Alerts whose post got no answer, kept in memory for one summary once Discord answers.
/// A config save's new notifier takes over the same store.
#[derive(Clone, Default)]
pub struct HeldBack(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    alerts: Vec<Queued>,
    /// Alerts past `HELD_MAX`: counted, not kept.
    more: usize,
    /// The highest level held, the counted alerts included.
    highest: Option<Level>,
    first_failed_ms: u64,
    last_failed_ms: u64,
    /// The newest notifier on this store, which the retries post through.
    owner: Weak<Inner>,
    retrying: bool,
}

impl Held {
    fn is_empty(&self) -> bool {
        self.alerts.is_empty() && self.more == 0
    }

    fn clear(&mut self) {
        self.alerts.clear();
        self.more = 0;
        self.highest = None;
    }
}

impl HeldBack {
    fn lock(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Posted {
    Delivered,
    /// No answer (no connection, a timeout, a connection that closed before Discord answered) or Discord's own
    /// server error: worth trying again.
    Unavailable,
    /// A 429, after its wait.
    RateLimited,
    /// Discord refused it, or the request failed another way, such as one that could not be built: the same post
    /// would fail again.
    Refused,
}

impl DiscordNotifier {
    pub fn new(
        discord: Discord,
        version: &str,
        uptime_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
        http: Arc<dyn Http>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self::new_sharing(discord, version, uptime_ms, http, clock, HeldBack::default())
    }

    /// A notifier on `held`, which it takes over from the one before it.
    pub fn new_sharing(
        discord: Discord,
        version: &str,
        uptime_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
        http: Arc<dyn Http>,
        clock: Arc<dyn Clock>,
        held: HeldBack,
    ) -> Self {
        let inner = Arc::new(Inner {
            discord,
            version: version.into(),
            uptime_ms,
            http,
            clock,
            batch: Mutex::new(Batch::default()),
            sending: tokio::sync::Mutex::new(()),
            held: held.clone(),
        });
        held.lock().owner = Arc::downgrade(&inner);
        Self { inner }
    }
}

/// Retries the held-back summary through the store's newest notifier until nothing is held.
async fn retry_held(held: HeldBack) {
    for step in 0.. {
        tokio::time::sleep(HELD_RETRY[step.min(HELD_RETRY.len() - 1)]).await;
        let owner = held.lock().owner.upgrade();
        if let Some(owner) = owner {
            let _sending = owner.sending.lock().await;
            owner.send_now(Vec::new()).await;
        }
        let mut h = held.lock();
        if h.is_empty() || h.owner.strong_count() == 0 {
            h.retrying = false;
            return;
        }
    }
}

fn stamp(ms: u64) -> String {
    format!("<t:{}:T>", ms / 1000)
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn cut_line(n: usize) -> String {
    format!("\n\u{2026}and {n} more. See the timeline in StreamLoop.")
}

/// One line per alert with its time, cut to Discord's limit, and a last line counting what was cut.
fn summary_text(alerts: &[Queued], total: usize, first_ms: u64, last_ms: u64) -> String {
    let when = if first_ms / 1000 == last_ms / 1000 { format!("at {}", stamp(first_ms)) } else { format!("from {} to {}", stamp(first_ms), stamp(last_ms)) };
    let what = if total == 1 { "this alert" } else { "these alerts" };
    let mut text = format!("StreamLoop could not reach Discord {when}, so it held back {what}:");
    let mut shown = 0;
    for a in alerts {
        let line = format!("\n{} {} {}", emoji(a.level), stamp(a.at_ms), a.content);
        let after = total - shown - 1;
        let room = if after > 0 { utf16_len(&cut_line(after)) } else { 0 };
        if utf16_len(&text) + utf16_len(&line) + room > DESCRIPTION_MAX {
            break;
        }
        text.push_str(&line);
        shown += 1;
    }
    if shown < total {
        text.push_str(&cut_line(total - shown));
    }
    text
}

impl Inner {
    fn enabled(&self) -> bool {
        !self.discord.webhook_url.is_empty()
    }

    fn footer_text(&self, extra: Option<String>) -> String {
        let mut parts = Vec::new();
        parts.push(format!("Uptime: {}", format_uptime((self.uptime_ms)())));
        parts.push(format!("v{}", self.version));
        let footer = parts.join(" | ");
        match extra {
            Some(x) => format!("{x} | {footer}"),
            None => footer,
        }
    }

    fn now_ms(&self) -> u64 {
        self.clock.now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
    }

    /// The webhook body of a batch.
    fn body(&self, messages: &[Queued]) -> Json {
        let highest = messages.iter().map(|m| m.level).fold(Level::Info, higher);
        let batched = messages.len() > 1;
        let description = messages
            .iter()
            .map(|m| if batched { format!("{} {}", emoji(m.level), m.content) } else { m.content.clone() })
            .collect::<Vec<_>>()
            .join("\n\n");
        let footer_extra = batched.then(|| format!("{} events", messages.len()));
        let fields = messages.first().filter(|_| !batched).and_then(|m| m.fields.as_ref());
        self.embed_body(highest, description, footer_extra, fields)
    }

    /// The webhook body of the held-back summary.
    fn summary_body(&self, alerts: &[Queued], more: usize, highest: Level, first_ms: u64, last_ms: u64) -> Json {
        let total = alerts.len() + more;
        let footer_extra = (total > 1).then(|| format!("{total} events"));
        self.embed_body(highest, summary_text(alerts, total, first_ms, last_ms), footer_extra, None)
    }

    /// The webhook body in Node's key order.
    fn embed_body(&self, highest: Level, description: String, footer_extra: Option<String>, fields: Option<&Vec<EmbedField>>) -> Json {
        let color = match highest {
            Level::Info => COLOR_INFO,
            Level::Warn => COLOR_WARN,
            Level::Error => COLOR_ERROR,
        };
        let mut embed = vec![
            ("title".to_string(), Json::String(format!("{} StreamLoop", emoji(highest)))),
            ("description".into(), Json::String(description)),
            ("color".into(), Json::Number(color)),
            ("timestamp".into(), Json::String(iso(self.now_ms()))),
            ("footer".into(), Json::Object(vec![("text".into(), Json::String(self.footer_text(footer_extra)))])),
        ];
        if let Some(fields) = fields {
            embed.push(("fields".into(), Json::Array(fields.iter().map(field_json).collect())));
        }

        let mut body = vec![("embeds".to_string(), Json::Array(vec![Json::Object(embed)]))];
        if !self.discord.bot_name.is_empty() {
            body.push(("username".into(), text(&self.discord.bot_name)));
        }
        if !self.discord.avatar_url.is_empty() {
            body.push(("avatar_url".into(), text(&self.discord.avatar_url)));
        }
        if highest == Level::Error && !self.discord.role_ping.is_empty() {
            body.push(("content".into(), Json::String(format!("<@&{}>", self.discord.role_ping))));
        }
        Json::Object(body)
    }

    async fn post(&self, body: Json) -> Posted {
        let req = HttpRequest {
            method: "POST".into(),
            url: self.discord.webhook_url.clone(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: Some(body.to_compact().into_bytes()),
            timeout: Some(POST_TIMEOUT),
            max_body: None,
        };
        match self.http.send(req).await {
            Ok(res) if res.status == 429 => {
                let wait = retry_wait(res.header("retry-after"));
                tracing::warn!(retry_after_ms = wait.as_millis() as u64, "Discord rate limited, waiting");
                tokio::time::sleep(wait).await;
                Posted::RateLimited
            }
            Ok(res) if (200..300).contains(&res.status) => Posted::Delivered,
            Ok(res) => {
                tracing::error!(status = res.status, "Discord webhook failed");
                if res.status >= 500 {
                    Posted::Unavailable
                } else {
                    Posted::Refused
                }
            }
            Err(e) => {
                tracing::error!(cause = failure_kind(&e), "Discord webhook error");
                match e.kind {
                    HttpErrorKind::Timeout | HttpErrorKind::Connect { .. } | HttpErrorKind::NoAnswer => Posted::Unavailable,
                    HttpErrorKind::Other => Posted::Refused,
                }
            }
        }
    }

    async fn flush(&self) {
        let _sending = self.sending.lock().await;
        let messages = {
            let mut b = self.batch.lock().unwrap();
            b.generation += 1;
            b.timer_armed = false;
            std::mem::take(&mut b.queue)
        };
        self.send_now(messages).await;
    }

    /// The held-back summary first, then `messages`, which are held untried while the summary fails. Called under `sending`.
    async fn send_now(&self, messages: Vec<Queued>) {
        if !self.enabled() {
            self.held.lock().clear();
            return;
        }
        let holding = !self.held.lock().is_empty();
        if holding && !self.deliver_held().await {
            self.hold(messages);
            return;
        }
        if messages.is_empty() {
            return;
        }
        if self.post(self.body(&messages)).await == Posted::Unavailable {
            self.hold(messages);
        }
    }

    /// Posts the held-back summary. False when the alerts are still held: Discord did not answer, or rate limited it.
    async fn deliver_held(&self) -> bool {
        let (alerts, more, highest, first_ms, last_ms) = {
            let mut h = self.held.lock();
            (std::mem::take(&mut h.alerts), h.more, h.highest.unwrap_or(Level::Info), h.first_failed_ms, h.last_failed_ms)
        };
        let posted = self.post(self.summary_body(&alerts, more, highest, first_ms, last_ms)).await;
        let count = alerts.len() + more;
        let mut h = self.held.lock();
        match posted {
            Posted::Delivered | Posted::Refused => {
                if posted == Posted::Delivered {
                    tracing::info!(alerts = count, "Sent the Discord alerts held back while Discord could not be reached");
                } else {
                    tracing::warn!(alerts = count, "Discord refused the held-back alerts, so they are dropped");
                }
                h.clear();
                true
            }
            Posted::Unavailable | Posted::RateLimited => {
                h.alerts = alerts;
                if posted == Posted::Unavailable {
                    h.last_failed_ms = self.now_ms();
                }
                false
            }
        }
    }

    /// Keeps `messages` for the summary, and starts the retries unless they run already.
    fn hold(&self, messages: Vec<Queued>) {
        if messages.is_empty() {
            return;
        }
        let now = self.now_ms();
        let mut h = self.held.lock();
        if h.is_empty() {
            h.first_failed_ms = now;
        }
        h.last_failed_ms = now;
        for m in messages {
            h.highest = Some(h.highest.map_or(m.level, |l| higher(l, m.level)));
            if h.alerts.len() < HELD_MAX {
                h.alerts.push(m);
            } else {
                h.more += 1;
            }
        }
        if !h.retrying {
            h.retrying = true;
            tokio::spawn(retry_held(self.held.clone()));
        }
    }

    async fn enqueue(self: &Arc<Self>, content: &str, level: Level, fields: Option<Vec<EmbedField>>) {
        if !self.enabled() {
            return;
        }
        let arm = {
            let mut b = self.batch.lock().unwrap();
            b.queue.push(Queued { content: content.into(), level, fields, at_ms: self.now_ms() });
            if level == Level::Error || b.timer_armed {
                None
            } else {
                b.timer_armed = true;
                Some(b.generation)
            }
        };
        if level == Level::Error {
            self.flush().await;
        } else if let Some(generation) = arm {
            let me = Arc::clone(self);
            tokio::spawn(async move {
                tokio::time::sleep(BATCH_WINDOW).await;
                let current = me.batch.lock().unwrap().generation == generation;
                if current {
                    me.flush().await;
                }
            });
        }
    }
}

#[async_trait]
impl Notifier for DiscordNotifier {
    async fn notify_critical(&self, message: &str) {
        let d = &self.inner.discord;
        if !d.events.critical {
            return;
        }
        let content = render_template(&d.templates.critical, &[("message".into(), message.into())]);
        let (total, free) = system_memory();
        let fields = vec![EmbedField { name: "Status".into(), value: message.into(), inline: Some(false) }, memory_field(total, free)];
        self.inner.enqueue(&content, Level::Error, Some(fields)).await;
    }

    async fn notify_event(&self, alert: Alert) {
        let d = &self.inner.discord;
        if !toggle(&d.events, alert.kind) {
            return;
        }
        let content = render_template(template_for(&d.templates, alert.kind), &alert.vars);
        self.inner.enqueue(&content, alert.level, None).await;
    }

    async fn notify_twitch_mismatch(&self, channel: &str) {
        let d = &self.inner.discord;
        if !d.events.twitch_mismatch {
            return;
        }
        let content = render_template(&d.templates.twitch_mismatch, &[("channel".into(), channel.into())]);
        self.inner.enqueue(&content, Level::Warn, None).await;
    }

    async fn notify_twitch_restart(&self, channel: &str) {
        let d = &self.inner.discord;
        if !d.events.twitch_restart {
            return;
        }
        let content = render_template(&d.templates.twitch_restart, &[("channel".into(), channel.into())]);
        self.inner.enqueue(&content, Level::Info, None).await;
    }

    async fn send(&self, content: &str, level: Level, fields: Option<Vec<EmbedField>>) {
        self.inner.enqueue(content, level, fields).await;
    }

    async fn flush(&self) {
        self.inner.flush().await;
    }
}

/// The notifier of the current config. A config save sets a new one, and whatever holds this reaches it.
#[derive(Clone)]
pub struct CurrentNotifier(Arc<std::sync::RwLock<Arc<dyn Notifier>>>);

impl CurrentNotifier {
    pub fn new(first: Arc<dyn Notifier>) -> Self {
        Self(Arc::new(std::sync::RwLock::new(first)))
    }

    pub fn get(&self) -> Arc<dyn Notifier> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(&self, next: Arc<dyn Notifier>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = next;
    }
}

#[async_trait]
impl Notifier for CurrentNotifier {
    async fn notify_critical(&self, message: &str) {
        self.get().notify_critical(message).await;
    }

    async fn notify_event(&self, alert: Alert) {
        self.get().notify_event(alert).await;
    }

    async fn notify_twitch_mismatch(&self, channel: &str) {
        self.get().notify_twitch_mismatch(channel).await;
    }

    async fn notify_twitch_restart(&self, channel: &str) {
        self.get().notify_twitch_restart(channel).await;
    }

    async fn send(&self, content: &str, level: Level, fields: Option<Vec<EmbedField>>) {
        self.get().send(content, level, fields).await;
    }

    async fn flush(&self) {
        self.get().flush().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_reads_like_parse_float_and_is_capped() {
        let secs = |h: Option<&str>| retry_wait(h).as_secs_f64();
        assert_eq!(secs(None), 10.0);
        assert_eq!(secs(Some("2abc")), 2.0);
        assert_eq!(secs(Some(" 1.5")), 1.5);
        assert_eq!(secs(Some("-3")), 0.0);
        assert_eq!(secs(Some("abc")), 0.0);
        assert_eq!(secs(Some("3600")), 30.0);
        assert_eq!(secs(Some("1e300")), 30.0);
    }

    #[test]
    fn to_fixed_rounds_a_tie_up_like_javascript() {
        assert_eq!(to_fixed_1(8.25), "8.3");
        assert_eq!(to_fixed_1(8.24), "8.2");
    }

    #[test]
    fn memory_field_reads_used_over_total_with_a_percentage() {
        // Arrange
        let gib = 1_073_741_824u64;
        // Act
        let f = memory_field(16 * gib, 4 * gib);
        // Assert
        assert_eq!((f.name.as_str(), f.value.as_str(), f.inline), ("RAM", "12.0/16.0 GB (75%)", Some(true)));
    }
}
