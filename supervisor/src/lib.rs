//! The supervisor, one mode of streamloop.exe (from spike 5, Notion: "Spike 5: supervisor (Rust)"). The control loop owns all state;
//! the API, downloader, resolves, pumps and encoder progress reach it over one channel.

mod api;
mod cache_info;
mod config;
mod launch;
pub use launch::retry_without_breakaway;
mod logs;
mod media;
mod overlay;
mod procs;
mod rules;
mod watchdog;
mod ytdlp;

use config::Settings;
use logs::Logs;
use media::{Input, Live, Queue, Shared};
use streamloop_common::paths::Layout as Paths;
use streamloop_common::time::{iso, iso_now, unix_ms};
use rules::{secs, ticks, Ladder, Seam, Source, Span, BASE, FRAME};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use watchdog::{Detect, Heal, Verdict};
use ytdlp::{Entry, Resolved, Ytdlp};


/// The wall-clock time of a monotonic instant, as an ISO string.
fn iso_at(t: Instant) -> String {
    let now = Instant::now();
    let ms = if t >= now { unix_ms() + (t - now).as_millis() as u64 } else { unix_ms().saturating_sub((now - t).as_millis() as u64) };
    iso(ms)
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn watchdog_cfg(s: &Settings) -> media::WatchdogCfg {
    media::WatchdogCfg { freeze_s: s.freeze_seconds, silence_s: s.silence_seconds }
}


pub const PORT: u16 = 4417;
pub const TOKEN_PORT: u16 = 4416;

/// Test knobs, honoured only with --debug-faults.
#[derive(Default)]
pub struct Dev {
    url_ttl: Option<u64>,
    refresh_margin: Option<u64>,
    limit_rate: Option<String>,
    start: usize,
    max_videos: usize,
    hours: Option<f64>,
}

pub struct Args {
    paths: Paths,
    config: PathBuf,
    /// Dev override for local MediaMTX: replaces ingest and key.
    target: Option<String>,
    debug_faults: bool,
    /// Test knobs: a second supervisor beside the production one needs other ports.
    api_port: u16,
    token_port: u16,
    dev: Dev,
}

const DEV_FLAGS: [&str; 8] = ["url-ttl-s", "url-refresh-margin-s", "limit-rate", "start", "max-videos", "hours", "api-port", "token-port"];
const FLAGS: [&str; 5] = ["root", "config", "data", "target", "debug-faults"];

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let opt = |name: &str| argv.iter().position(|a| a == &format!("--{name}")).and_then(|i| argv.get(i + 1)).cloned();
    let num = |name: &str| -> Result<Option<f64>, String> { opt(name).map(|v| v.parse::<f64>().map_err(|_| format!("--{name} {v}: not a number"))).transpose() };
    if let Some(a) = argv.iter().filter_map(|a| a.strip_prefix("--")).find(|a| !FLAGS.contains(a) && !DEV_FLAGS.contains(a)) {
        return Err(format!("unknown flag --{a}"));
    }
    let debug_faults = argv.iter().any(|a| a == "--debug-faults");
    if let Some(d) = DEV_FLAGS.iter().find(|d| opt(d).is_some()).filter(|_| !debug_faults) {
        return Err(format!("--{d} is a test flag and needs --debug-faults"));
    }
    let port = |name: &str, default: u16| -> Result<u16, String> { opt(name).map_or(Ok(default), |v| v.parse::<u16>().map_err(|_| format!("--{name} {v}: not a port"))) };
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let root = match opt("root") {
        Some(r) => cwd.join(r),
        // streamloop.exe sits in ROOT
        None => std::env::current_exe().ok().and_then(|e| Some(e.parent()?.to_path_buf())).ok_or("cannot find the install root; pass --root")?,
    };
    let mut paths = Paths::new(&root);
    if let Some(d) = opt("data") {
        paths.data = cwd.join(d);
    }
    Ok(Args {
        config: opt("config").map_or(paths.config.clone(), |c| cwd.join(c)),
        paths,
        target: opt("target"),
        debug_faults,
        api_port: port("api-port", PORT)?,
        token_port: port("token-port", TOKEN_PORT)?,
        dev: Dev {
            url_ttl: num("url-ttl-s")?.map(|v| v as u64),
            refresh_margin: num("url-refresh-margin-s")?.map(|v| v as u64),
            limit_rate: opt("limit-rate"),
            start: num("start")?.unwrap_or(0.0) as usize,
            max_videos: num("max-videos")?.unwrap_or(0.0) as usize,
            hours: num("hours")?,
        },
    })
}

/// Exit code for a config.json the supervisor will not run with; 2 is only ever "port taken".
const CONFIG_REFUSED_EXIT: i32 = 3;

/// Bind before anything else: a duplicate launch must exit 2 before it reads config.json, prunes
/// logs, touches the cache or starts a thread or child, all of which the live instance owns.
/// A refused config.json is a critical `config-refused` event (Node tails it) and exit 3.
fn bind_then_settings(args: &Args, port: u16, tx: Sender<Msg>, snapshot: api::Snapshot, cache: api::Snapshot) -> Result<Settings, i32> {
    if let Err(e) = api::serve(port, args.debug_faults, tx, snapshot, cache) {
        logs::echo(&mut std::io::stderr().lock(), &format!("streamloop supervisor: {e}"));
        return Err(2);
    }
    read_settings(args).map_err(|e| {
        logs::echo(&mut std::io::stderr().lock(), &format!("streamloop supervisor: {e}"));
        let logs = Logs::new(args.paths.data.join("logs"), "");
        let _ = std::fs::create_dir_all(&logs.dir);
        logs.event("critical", "config-refused", json!({"reason": e}));
        CONFIG_REFUSED_EXIT
    })
}

/// Startup and POST /reload read the config the same way.
fn read_settings(args: &Args) -> Result<Settings, String> {
    // --target brings its own key; the protected one is not needed.
    let mut s = config::load(&args.config, &|b: &str| if args.target.is_some() { Ok(String::new()) } else { streamloop_common::secret::unprotect(b) })?;
    if let Some(t) = &args.target {
        let (ingest, key) = t.rsplit_once('/').filter(|(_, k)| !k.is_empty()).ok_or("--target must end in /<key>")?;
        (s.ingest_url, s.stream_key) = (ingest.into(), key.into());
    }
    media::encoder_args("rtmp://x/y", &s.encoder, &watchdog_cfg(&s))?;
    Ok(s)
}

/// Reads a plain key from stdin and returns its DPAPI blob.
fn protect_stdin() -> Result<String, String> {
    let mut key = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut key).map_err(|e| format!("cannot read stdin: {e}"))?;
    let key = key.trim();
    if key.is_empty() {
        return Err("no stream key on stdin".into());
    }
    streamloop_common::secret::protect(key)
}

#[derive(Debug, PartialEq)]
enum PlaylistAction {
    /// The first list: load it and resume from state.json.
    Load,
    /// Replace the playing list and jump to the video the reload asked for (0 by default).
    Switch,
    /// Superseded by a later reload, or the list already playing.
    Drop,
}

/// `loaded` is the id the playing list came from, `wanted` the id the settings ask for.
fn playlist_action(first: bool, loaded: &str, fetched: &str, wanted: &str) -> PlaylistAction {
    if fetched != wanted {
        PlaylistAction::Drop
    } else if first {
        PlaylistAction::Load
    } else if fetched == loaded {
        PlaylistAction::Drop
    } else {
        PlaylistAction::Switch
    }
}

#[derive(Debug, PartialEq)]
struct KeyReload {
    /// Shown in /status as streamKeyProblem until a reload brings a working key.
    problem: Option<String>,
    /// (level, kind) to log, once per streak of unusable keys.
    event: Option<(&'static str, &'static str)>,
    start_encoder: bool,
}

/// `waiting`: no encoder runs because of the key; `had_problem`: the last key was unusable too.
fn key_after_reload(waiting: bool, had_problem: bool, ready: Result<(), (&'static str, String)>) -> KeyReload {
    match ready {
        Ok(()) => KeyReload { problem: None, event: None, start_encoder: waiting },
        Err((kind, reason)) => KeyReload { problem: Some(reason), event: (!waiting && !had_problem).then_some(("warn", kind)), start_encoder: false },
    }
}

/// The top of /status: state, why (for the states that wait on something), and the key problem.
fn status_head(stopping: bool, waiting_for_key: bool, key_problem: Option<&str>, playlist_problem: Option<&str>, ever_played: bool, recovering: bool) -> Value {
    let (state, reason) = if stopping {
        ("stopping", None)
    } else if waiting_for_key {
        ("needs-stream-key", key_problem)
    } else if playlist_problem.is_some() {
        ("waiting-for-playlist", playlist_problem)
    } else if !ever_played {
        ("starting", None)
    } else if recovering {
        ("recovering", None)
    } else {
        ("playing", None)
    };
    json!({"state": state, "reason": reason, "streamKeyProblem": key_problem})
}

#[derive(Debug, PartialEq)]
struct PlaylistFailure {
    /// Fetch again through the breaker: only the first list, a switch keeps the old one.
    refetch: bool,
    /// Event level, once per failure streak of the first list.
    event: Option<&'static str>,
}

fn playlist_failure(first: bool, streak: bool) -> PlaylistFailure {
    match (first, streak) {
        (true, false) => PlaylistFailure { refetch: true, event: Some("critical") },
        (true, true) => PlaylistFailure { refetch: true, event: None },
        (false, _) => PlaylistFailure { refetch: false, event: Some("warn") },
    }
}

fn encoder_log_line(logs: &Logs, generation: u64, line: &str) {
    logs.process("encoder", generation, &format!("{} [gen {generation}] {line}\n", iso_now()));
}

/// `-progress` keys become EncProgress; every other line goes to encoder.log redacted (at `-v info`
/// that includes the output URL), and a detector line also goes on as Msg::Detect.
fn encoder_stderr_line(logs: &Logs, tx: &Sender<Msg>, generation: u64, line: &str, out_us: &mut Option<String>, speed: &mut String) {
    let t = line.trim();
    match t.split_once('=') {
        Some(("out_time_us", v)) => *out_us = Some(v.to_string()),
        Some(("speed", v)) => *speed = v.trim().to_string(),
        Some(("progress", _)) => {
            if let Some(us) = out_us.as_ref().and_then(|u| u.parse::<i64>().ok()) {
                // The 10 s CPU row (Ctl::sample_cpu) fills the last four columns; these leave them empty.
                logs.csv("encoder", &[unix_ms().to_string(), us.to_string(), speed.clone(), generation.to_string(), String::new(), String::new(), String::new(), String::new()]);
                let _ = tx.send(Msg::EncProgress { generation, media: us as f64 / 1e6, speed: speed.trim_end_matches('x').trim().parse().ok() });
            }
        }
        Some((k, _)) if k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {}
        _ if !t.is_empty() => {
            encoder_log_line(logs, generation, t);
            if let Some(d) = watchdog::parse_line(t) {
                let _ = tx.send(Msg::Detect { generation, d });
            }
        }
        _ => {}
    }
}


#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Purpose {
    Play,
    Refresh,
    Size,
    /// A breaker probe (or the bot-check fault): only its outcome matters.
    Probe,
    /// A second URL for the video on air, kept for a fast retry.
    Spare,
}

pub enum Msg {
    /// `id` names the jump's video; when the list has it, it wins over `index`.
    Control { cmd: String, index: Option<i64>, id: Option<String>, reason: Option<String>, reply: Sender<Result<Value, String>> },
    Fault { kind: String, count: Option<u32>, reply: Sender<Result<Value, String>> },
    Shutdown,
    /// `playlist`: the list to go to, among the configured ones. `index` and `id`: where in it to start.
    Reload { playlist: Option<String>, index: Option<usize>, id: Option<String>, reply: Sender<Result<Value, String>> },
    /// The playlist id it was fetched for, so a superseded fetch is dropped.
    Playlist(String, Result<Vec<Entry>, String>),
    /// A configured list other than the one asked for, on its way into the ring.
    ExtraList(String, Result<Vec<Entry>, String>),
    /// `id` guards against a playlist switch while the call ran: indexes then mean other videos.
    Resolved { index: usize, id: String, purpose: Purpose, result: Result<Resolved, String> },
    FeederExit { seq: u64, code: Option<i32>, frames: u64 },
    EncProgress { generation: u64, media: f64, speed: Option<f64> },
    Detect { generation: u64, d: Detect },
    /// `percent`, `speed_bps` and `eta_s` are of the stream coming in, `part` of `parts`.
    DlProgress { index: usize, percent: f64, speed_bps: Option<f64>, eta_s: Option<u64>, part: u32, parts: u32 },
    /// `format`: yt-dlp's format ids, `137+140` for video and audio merged.
    /// `info`: the finished file's streams, read with ffmpeg.
    Downloaded { index: usize, id: String, ok: bool, cancelled: bool, bytes: u64, ms: u128, reason: String, client: String, used_token: bool, format: String, info: Option<cache_info::FileInfo> },
    /// The streams of a file adopted at start, read with ffmpeg.
    Probed { id: String, info: Option<cache_info::FileInfo> },
    /// An ingest probe's answer; `outage` names the encoder outage it was sent for.
    Ingest { outage: u64, up: bool },
}

enum Job {
    Size(usize, String),
    /// index, id, cancel, player client list for this try, whether it asks for 720p or more
    Download(usize, String, Arc<AtomicBool>, String, bool),
}


struct Video {
    entry: Entry,
    bytes: Option<u64>,
    /// A lookup for it has answered; if `bytes` is still unknown, YouTube gives no size and it downloads without one.
    looked_up: bool,
    on_disk: bool,
    disk_bytes: u64,
    /// Tries in this download round, one per entry of `rules::download_clients`.
    dl_attempts: u32,
    dl_failed: bool,
    /// When a video whose round failed is tried again; until then it stays `dl_failed`.
    dl_retry_at: Option<Instant>,
    /// Already counted toward `dl_fail_streak`, so its later rounds do not add to it.
    dl_counted: bool,
    /// A client in this round answered but offered nothing from 720p up.
    hd_missing: bool,
    /// This round takes the best each client offers, since the last one found nothing from 720p up.
    below_720p: bool,
    skipped: bool,
    retries: u32,
}

impl Video {
    fn of(entry: Entry) -> Video {
        Video { entry, bytes: None, looked_up: false, on_disk: false, disk_bytes: 0, dl_attempts: 0, dl_failed: false, dl_retry_at: None, dl_counted: false, hd_missing: false, below_720p: false, skipped: false, retries: 0 }
    }
}

/// A second resolved URL for the video on air, so a retry skips yt-dlp and the site's wait.
struct Spare {
    index: usize,
    id: String,
    r: Resolved,
    at: Instant,
}

/// When a URL expires: the dev `--url-ttl-s` counted from the resolve, else the URL's own.
fn expire_of(r: &Resolved, at: Instant, ttl: Option<u64>, now_s: u64) -> Option<u64> {
    ttl.map(|t| now_s - at.elapsed().as_secs() + t).or(r.expire)
}

/// Takes the spare out; returns it only for this exact video and outside the refresh margin.
fn take_spare(spare: &mut Option<Spare>, index: usize, id: &str, now_s: u64, margin_s: u64, ttl: Option<u64>) -> Option<Resolved> {
    let s = spare.take()?;
    let expire = expire_of(&s.r, s.at, ttl, now_s)?;
    (s.id == id && rules::spare_usable(s.index, index, expire, now_s, margin_s)).then_some(s.r)
}

/// A retry's spare, if usable. Using it makes the next spare due at once, so a second
/// failure is fast too (a video gets at most two retries, which bounds this).
#[allow(clippy::too_many_arguments)]
fn retry_spare(slot: &mut Option<Spare>, due: &mut Option<(usize, Instant)>, index: usize, id: &str, now_s: u64, margin_s: u64, ttl: Option<u64>, now: Instant) -> Option<Resolved> {
    let r = take_spare(slot, index, id, now_s, margin_s, ttl)?;
    *due = Some((index, now));
    Some(r)
}

/// Push the next spare resolve for `index` a full `SPARE_AFTER_S` away.
fn delay_spare(due: &mut Option<(usize, Instant)>, index: usize, now: Instant) {
    if let Some((_, at)) = due.as_mut().filter(|(i, _)| *i == index) {
        *at = now + Duration::from_secs_f64(rules::SPARE_AFTER_S);
    }
}

/// Keep an arrived spare. The next one waits a full interval even when this one is already
/// inside the refresh margin, or it would be resolved again at every free slot.
fn store_spare(slot: &mut Option<Spare>, due: &mut Option<(usize, Instant)>, spare: Spare, now: Instant) {
    delay_spare(due, spare.index, now);
    *slot = Some(spare);
}

/// Whether the video `index` on air from its URL needs a spare resolve now.
#[allow(clippy::too_many_arguments)]
fn spare_wanted(due: Option<(usize, Instant)>, index: usize, now: Instant, spare: Option<&Spare>, id: &str, now_s: u64, ttl: Option<u64>, margin_s: u64) -> bool {
    if due.is_none_or(|(i, at)| i != index || now < at) {
        return false;
    }
    // A spare with no known expiry is kept unused rather than resolved again every 5 s.
    spare.is_none_or(|s| s.index != index || s.id != id || expire_of(&s.r, s.at, ttl, now_s).is_some_and(|e| rules::refresh_due(now_s, e, margin_s)))
}

/// Does `addr` (host:port) resolve and take a TCP connection? Blocks, so it runs off the control loop.
fn ingest_answers(addr: &str) -> bool {
    use std::net::ToSocketAddrs;
    let first = addr.to_socket_addrs().ok().and_then(|mut a| a.next());
    first.is_some_and(|a| std::net::TcpStream::connect_timeout(&a, INGEST_CONNECT_TIMEOUT).is_ok())
}

struct Feeder {
    seq: u64,
    child: Arc<Mutex<Child>>,
    index: usize,
    source: Source,
    start_pos: f64,
    offset: i64,
    started: Instant,
    filler: bool,
    expire: Option<u64>,
}

struct FeederMeta {
    name: String,
    started_iso: String,
    offset: i64,
    index: usize,
    source: Source,
    start_pos: f64,
    reason: &'static str,
}

#[derive(Clone)]
struct Target {
    index: usize,
    pos: f64,
    reason: &'static str,
    gated: bool,
}

struct Encoder {
    child: Option<Child>,
    media: f64,
    last_progress: Instant,
    started: Instant,
    restarts: u32,
    failures: u32,
    restart_at: Option<Instant>,
    /// Counts encoder outages, so a late probe answer from an earlier one is dropped.
    outage: u64,
    ingest_was_down: bool,
    /// The restart was moved up because the ingest answered again.
    ingest_back: bool,
    /// An ingest probe is in flight; at most one runs at a time.
    probing: bool,
    probe_at: Instant,
    /// ffmpeg's own `speed=` (latest), None until it reports one.
    speed: Option<f64>,
    /// The detector durations this encoder runs with; a reload applies at its next start.
    watch: media::WatchdogCfg,
}

/// The output watchdog's state, all in the encoder's media seconds of the current generation.
#[derive(Default)]
struct Watch {
    /// An open freeze / silence: (its start, an `Ignore` for it already reported).
    freeze: Option<(f64, bool)>,
    silence: Option<(f64, bool)>,
    /// Where the last heal cut: nothing before it counts again.
    cut_at: f64,
    /// The last silence retry: (video index, when its feeder went on air).
    retried: Option<(usize, f64)>,
    /// For /status.watchdog: the last verdict, its time and outcome.
    last: Value,
    /// Debug fault on this video's feeders until the watchdog acts.
    fault: Option<(usize, media::FeederFault)>,
}

/// Counters at the last CPU sample, with the pids they belong to.
#[derive(Clone, Copy)]
struct CpuMark {
    enc_pid: Option<u32>,
    feeder_pid: Option<u32>,
    enc: u64,
    feeder: u64,
    idle: u64,
    total: u64,
}

/// CPU as a share of the whole machine (100 = every core busy), sampled every 10 s on the
/// control loop so `status()` only reads these.
#[derive(Default)]
struct Cpu {
    encoder: f64,
    feeder: f64,
    system: f64,
    prev: Option<CpuMark>,
    last: Option<Instant>,
}

pub struct TokenState {
    state: &'static str,
    restarts: u32,
    kill: bool,
    stop: bool,
    /// Which server answers: its `implementation`, or `bgutil VERSION`; set on adopt and on the first ping after a spawn.
    server: Option<String>,
}

struct Ctl {
    snapshot: api::Snapshot,
    /// What GET /cache answers, refreshed with the cache scan.
    cache_snapshot: api::Snapshot,
    args: Args,
    /// What runs: a reload changes the live fields; ingest, key and encoder wait for a restart.
    settings: Settings,
    /// Why the configured stream key cannot be used; while streaming, the running key carries on.
    key_problem: Option<String>,
    /// No encoder runs until a reload brings a working key.
    waiting_for_key: bool,
    /// Why the first playlist fetch failed; it is fetched again through the breaker.
    playlist_problem: Option<String>,
    /// The playlist id whose in-flight fetch is the breaker's probe.
    playlist_probe: Option<String>,
    /// The list a start or reload last loaded or went to; the ring moves on from it by itself.
    playlist: String,
    playlist_wanted: bool,
    /// Which stretch of `videos` is which list, in play order.
    spans: Vec<Span>,
    /// A fetch of a list that is not in the ring yet is running.
    list_fetching: bool,
    /// Lists whose fetch failed, and when each is tried again.
    list_retry: HashMap<String, Instant>,
    /// The ring position on air at the last look, to notice a list ending.
    last_view: Option<usize>,
    /// Timeline offset up to which seams still carry ring positions from before a rebuilt ring.
    ring_settled_at: i64,
    /// Where a pending playlist switch starts, from POST /reload: (index, id).
    switch_to: Option<(usize, Option<String>)>,
    logs: Logs,
    tx: Sender<Msg>,
    shared: Arc<Shared>,
    yt: Arc<Ytdlp>,
    cache: PathBuf,
    videos: Vec<Video>,
    seams: Vec<Seam>,
    enc: Encoder,
    cpu: Cpu,
    watch: Watch,
    live: Option<Feeder>,
    metas: HashMap<u64, FeederMeta>,
    feeder_seq: u64,
    target: Option<Target>,
    resolved: HashMap<usize, (Resolved, Instant)>,
    resolving: HashSet<(usize, bool)>,
    refresh_after: Instant,
    refresh_pending: Option<usize>,
    spare: Option<Spare>,
    /// (index, when) a spare is due for the video on air from its URL.
    spare_due: Option<(usize, Instant)>,
    filler_since: Option<u64>,
    step_offset: i64,
    break_url: Option<(usize, Option<u32>)>,
    jobs: Sender<Job>,
    downloading: Option<(usize, f64, Arc<AtomicBool>)>,
    /// The running download's speed, time left and part, from its progress lines.
    dl_track: ytdlp::DownloadTrack,
    /// What each cached file is (`data\cache.json`).
    records: cache_info::Records,
    sizing: bool,
    dl_after: Instant,
    token: Arc<Mutex<TokenState>>,
    step: &'static str,
    consecutive_skips: u32,
    /// Every video skipped: the target waits on the slate for a while before trying again.
    hold: rules::SkipHold,
    /// Videos in a row whose download failed for good.
    dl_fail_streak: u32,
    /// Token-backed download tries refused in a row, and when the token server's caches were last cleared.
    token_refusals: u32,
    token_cleared_at: Option<Instant>,
    /// Feeder spawn failures in a row, and when the next spawn may run.
    feeder_fails: u32,
    feeder_after: Instant,
    control_seq: u64,
    ever_played: bool,
    stopping: bool,
    started_at: u64,
    deadline: Option<Instant>,
    cache_bytes: u64,
    max_cache: u64,
    seam_rows: u64,
    counts: HashMap<&'static str, u64>,
    last_state: Instant,
    last_buffer: Instant,
    last_scan: Instant,
    breaker: rules::Breaker,
    t0: Instant,
    last_resolve: Option<Instant>,
    probe_key: Option<(usize, bool)>,
    fake_bot: bool,
    /// Distinct videos answered "unavailable" since the last successful resolve.
    unavailable_streak: HashSet<usize>,
    /// Finished downloads from an earlier run (id, bytes), until a playlist claims them.
    kept: HashMap<String, u64>,
    /// `videos` came from playlist.json because the fetch failed; the fetch is retried.
    from_saved: bool,
    /// Why yt-dlp could not read the browser's cookies; one event per streak.
    cookie_problem: Option<String>,
    /// No yt-dlp call before this, after a cookie failure.
    cookie_after: Instant,
    /// yt-dlp went on without the cookies, warned once per streak.
    cookies_skipped: bool,
    /// Files of videos a switch dropped that a feeder was still reading; removed by a later pass.
    strays: Vec<Stray>,
    /// The last `DELETIONS_KEPT` cache deletions, newest first.
    deletions: std::collections::VecDeque<Deletion>,
}

struct Stray {
    path: PathBuf,
    id: String,
    title: String,
    bytes: u64,
}

/// One file the cache removed, and why: `played`, `outside-look-ahead`, `not-in-playlist` or `unreadable`.
struct Deletion {
    at: String,
    id: String,
    title: String,
    bytes: u64,
    reason: &'static str,
}

const DELETIONS_KEPT: usize = 20;

const STALL: Duration = Duration::from_secs(10);
/// While the encoder is down, how often the ingest is tried, and how long one try may take to connect.
const INGEST_PROBE_EVERY: Duration = Duration::from_secs(2);
const INGEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// Videos in a row whose download failed for good before it is a critical event (once per streak).
const DOWNLOAD_FAILS_CRITICAL: u32 = 3;
const FILLER_BELOW_S: f64 = 2.0;
/// After a cookie failure, yt-dlp waits this long; a reload with a new value ends it sooner.
const COOKIE_RETRY: Duration = Duration::from_secs(60);
/// A list that would not load is asked for again after this long.
const LIST_RETRY: Duration = Duration::from_secs(600);

impl Ctl {
    #[allow(clippy::too_many_arguments)]
    fn new(args: Args, settings: Settings, logs: Logs, tx: Sender<Msg>, shared: Arc<Shared>, yt: Arc<Ytdlp>, cache: PathBuf, jobs_tx: Sender<Job>, token: Arc<Mutex<TokenState>>, snapshot: api::Snapshot) -> Ctl {
        let now = Instant::now();
        let records = cache_info::Records::load(args.paths.data.join("cache.json"));
        Ctl {
            snapshot,
            cache_snapshot: Arc::default(),
            deadline: args.dev.hours.map(|h| now + Duration::from_secs_f64(h * 3600.0)),
            args,
            playlist: String::new(),
            playlist_wanted: true,
            spans: vec![],
            list_fetching: false,
            list_retry: HashMap::new(),
            last_view: None,
            ring_settled_at: 0,
            switch_to: None,
            key_problem: config::stream_ready(&settings).err().map(|(_, reason)| reason),
            waiting_for_key: config::stream_ready(&settings).is_err(),
            playlist_problem: None,
            playlist_probe: None,
            settings,
            logs,
            tx,
            shared,
            yt,
            cache,
            videos: vec![],
            seams: vec![],
            enc: Encoder { child: None, media: 0.0, last_progress: now, started: now, restarts: 0, failures: 0, restart_at: None, outage: 0, ingest_was_down: false, ingest_back: false, probing: false, probe_at: now, speed: None, watch: media::WatchdogCfg::default() },
            cpu: Cpu::default(),
            watch: Watch::default(),
            live: None,
            metas: HashMap::new(),
            feeder_seq: 0,
            target: None,
            resolved: HashMap::new(),
            resolving: HashSet::new(),
            refresh_after: now,
            refresh_pending: None,
            spare: None,
            spare_due: None,
            filler_since: None,
            step_offset: BASE,
            break_url: None,
            jobs: jobs_tx,
            downloading: None,
            dl_track: ytdlp::DownloadTrack::default(),
            records,
            sizing: false,
            dl_after: now,
            token,
            step: "none",
            consecutive_skips: 0,
            hold: rules::SkipHold::default(),
            dl_fail_streak: 0,
            token_refusals: 0,
            token_cleared_at: None,
            feeder_fails: 0,
            feeder_after: now,
            control_seq: 0,
            ever_played: false,
            stopping: false,
            started_at: unix_ms(),
            cache_bytes: 0,
            max_cache: 0,
            seam_rows: 0,
            counts: HashMap::new(),
            last_state: now,
            last_buffer: now,
            last_scan: now,
            breaker: rules::Breaker::default(),
            t0: now,
            last_resolve: None,
            probe_key: None,
            fake_bot: false,
            unavailable_streak: HashSet::new(),
            kept: HashMap::new(),
            from_saved: false,
            cookie_problem: None,
            cookie_after: now,
            cookies_skipped: false,
            strays: vec![],
            deletions: std::collections::VecDeque::new(),
        }
    }

    fn count(&mut self, k: &'static str) {
        *self.counts.entry(k).or_default() += 1;
    }

    fn n(&self) -> usize {
        self.videos.len()
    }

    /// The list holding ring position `i`. With no list loaded, one empty list.
    fn list_of(&self, i: usize) -> Span {
        rules::list_of(&self.spans, i).cloned().unwrap_or_else(|| Span { id: self.playlist.clone(), start: 0, len: self.n() })
    }

    fn list_named(&self, id: &str) -> Span {
        self.spans.iter().find(|s| s.id == id).cloned().unwrap_or_else(|| Span { id: id.to_string(), start: 0, len: self.n() })
    }

    /// A video's number within its list, the way the dashboard and the logs count.
    fn number(&self, i: usize) -> usize {
        i - self.list_of(i).start
    }

    fn position_in(&self, s: &Span, id: &str) -> Option<usize> {
        (s.start..s.start + s.len).find(|&i| self.videos[i].entry.id == id)
    }

    /// A video of list `s`: the id's position when the list has it (Node's number can count videos
    /// this list leaves out), else the number clamped to the list.
    fn ring_index(&self, s: &Span, number: usize, id: Option<&str>) -> usize {
        id.and_then(|id| self.position_in(s, id)).unwrap_or(s.start + number.min(s.len.saturating_sub(1)))
    }

    /// The video on air as (id, number in its list, position), to go on from after the ring changes.
    fn on_air_at(&self) -> (String, usize, f64) {
        let (i, pos, _) = self.view();
        (self.id(i), self.number(i), pos)
    }

    fn view_timeline(&self) -> i64 {
        BASE + ticks(self.enc.media)
    }

    /// What the viewer sees: (index, P_view, source).
    fn view(&self) -> (usize, f64, Source) {
        match rules::view_at(&self.seams, self.view_timeline()) {
            // A seam from before a switch to a shorter list can name an index the list no longer has.
            Some((s, pos)) => (s.index % self.n().max(1), pos, s.source.clone()),
            None => (self.target.as_ref().map_or(0, |t| t.index), self.target.as_ref().map_or(0.0, |t| t.pos), Source::Slate),
        }
    }

    fn queue_end(&self) -> i64 {
        self.shared.q.lock().unwrap().end().unwrap_or(BASE)
    }

    fn read_ahead(&self) -> f64 {
        secs(self.queue_end() - self.view_timeline())
    }

    fn duration(&self, i: usize) -> Option<f64> {
        self.videos.get(i).and_then(|v| v.entry.duration)
    }

    fn id(&self, i: usize) -> String {
        self.videos.get(i).map_or(String::new(), |v| v.entry.id.clone())
    }

    fn file_of(&self, i: usize) -> PathBuf {
        self.cache.join(format!("{}.mp4", self.id(i)))
    }


    /// The now-playing filter script for a video feeder; none on the slate or a filler, or when the
    /// setting is off. A failed write is logged and the video airs without the overlay.
    fn overlay_for(&self, index: usize, source: &Source, pos: f64, filler: bool) -> Option<PathBuf> {
        if !self.settings.overlay || filler || *source == Source::Slate {
            return None;
        }
        let e = &self.videos.get(index)?.entry;
        match overlay::prepare(&e.title, e.duration, pos, &self.args.paths.data.join("overlay")) {
            Ok(p) => Some(p),
            Err(err) => {
                self.logs.event("warn", "overlay-failed", json!({"error": err.to_string()}));
                None
            }
        }
    }

    fn start_feeder(&mut self, index: usize, source: Source, pos: f64, reason: &'static str, filler: bool) {
        let file = self.file_of(index);
        let (resolved, expire) = match source {
            Source::Url => {
                let (r, at) = self.resolved.get(&index).cloned().expect("url feeder without a resolve");
                let e = expire_of(&r, at, self.args.dev.url_ttl, unix_ms() as u64 / 1000);
                (Some(r), e)
            }
            _ => (None, None),
        };
        let path = match source {
            Source::Slate => self.args.paths.slate.to_string_lossy().into_owned(),
            _ => file.to_string_lossy().into_owned(),
        };
        let input = match &resolved {
            Some(r) => Input::Url { video: &r.video, audio: &r.audio, headers: &r.headers },
            None => Input::File(&path),
        };
        self.feeder_seq += 1;
        self.refresh_pending = None;
        if self.spare.as_ref().is_some_and(|s| s.index != index) {
            self.spare = None;
        }
        if !filler && self.spare_due.is_none_or(|(i, _)| i != index) {
            self.spare_due = (source == Source::Url).then(|| (index, Instant::now() + Duration::from_secs_f64(rules::SPARE_AFTER_S)));
        }
        let seq = self.feeder_seq;
        if !filler {
            self.filler_since = None;
        } else if self.filler_since.is_none() {
            self.filler_since = Some(seq);
        }
        let offset = self.queue_end();
        if watchdog::moves_cut(reason) {
            self.watch.cut_at = self.watch.cut_at.max(secs(offset - BASE));
        }
        // Only a silence retry feeds as "watchdog". Taken before the spawn: a failed spawn is retried and overwrites it.
        if reason == "watchdog" && !filler {
            self.watch.retried = Some((index, secs(offset - BASE)));
        }
        let fault = self.watch.fault.filter(|(i, _)| *i == index && !filler && source != Source::Slate).map(|(_, f)| f);
        let overlay = self.overlay_for(index, &source, pos, filler);
        let spawned = procs::command(&self.args.paths.ffmpeg)
            .args(media::feeder_args(&input, rules::seek_for(&source, pos), offset, fault, overlay.as_deref()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                self.feeder_fails += 1;
                let (log, wait) = rules::feeder_spawn_failed(self.feeder_fails);
                if log {
                    self.logs.event("critical", "feeder-spawn-failed", json!({"error": e.to_string(), "index": self.number(index), "source": source.name()}));
                }
                self.feeder_after = Instant::now() + Duration::from_secs(wait);
                // The video waits for the next try instead of being lost; a slate is started when needed anyway.
                if !filler {
                    self.target = Some(Target { index, pos, reason, gated: false });
                }
                return;
            }
        };
        if std::mem::take(&mut self.feeder_fails) > 0 {
            self.logs.event("info", "feeder-spawn-recovered", json!({"index": self.number(index), "source": source.name()}));
        }
        let (stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let child = Arc::new(Mutex::new(child));
        self.shared.q.lock().unwrap().live = Some(Live { seq, last_pts: None, frames: 0, last_push: Instant::now(), blocked: false });
        let name = if source == Source::Slate { "slate".to_string() } else { self.id(index) };
        rules::push_seam(&mut self.seams, Seam { offset, index, source: source.clone(), start_pos: pos });
        self.metas.insert(seq, FeederMeta { name: name.clone(), started_iso: iso_now(), offset, index: self.number(index), source: source.clone(), start_pos: pos, reason });
        let logs = self.logs.clone();
        let tag = format!("[{seq} {name}]");
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let t = line.trim();
                let progress = t.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
                if !t.is_empty() && !progress {
                    logs.process("feeder", seq, &format!("{} {tag} {t}\n", iso_now()));
                }
            }
        });
        let (shared, tx, c2) = (self.shared.clone(), self.tx.clone(), child.clone());
        std::thread::spawn(move || {
            let wait = || loop {
                if let Ok(Some(s)) = c2.lock().unwrap().try_wait() {
                    return s;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let mut status = None;
            let (frames, _, _) = media::pump(&shared, seq, offset, stdout, || {
                let s = wait();
                status = Some(s);
                s.success()
            });
            let status = status.unwrap_or_else(wait);
            let _ = tx.send(Msg::FeederExit { seq, code: status.code(), frames });
        });
        self.logs.event("info", "feeder-start", json!({"seq": seq, "name": name, "index": self.number(index), "source": source.name(), "pos": pos, "offset": secs(offset), "reason": reason, "fault": fault.map(|f| format!("{f:?}"))}));
        self.live = Some(Feeder { seq, child, index, source, start_pos: pos, offset, started: Instant::now(), filler, expire });
    }

    /// Stop the live feeder. Its unfinished last PES never reaches the queue (the trim).
    /// Returns (index, P_fed) of what it fed.
    fn cut_live(&mut self) -> Option<(usize, f64, Source)> {
        let f = self.live.take()?;
        let last = {
            let mut q = self.shared.q.lock().unwrap();
            let l = q.live.take();
            self.shared.cv.notify_all();
            l.and_then(|l| l.last_pts)
        };
        procs::kill_tree(f.child.lock().unwrap().id());
        let fed = last.map_or(f.start_pos, |p| rules::fed_pos(f.start_pos, f.offset, p + FRAME));
        Some((f.index, fed, f.source))
    }

    /// Drop the slate that is only covering a wait (every filler since the last real feeder),
    /// all but `keep` past the writer.
    fn cut_filler(&mut self, keep: i64) {
        if self.live.as_ref().is_some_and(|f| f.filler) {
            self.cut_live();
        }
        if let Some(seq) = self.filler_since.take() {
            self.shared.q.lock().unwrap().flush_keeping(seq, keep);
        }
    }

    fn next_playable(&mut self, from: usize) -> usize {
        let n = self.n();
        if let Some(i) = (0..n).map(|d| (from + d) % n).find(|&i| !self.videos[i].skipped) {
            return i;
        }
        // Every video failing at once is not the videos' fault: wait before going round again,
        // or a broken feeder or player client burns through the list every few seconds.
        let now = self.now_s();
        let wait = self.hold.trip(now);
        self.logs.event("critical", "all-skipped", json!({"holdS": wait, "level": self.hold.level}));
        self.videos.iter_mut().for_each(|v| v.skipped = false);
        from % n
    }

    fn set_target(&mut self, index: usize, pos: f64, reason: &'static str, gated: bool) {
        let n = self.n();
        if n == 0 {
            return;
        }
        // Just after a switch to a shorter list the view can still name an old, larger index.
        let index = index % n;
        let (index, pos) = rules::resolve_start(index, pos, self.duration(index), n);
        // A fresh video gets a fresh retry budget; retries, refreshes and restarts keep theirs.
        if matches!(reason, "normal" | "skip" | "control" | "coldstart") {
            if let Some(v) = self.videos.get_mut(index) {
                v.retries = 0;
            }
            (self.watch.fault, self.watch.retried) = (None, None);
        }
        self.target = Some(Target { index, pos, reason, gated });
    }

    /// Ladder levels 1 and 2 for the video a feeder or resolve failed on.
    fn fail(&mut self, index: usize, fed: f64, why: &str, detail: Value) {
        let retries = self.videos[index].retries;
        match rules::ladder_for(why, retries) {
            Ladder::Retry => {
                self.videos[index].retries += 1;
                self.renew_url(index);
                self.step = "retry";
                self.step_offset = self.queue_end();
                self.count("retries");
                self.logs.event("warn", "retry", json!({"index": self.number(index), "id": self.id(index), "why": why, "detail": detail, "retry": retries + 1, "pos": fed}));
                self.set_target(index, fed, "retry", false);
            }
            Ladder::Skip => {
                self.videos[index].skipped = true;
                self.consecutive_skips += 1;
                self.step = "skip";
                self.step_offset = self.queue_end();
                self.count("skips");
                let level = if self.consecutive_skips >= 3 { "critical" } else { "warn" };
                self.logs.event(level, "skip", json!({"index": self.number(index), "id": self.id(index), "why": why, "detail": detail, "consecutive": self.consecutive_skips}));
                let next = self.next_playable(index + 1);
                self.set_target(next, 0.0, "skip", false);
            }
        }
    }

    /// A retry plays from a new URL: the spare if usable, else a fresh resolve.
    fn renew_url(&mut self, index: usize) {
        let (now_s, id, margin) = (unix_ms() as u64 / 1000, self.id(index), self.margin_s());
        match retry_spare(&mut self.spare, &mut self.spare_due, index, &id, now_s, margin, self.args.dev.url_ttl, Instant::now()) {
            Some(r) => {
                self.logs.event("info", "spare-used", json!({"index": self.number(index), "id": id}));
                self.resolved.insert(index, (r, Instant::now()));
            }
            None => {
                self.resolved.remove(&index);
            }
        }
    }

    fn margin_s(&self) -> u64 {
        self.args.dev.refresh_margin.unwrap_or(1800)
    }

    fn now_s(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    /// One slot for a call to YouTube: the global resolve spacing, then the breaker.
    /// Some(true) = this call is the breaker's probe.
    fn youtube_slot(&mut self) -> Option<bool> {
        if Instant::now() < self.cookie_after {
            return None;
        }
        if self.last_resolve.is_some_and(|t| t.elapsed().as_secs_f64() < rules::RESOLVE_SPACING_S) {
            return None;
        }
        let now = self.now_s();
        match self.breaker.allow(now) {
            rules::Allow::Yes => Some(false),
            rules::Allow::Probe => Some(true),
            rules::Allow::No => None,
        }
    }

    /// Returns whether a resolve was started (or is already running).
    fn request_resolve(&mut self, index: usize, purpose: Purpose) -> bool {
        let key = (index, purpose == Purpose::Size);
        if self.resolving.contains(&key) {
            return true;
        }
        let Some(probe) = self.youtube_slot() else { return false };
        self.resolving.insert(key);
        self.last_resolve = Some(Instant::now());
        if probe {
            self.probe_key = Some(key);
            self.logs.event("info", "youtube-probe", json!({"index": self.number(index), "id": self.id(index), "level": self.breaker.level}));
        }
        let (yt, logs, tx, id) = (self.yt.clone(), self.logs.clone(), self.tx.clone(), self.id(index));
        if std::mem::take(&mut self.fake_bot) {
            // debug fault: answer as YouTube's bot check does, without asking YouTube
            let _ = tx.send(Msg::Resolved { index, id, purpose, result: Err("YouTube bot check: sign in to confirm you're not a bot (injected)".into()) });
            return true;
        }
        std::thread::spawn(move || {
            let result = yt.resolve(&id, &logs);
            let _ = tx.send(Msg::Resolved { index, id, purpose, result });
        });
        true
    }

    /// Feed a YouTube call's outcome to the breaker and act on a change.
    fn breaker_result(&mut self, ok: bool, bot: bool, counts: bool, probe: bool, reason: &str) {
        if !ok && rules::is_cookie_problem(reason) {
            // The browser's cookie store failed, not YouTube: the breaker stays where it is.
            self.breaker.probing &= !probe;
            self.cookie_after = Instant::now() + COOKIE_RETRY;
            let browser = self.cookie_browser();
            let short: String = reason.trim().trim_start_matches("ERROR:").trim_start_matches("yt-dlp.exe: error:").trim().chars().take(200).collect();
            if self.cookie_problem.is_none() {
                self.logs.event("critical", "cookies-unreadable", json!({"browser": browser, "reason": short}));
            }
            self.cookie_problem = Some(format!("yt-dlp could not read the {browser} cookies: {short}"));
            return;
        }
        if ok {
            self.cookie_problem = None;
        }
        let now = self.now_s();
        let change = self.breaker.result(ok, bot, counts, probe, now);
        let retry_at = self.breaker_retry_iso();
        match change {
            rules::BreakerChange::Opened => {
                self.logs.event("critical", "youtube-breaker-open", json!({"reason": reason, "bot": bot, "retryAt": retry_at}));
                if let Some((i, _, cancel)) = &self.downloading {
                    self.logs.event("info", "download-cancel", json!({"index": self.number(*i), "id": self.id(*i), "why": "breaker"}));
                    cancel.store(true, Ordering::Relaxed);
                }
            }
            rules::BreakerChange::ProbeFailed => {
                self.logs.event("warn", "youtube-probe-failed", json!({"reason": reason, "level": self.breaker.level, "retryAt": retry_at}));
            }
            rules::BreakerChange::Closed => self.logs.event("info", "youtube-breaker-closed", json!({})),
            rules::BreakerChange::None => {}
        }
    }

    /// The browser part of the cookie setting, without a profile path or keyring.
    fn cookie_browser(&self) -> String {
        self.settings.cookies_from_browser.split([':', '+']).next().unwrap_or("").to_string()
    }

    fn breaker_retry_iso(&self) -> Option<String> {
        self.breaker.open.then(|| iso(unix_ms() + ((self.breaker.retry_at - self.now_s()).max(0.0) * 1000.0) as u64))
    }

    fn fresh_url(&self, i: usize) -> bool {
        self.resolved.get(&i).is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(600))
    }

    /// Fresh and past `available_at`: googlevideo 403s a URL used in the first seconds after
    /// the resolve (yt-dlp itself sleeps for it before downloading).
    fn url_ready(&self, i: usize) -> bool {
        let now = unix_ms() as u64 / 1000;
        self.fresh_url(i) && self.resolved.get(&i).is_some_and(|(r, _)| r.available_at.is_none_or(|t| now > t))
    }


    fn start_encoder(&mut self) {
        let watch = watchdog_cfg(&self.settings);
        let mut child = match procs::command(&self.args.paths.ffmpeg)
            .args(match media::encoder_args(&config::target_url(&self.settings), &self.settings.encoder, &watch) {
                Ok(a) => a,
                Err(e) => {
                    self.logs.event("critical", "encoder-spawn-failed", json!({"error": e}));
                    self.enc.restart_at = Some(Instant::now() + Duration::from_secs(5));
                    return;
                }
            })
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                self.logs.event("critical", "encoder-spawn-failed", json!({"error": e.to_string()}));
                self.enc.restart_at = Some(Instant::now() + Duration::from_secs(5));
                return;
            }
        };
        let generation = {
            let mut q = self.shared.q.lock().unwrap();
            q.stdin = Some((q.generation, child.stdin.take().unwrap()));
            self.shared.cv.notify_all();
            q.generation
        };
        let (stderr, logs, tx) = (child.stderr.take().unwrap(), self.logs.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let (mut out_us, mut speed) = (None::<String>, String::new());
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                encoder_stderr_line(&logs, &tx, generation, &line, &mut out_us, &mut speed);
            }
        });
        if self.counts.contains_key("encoderStarts") {
            self.enc.restarts += 1;
        }
        self.count("encoderStarts");
        self.enc.child = Some(child);
        self.enc.watch = watch;
        self.enc.media = 0.0;
        self.enc.speed = None;
        self.enc.started = Instant::now();
        self.enc.last_progress = Instant::now();
        self.enc.restart_at = None;
        let mut ev = json!({"generation": generation, "restarts": self.enc.restarts});
        if std::mem::take(&mut self.enc.ingest_back) {
            ev["ingestBack"] = json!(true);
        }
        self.logs.event("info", "encoder-start", ev);
    }

    fn encoder_down(&mut self, why: &str) {
        let (index, pos, _) = self.view();
        let mut child = self.enc.child.take().unwrap();
        procs::kill_tree(child.id());
        let code = child.wait().ok().and_then(|s| s.code());
        self.cut_live();
        {
            let mut q = self.shared.q.lock().unwrap();
            q.flush_from(0);
            q.written_pts = None;
            q.view = BASE;
            q.generation += 1;
            self.shared.cv.notify_all();
        }
        self.seams.clear();
        // A new encoder starts its media clock at 0: nothing judged on the old one carries over.
        (self.watch.freeze, self.watch.silence, self.watch.cut_at, self.watch.retried) = (None, None, 0.0, None);
        self.enc.speed = None;
        self.enc.failures += 1;
        let wait = rules::encoder_backoff_s(self.enc.failures - 1);
        self.enc.restart_at = Some(Instant::now() + Duration::from_secs(wait));
        self.enc.outage += 1;
        (self.enc.ingest_was_down, self.enc.ingest_back, self.enc.probe_at) = (false, false, Instant::now());
        self.step = "encoder-restart";
        self.step_offset = BASE;
        self.ring_settled_at = 0;
        self.count("encoderExits");
        let level = if self.enc.failures >= 3 { "critical" } else { "warn" };
        self.logs.event(level, "encoder-exit", json!({"why": why, "code": code, "failures": self.enc.failures, "restartInS": wait, "resumeIndex": index, "resumePos": pos, "uptimeS": self.enc.started.elapsed().as_secs()}));
        // A control (or playlist switch) waiting to be fed is what the viewer asked for next.
        if !self.stopping && self.target.as_ref().is_none_or(|t| t.reason != "control") {
            self.set_target(index, pos, "encoder-restart", false);
        }
    }

    /// While the encoder is down: is the ingest accepting connections again?
    /// On its own thread, since a DNS lookup during an outage can take seconds.
    fn ingest_work(&mut self) {
        if self.enc.probing || Instant::now() < self.enc.probe_at {
            return;
        }
        (self.enc.probing, self.enc.probe_at) = (true, Instant::now() + INGEST_PROBE_EVERY);
        let (addr, outage, tx) = (rules::ingest_addr(&self.settings.ingest_url), self.enc.outage, self.tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Ingest { outage, up: addr.is_some_and(|a| ingest_answers(&a)) });
        });
    }

    /// An ingest seen down that answers again moves the restart up to now, instead of sitting out the backoff.
    fn on_ingest(&mut self, outage: u64, up: bool) {
        self.enc.probing = false;
        if outage != self.enc.outage || self.enc.child.is_some() || self.enc.restart_at.is_none() {
            return;
        }
        if up && self.enc.ingest_was_down && !self.enc.ingest_back {
            (self.enc.restart_at, self.enc.ingest_back) = (Some(Instant::now()), true);
        }
        self.enc.ingest_was_down |= !up;
    }


    /// Every 10 s: CPU of the encoder, the live feeder and the whole machine, as one encoder.csv row.
    fn sample_cpu(&mut self) {
        if self.cpu.last.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
            return;
        }
        self.cpu.last = Some(Instant::now());
        let feeder_pid = self.live.as_ref().map(|f| f.child.lock().unwrap().id());
        let enc_pid = self.enc.child.as_ref().map(|c| c.id());
        let Some((idle, total)) = procs::system_times() else {
            self.cpu.prev = None;
            return;
        };
        let enc = enc_pid.and_then(procs::cpu_times).unwrap_or(0);
        let feed = feeder_pid.and_then(procs::cpu_times).unwrap_or(0);
        if let Some(p) = self.cpu.prev {
            let dt = total.saturating_sub(p.total);
            // A process that replaced the previous one has no baseline: 0 for this window.
            self.cpu.encoder = rules::window_cpu(p.enc_pid, enc_pid, p.enc, enc, dt);
            self.cpu.feeder = rules::window_cpu(p.feeder_pid, feeder_pid, p.feeder, feed, dt);
            // The machine's load does not depend on the encoder being up.
            self.cpu.system = 100.0 - rules::cpu_percent(idle.saturating_sub(p.idle), dt);
            let (media, gen) = (self.enc.media, self.shared.q.lock().unwrap().generation);
            self.logs.csv("encoder", &[
                unix_ms().to_string(), ((media * 1e6) as i64).to_string(), self.enc.speed.map_or(String::new(), |s| format!("{s}x")), gen.to_string(),
                self.enc.speed.map_or(String::new(), |s| s.to_string()),
                format!("{:.2}", self.cpu.encoder), format!("{:.2}", self.cpu.feeder), format!("{:.2}", self.cpu.system),
            ]);
        }
        self.cpu.prev = Some(CpuMark { enc_pid, feeder_pid, enc, feeder: feed, idle, total });
    }

    fn tick(&mut self) {
        let now = Instant::now();
        self.sample_cpu();
        self.scan_cache();
        if self.deadline.is_some_and(|d| now >= d) && !self.stopping {
            self.logs.event("info", "deadline", json!({"hours": self.args.dev.hours}));
            self.shutdown();
        }
        for note in self.yt.take_cookie_notes() {
            if let (Some(reason), false) = (&note, self.cookies_skipped) {
                let browser = self.cookie_browser();
                self.logs.event("warn", "cookies-unreadable", json!({"browser": browser, "reason": reason, "usedCookies": false}));
            }
            self.cookies_skipped = note.is_some();
        }
        // The playlist fetch is a YouTube call too: same spacing, never past an open breaker.
        // With no list yet, the fetch is also the open breaker's probe.
        if let Some(probe) = self.playlist_wanted.then(|| self.youtube_slot()).flatten() {
            self.playlist_wanted = false;
            self.last_resolve = Some(Instant::now());
            let (yt, l, tx, id) = (self.yt.clone(), self.logs.clone(), self.tx.clone(), self.settings.playlist_id.clone());
            if probe {
                self.playlist_probe = Some(id.clone());
            }
            std::thread::spawn(move || {
                let result = yt.playlist(&format!("https://www.youtube.com/playlist?list={id}"), &l);
                let _ = tx.send(Msg::Playlist(id, result));
            });
        }

        // Ladder level 3: the encoder.
        if let Some(c) = self.enc.child.as_mut() {
            if let Ok(Some(s)) = c.try_wait() {
                self.encoder_down(&format!("exited ({s})"));
            } else if self.enc.last_progress.elapsed() > STALL {
                self.encoder_down("no progress for 10 s");
            } else if self.enc.failures > 0 && self.enc.last_progress.elapsed() < Duration::from_secs(1) && self.enc.started.elapsed() > Duration::from_secs(30) {
                self.enc.failures = 0;
            }
        }
        if self.enc.child.is_none() {
            if self.enc.restart_at.is_some_and(|t| now >= t) {
                self.start_encoder();
            } else if self.enc.restart_at.is_some() {
                self.ingest_work();
            }
            return;
        }

        self.watchdog_work();

        // The live feeder: stall, handover, refresh.
        if let Some(f) = &self.live {
            let (stalled, frames) = {
                let q = self.shared.q.lock().unwrap();
                q.live.as_ref().map_or((false, 0), |l| (!l.blocked && l.last_push.elapsed() > STALL, l.frames))
            };
            let (index, source, filler, started, expire) = (f.index, f.source.clone(), f.filler, f.started, f.expire);
            if stalled {
                let (i, fed, _) = self.cut_live().unwrap();
                if filler {
                    self.logs.event("warn", "slate-stall", json!({}));
                } else {
                    self.fail(i, fed, "stall", json!({"frames": frames}));
                }
            } else if source == Source::Url && !filler && self.videos[index].on_disk {
                let (i, fed, _) = self.cut_live().unwrap();
                self.count("handovers");
                self.logs.event("info", "handover", json!({"index": self.number(i), "id": self.id(i), "pos": fed}));
                self.start_feeder(i, Source::File, fed, "handover", false);
            } else if source == Source::Url && !filler && self.refresh_pending == Some(index) && self.url_ready(index) {
                // URL-to-URL handover at P_fed on the continuing offset, before the old URL expires.
                self.refresh_pending = None;
                let (i, fed, _) = self.cut_live().unwrap();
                self.count("refreshes");
                self.start_feeder(i, Source::Url, fed, "refresh", false);
            } else if source == Source::Url && !filler && self.refresh_pending.is_none() && started.elapsed() > Duration::from_secs(30) && now >= self.refresh_after {
                let unix = unix_ms() as u64 / 1000;
                if expire.is_some_and(|e| rules::refresh_due(unix, e, self.margin_s())) && !self.resolving.contains(&(index, false)) {
                    if self.request_resolve(index, Purpose::Refresh) {
                        self.logs.event("info", "url-refresh", json!({"index": self.number(index), "id": self.id(index), "expire": expire, "now": unix}));
                        self.refresh_after = now + Duration::from_secs(30);
                    }
                }
            }
            if let Some(f) = &self.live {
                if !f.filler && f.started.elapsed() > Duration::from_secs(300) {
                    let i = f.index;
                    self.videos[i].retries = 0;
                    self.hold.healthy();
                }
            }
            self.spare_work(now);
        }

        // The target: what should be fed next.
        if let Some(mut t) = self.target.clone().filter(|_| !self.hold.holding(self.now_s())) {
            if self.live.as_ref().is_none_or(|f| f.filler) && !self.videos.is_empty() {
                // YouTube is off limits: play a cached file instead of waiting on the slate.
                if self.breaker.open && !self.videos[t.index].on_disk {
                    let n = self.n();
                    if let Some(j) = (1..n).map(|d| (t.index + d) % n).find(|&j| self.videos[j].on_disk && !self.videos[j].skipped) {
                        self.logs.event("warn", "breaker-retarget", json!({"from": self.number(t.index), "to": self.number(j), "id": self.id(j)}));
                        t = Target { index: j, pos: 0.0, ..t };
                        self.target = Some(t.clone());
                    }
                }
                let on_disk = self.videos[t.index].on_disk;
                if !on_disk && !self.fresh_url(t.index) {
                    self.request_resolve(t.index, Purpose::Play);
                }
                let gate_open = !t.gated || self.read_ahead() < self.settings.read_ahead_seconds;
                if gate_open && now >= self.feeder_after && (on_disk || self.url_ready(t.index)) {
                    let source = if on_disk { Source::File } else { Source::Url };
                    self.cut_filler(rules::cut_margin(&source, t.pos));
                    self.target = None;
                    self.start_feeder(t.index, source, t.pos, t.reason, false);
                }
            }
        }

        // Nothing to feed and the pipe running dry: the slate covers it.
        if self.live.is_none() && self.read_ahead() < FILLER_BELOW_S && now >= self.feeder_after {
            let (index, pos, reason) = self.target.as_ref().map_or((self.view().0, 0.0, "coldstart"), |t| (t.index, t.pos, t.reason));
            self.start_feeder(index, Source::Slate, pos, reason, true);
        }

        let on_video = self.view().2 != Source::Slate;
        if !self.ever_played && on_video {
            self.ever_played = true;
        }
        // Recovered once the viewer has watched 10 s of video past the point of the fault.
        if self.step != "none" && on_video && self.view_timeline() > self.step_offset + 10 * rules::HZ {
            self.step = "none";
        }
        // An open breaker probes once per step even when nothing needs a resolve.
        if self.breaker.open && !self.breaker.probing && self.now_s() >= self.breaker.retry_at && !self.videos.is_empty() {
            let i = self.target.as_ref().map_or(self.view().0, |t| t.index);
            self.request_resolve(i, Purpose::Probe);
        }
        self.fetch_missing_list();
        self.cache_work();
        self.periodic();
    }


    /// The output watchdog: judge each open freeze or silence once it has lasted its duration,
    /// and heal. A switch or retry in progress is left alone; its new seam is judged on its own.
    fn watchdog_work(&mut self) {
        if self.target.as_ref().is_some_and(|t| t.reason != "normal") {
            return;
        }
        let now = self.enc.media;
        for freeze in [true, false] {
            let (open, need, kind) = if freeze {
                (self.watch.freeze, self.enc.watch.freeze_s, "freeze")
            } else {
                (self.watch.silence, self.enc.watch.silence_s, "silence")
            };
            let Some((since, reported)) = open else { continue };
            let Some(start) = watchdog::due(since.max(self.watch.cut_at), &self.seams, now, need) else { continue };
            let verdict = watchdog::judge(&if freeze { Detect::FreezeStart(start) } else { Detect::SilenceStart(start) }, &self.seams, now);
            let (index, pos) = match verdict {
                Verdict::Ignore => {
                    if !reported {
                        let (index, pos, _) = self.view();
                        self.watchdog_event(kind, index, pos, start, "ignored");
                        let open = if freeze { &mut self.watch.freeze } else { &mut self.watch.silence };
                        *open = Some((since, true));
                    }
                    continue;
                }
                Verdict::Freeze { index, pos } | Verdict::Silence { index, pos } => (index, pos),
            };
            if self.videos.get(index).is_none() {
                continue; // a seam from before a playlist switch
            }
            let heal = watchdog::heal(&verdict, since, self.watch.retried, self.videos[index].retries).unwrap();
            self.watch.fault = None;
            self.count(if freeze { "watchdogFreezes" } else { "watchdogSilences" });
            if heal == Heal::Content {
                // Silent again right after a clean restart: the silence is the video's. Report it once, play on.
                self.watch.silence = None;
                self.watchdog_event(kind, index, pos, start, "content");
                continue;
            }
            let at = self.cut_for_heal(index, pos);
            self.watchdog_event(kind, index, pos, start, if heal == Heal::Skip { "skip" } else { "retry" });
            if freeze {
                // The stall ladder: its retry budget, its new URL, its skip.
                self.fail(index, at, "freeze", json!({"since": start, "pos": pos}));
            } else {
                self.step = "retry";
                self.step_offset = self.queue_end();
                self.set_target(index, at, "watchdog", false);
            }
            return; // one heal per tick: the other stretch is judged against the new cut
        }
    }

    fn watchdog_event(&mut self, kind: &str, index: usize, pos: f64, since: f64, outcome: &str) {
        let v = json!({"verdict": kind, "index": self.number(index), "id": self.id(index), "pos": round2(pos), "since": round2(since), "outcome": outcome, "at": iso_now()});
        let level = if matches!(outcome, "ignored" | "content") { "info" } else { "warn" };
        self.logs.event(level, &format!("watchdog-{kind}"), v.clone());
        self.watch.last = v;
    }

    /// A heal replaces what is on air now: cut the live feeder and drop the queue past the cut
    /// margin. Returns the video position at the cut, where the restart continues.
    fn cut_for_heal(&mut self, index: usize, pos: f64) -> f64 {
        self.cut_live();
        // The kept margin is on air whatever it is; a later cut_filler only drops a new slate.
        self.filler_since = None;
        let source = if self.videos[index].on_disk { Source::File } else { Source::Url };
        self.shared.q.lock().unwrap().flush_keeping(0, rules::cut_margin(&source, pos));
        let cut = self.queue_end();
        self.watch.cut_at = secs(cut - BASE);
        match rules::view_at(&self.seams, cut) {
            Some((s, p)) if s.index == index && s.source != Source::Slate => p,
            _ => pos,
        }
    }

    /// Keep a spare URL for the video on air from its URL, through the same gate as every resolve.
    fn spare_work(&mut self, now: Instant) {
        let Some(index) = self.live.as_ref().filter(|f| f.source == Source::Url && !f.filler).map(|f| f.index) else { return };
        if self.resolving.contains(&(index, false)) {
            return;
        }
        let id = self.id(index);
        let wanted = spare_wanted(self.spare_due, index, now, self.spare.as_ref(), &id, unix_ms() as u64 / 1000, self.args.dev.url_ttl, self.margin_s());
        if wanted && self.request_resolve(index, Purpose::Spare) {
            self.logs.event("info", "spare-resolve", json!({"index": self.number(index), "id": id}));
        }
    }

    /// A video whose download or size lookup failed is tried again later, sooner as its turn comes; until then it
    /// plays from its URL if it airs. Returns the wait in seconds.
    fn retry_download_later(&mut self, index: usize) -> u64 {
        let (view, pos, _) = self.cache_view();
        let durations: Vec<Option<f64>> = self.videos.iter().map(|v| v.entry.duration).collect();
        let wait = rules::download_retry_s(rules::until_needed_s(view, pos, index, &durations));
        self.videos[index].dl_retry_at = Some(Instant::now() + Duration::from_secs(wait));
        wait
    }

    /// What the look-ahead walks over: each video's size (on disk, else as looked up, else estimated once a
    /// lookup gave none), whether it is on disk, whether it is stepped over, and the budget in bytes.
    fn look_ahead_inputs(&self) -> (Vec<Option<u64>>, Vec<bool>, Vec<bool>, u64) {
        let files: Vec<(u64, Option<f64>)> = self.videos.iter().filter(|v| v.on_disk).map(|v| (v.disk_bytes, v.entry.duration)).collect();
        let size = |v: &Video| match (v.on_disk, v.bytes) {
            (true, _) => Some(v.disk_bytes),
            (false, Some(b)) => Some(b),
            (false, None) => v.looked_up.then(|| rules::estimated_bytes(v.entry.duration, &files)).flatten(),
        };
        let sizes = self.videos.iter().map(size).collect();
        let on_disk = self.videos.iter().map(|v| v.on_disk).collect();
        let stepped = self.videos.iter().map(|v| v.skipped || v.dl_failed).collect();
        (sizes, on_disk, stepped, self.settings.cache_budget_mb * 1_048_576)
    }

    /// Where the look-ahead starts: the video on air, or while a slate airs, the video it leads into, since
    /// the cold-start slate carries index 0.
    fn cache_view(&self) -> (usize, f64, Source) {
        let (i, pos, source) = self.view();
        if source != Source::Slate {
            return (i, pos, source);
        }
        let next = self.live.as_ref().filter(|f| !f.filler).map(|f| (f.index, f.start_pos)).or(self.target.as_ref().map(|t| (t.index, t.pos)));
        let (i, pos) = next.unwrap_or((i, pos));
        (i, pos, source)
    }

    fn window(&self) -> Vec<usize> {
        let (sizes, on_disk, stepped, budget) = self.look_ahead_inputs();
        rules::window(self.cache_view().0, &sizes, &on_disk, &stepped, budget)
    }

    /// The video on air from its URL, or about to be: downloaded first and never deleted.
    fn first_download(&self) -> Option<usize> {
        let url_fed = self.live.as_ref().filter(|f| f.source == Source::Url && !f.filler).map(|f| f.index);
        url_fed.or(self.target.as_ref().map(|t| t.index)).filter(|&i| !self.videos[i].on_disk && !self.videos[i].dl_failed)
    }

    /// The video the downloader takes next, once it may: the first download, else the first window
    /// entry not on disk and not given up on.
    fn next_pick(&self, win: &[usize], first: Option<usize>) -> Option<usize> {
        let on_disk: Vec<bool> = self.videos.iter().map(|v| v.on_disk).collect();
        let failed: Vec<bool> = self.videos.iter().map(|v| v.dl_failed || v.skipped).collect();
        first.filter(|&u| !failed[u]).or_else(|| rules::next_download(win, &on_disk, &failed))
    }

    /// The pick asks YouTube for its size first.
    fn needs_size(&self, i: usize, view: usize, first: Option<usize>) -> bool {
        self.videos[i].bytes.is_none() && !self.videos[i].looked_up && i != view && Some(i) != first
    }

    fn cache_work(&mut self) {
        if self.videos.is_empty() || self.stopping {
            return;
        }
        let now = Instant::now();
        for v in &mut self.videos {
            if v.dl_retry_at.is_some_and(|t| now >= t) {
                (v.dl_failed, v.dl_retry_at) = (false, None);
            }
        }
        let reading = self.live.as_ref().filter(|f| f.source == Source::File).map(|f| self.file_of(f.index));
        for stray in std::mem::take(&mut self.strays) {
            if Some(&stray.path) == reading.as_ref() {
                self.strays.push(stray);
            } else if std::fs::remove_file(&stray.path).is_ok() {
                self.note_deletion(&stray.id, &stray.title, stray.bytes, String::new(), "not-in-playlist");
            } else if stray.path.exists() {
                self.strays.push(stray);
            }
        }
        let win = self.window();
        let view = self.cache_view().0;
        let fed = self.live.as_ref().filter(|f| !f.filler).map(|f| f.index);
        let url_fed = self.live.as_ref().filter(|f| f.source == Source::Url && !f.filler).map(|f| f.index);
        let target = self.target.as_ref().map(|t| t.index);
        let first = self.first_download();

        // Cancel a download that no longer belongs to the look-ahead, or that blocks the first one.
        if let Some((i, _, cancel)) = &self.downloading {
            let wanted = win.contains(i) || Some(*i) == url_fed || Some(*i) == target;
            let wrong = !wanted || first.is_some_and(|u| u != *i);
            if wrong && !cancel.load(Ordering::Relaxed) {
                self.logs.event("info", "download-cancel", json!({"index": self.number(*i), "id": self.id(*i)}));
                cancel.store(true, Ordering::Relaxed);
            }
        }

        // A failed download is asked for again on the next lap, once the viewer has passed it. The
        // window leaves failed videos out, so "outside the window" alone would retry it at once.
        let reach = {
            let (sizes, on_disk, _, budget) = self.look_ahead_inputs();
            let skipped: Vec<bool> = self.videos.iter().map(|v| v.skipped).collect();
            rules::window(view, &sizes, &on_disk, &skipped, budget)
        };
        // Deletion by playout: anything outside the window that no feeder reads.
        for i in 0..self.n() {
            if !rules::deletable(i, &win, view, fed) || Some(i) == target {
                continue;
            }
            if !reach.contains(&i) {
                let v = &mut self.videos[i];
                (v.dl_failed, v.dl_retry_at, v.dl_counted, v.hd_missing, v.below_720p) = (false, None, false, false, false);
            }
            if !self.videos[i].on_disk || self.downloading.as_ref().is_some_and(|d| d.0 == i) {
                continue;
            }
            let file = self.file_of(i);
            let bytes = self.videos[i].disk_bytes;
            if std::fs::remove_file(&file).is_ok() || !file.exists() {
                self.videos[i].on_disk = false;
                self.videos[i].disk_bytes = 0;
                // Where this video's last airing ended on the timeline, if it aired this encoder generation.
                let end = self.seams.iter().rposition(|s| s.index == i && s.source != Source::Slate).and_then(|k| self.seams.get(k + 1)).map(|s| format!("{:.6}", secs(s.offset))).unwrap_or_default();
                // The video just behind the viewer played, also when it aired before the encoder last restarted.
                let played = !end.is_empty() || (view + self.n() - 1) % self.n() == i;
                let (id, title) = (self.id(i), self.videos[i].entry.title.clone());
                self.note_deletion(&id, &title, bytes, end, if played { "played" } else { "outside-look-ahead" });
            }
        }

        // Dispatch one job when the downloader is idle.
        if rules::download_wait(self.downloading.is_some(), self.sizing, Instant::now(), self.dl_after, self.cookie_after, self.breaker.open).is_some() {
            return;
        }
        let Some(i) = self.next_pick(&win, first) else { return };
        if self.needs_size(i, view, first) {
            if self.youtube_slot().is_none() {
                return;
            }
            self.last_resolve = Some(Instant::now());
            self.sizing = true;
            let _ = self.jobs.send(Job::Size(i, self.id(i)));
        } else {
            let cancel = Arc::new(AtomicBool::new(false));
            self.downloading = Some((i, 0.0, cancel.clone()));
            self.dl_track = ytdlp::DownloadTrack::default();
            let clients = rules::download_clients(&self.settings.player_client);
            let client = clients[(self.videos[i].dl_attempts as usize).min(clients.len() - 1)].clone();
            let _ = self.jobs.send(Job::Download(i, self.id(i), cancel, client, !self.videos[i].below_720p));
        }
    }

    /// The cache's size and the GET /cache report, once a second, encoder or not.
    fn scan_cache(&mut self) {
        if self.last_scan.elapsed() >= Duration::from_secs(1) {
            self.last_scan = Instant::now();
            self.cache_bytes = std::fs::read_dir(&self.cache).map(|d| d.filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len()).sum()).unwrap_or(0);
            self.max_cache = self.max_cache.max(self.cache_bytes);
            let report = self.cache_report();
            *self.cache_snapshot.lock().unwrap() = report;
        }
    }

    fn periodic(&mut self) {
        let (index, pos, source) = self.view();
        self.note_list_change(index, &source);
        let switching = self.target.as_ref().is_some_and(|t| t.reason != "normal") || self.step != "none" || source == Source::Slate || self.enc.child.is_none() || self.view_timeline() < self.ring_settled_at;
        if self.last_state.elapsed() >= Duration::from_secs(2) && !switching && !self.videos.is_empty() && !self.stopping {
            self.last_state = Instant::now();
            let list = self.list_of(index);
            let v = json!({"playlistId": list.id, "index": index - list.start, "id": self.id(index), "position": (pos * 1000.0).round() / 1000.0, "savedAt": iso_now()});
            let file = self.state_file();
            let tmp = file.with_extension("tmp");
            if std::fs::write(&tmp, v.to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, &file);
            }
        }
        if self.last_buffer.elapsed() >= Duration::from_secs(10) {
            self.last_buffer = Instant::now();
            let playing = if source == Source::Slate { "slate".into() } else { self.id(index) };
            let (dl_id, pct) = self.downloading.as_ref().map_or((String::new(), String::new()), |d| (self.id(d.0), format!("{:.1}", d.1)));
            self.logs.csv(
                "buffer",
                &[iso_now(), self.cache_bytes.to_string(), self.videos.iter().filter(|v| v.on_disk).count().to_string(), dl_id, pct, playing, format!("{:.1}", self.enc.media), format!("{:.2}", self.read_ahead())],
            );
            self.save_run();
        }
    }


    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Control { cmd, index, id, reason, reply } => {
                // Node numbers videos within a list; the ring numbers them across all lists.
                let list = self.list_of(self.view().0);
                let by_id = id.and_then(|id| self.position_in(&list, &id).or_else(|| self.position(&id))).map(|i| i as i64);
                let index = match (by_id, index) {
                    (Some(i), _) => Ok(Some(i)),
                    (None, Some(i)) if cmd == "jump" => rules::ring_jump(i, &list).map(Some),
                    (None, i) => Ok(i),
                };
                let _ = reply.send(index.and_then(|i| self.control(&cmd, i, reason)));
            }
            Msg::Fault { kind, count, reply } => {
                let _ = reply.send(self.fault(&kind, count));
            }
            Msg::Shutdown => self.shutdown(),
            Msg::Reload { playlist, index, id, reply } => {
                let _ = reply.send(self.reload(playlist, index, id));
            }
            Msg::Playlist(id, result) => self.on_playlist(id, result),
            Msg::ExtraList(id, result) => self.on_extra_list(id, result),
            Msg::Resolved { index, id, purpose, result } => self.on_resolved(index, &id, purpose, result),
            Msg::FeederExit { seq, code, frames } => self.on_feeder_exit(seq, code, frames),
            Msg::Ingest { outage, up } => self.on_ingest(outage, up),
            Msg::EncProgress { generation, media, speed } => {
                let mut q = self.shared.q.lock().unwrap();
                if generation == q.generation && self.enc.child.is_some() {
                    if media > self.enc.media {
                        self.enc.last_progress = Instant::now();
                    }
                    self.enc.media = media;
                    self.enc.speed = speed.or(self.enc.speed);
                    q.view = BASE + ticks(media);
                    self.shared.cv.notify_all();
                }
            }
            Msg::Detect { generation, d } => {
                // A line from an earlier encoder belongs to a timeline that is gone.
                if generation != self.shared.q.lock().unwrap().generation || self.enc.child.is_none() {
                    return;
                }
                match d {
                    Detect::FreezeStart(t) => self.watch.freeze = Some((t, false)),
                    Detect::FreezeEnd(_) => self.watch.freeze = None,
                    Detect::SilenceStart(t) => self.watch.silence = Some((t, false)),
                    Detect::SilenceEnd(_) => self.watch.silence = None,
                    Detect::Rebuilt { video: true } => self.watch.freeze = None,
                    Detect::Rebuilt { video: false } => self.watch.silence = None,
                }
            }
            Msg::DlProgress { index, percent, speed_bps, eta_s, part, parts } => {
                if let Some(d) = self.downloading.as_mut().filter(|d| d.0 == index) {
                    d.1 = percent;
                    self.dl_track.progress = Some(ytdlp::Progress { percent, speed_bps, eta_s });
                    (self.dl_track.part, self.dl_track.parts) = (part, parts);
                }
            }
            Msg::Probed { id, info } => {
                if let Some(info) = info {
                    self.records.set_info(&id, info);
                    self.save_records();
                }
            }
            Msg::Downloaded { mut index, id, ok, cancelled, bytes, ms, reason, client, used_token, format, info } => {
                self.downloading = None;
                if !cancelled {
                    self.breaker_result(ok, rules::is_bot_check(&reason), false, false, &reason);
                }
                if self.id(index) != id {
                    // finished across a playlist switch
                    match self.videos.iter().position(|v| v.entry.id == id) {
                        Some(j) => index = j,
                        None => {
                            if std::fs::remove_file(self.cache.join(format!("{id}.mp4"))).is_ok() {
                                self.note_deletion(&id, "", bytes, String::new(), "not-in-playlist");
                            }
                            return;
                        }
                    }
                }
                let v = &mut self.videos[index];
                let mut below_720p = false;
                let result = if cancelled {
                    "cancel"
                } else if !ok && rules::is_cookie_problem(&reason) {
                    "cookies"
                } else if ok {
                    v.on_disk = true;
                    v.disk_bytes = bytes;
                    v.bytes = Some(bytes);
                    v.dl_attempts = 0;
                    (v.dl_retry_at, v.dl_counted, v.hd_missing) = (None, false, false);
                    below_720p = std::mem::take(&mut v.below_720p);
                    self.dl_fail_streak = 0;
                    "done"
                } else {
                    v.dl_attempts += 1;
                    self.dl_after = Instant::now() + Duration::from_secs(5);
                    v.hd_missing |= !v.below_720p && rules::is_format_missing(&reason);
                    if v.dl_attempts as usize >= rules::download_clients(&self.settings.player_client).len() {
                        v.dl_attempts = 0;
                        // A round with nothing from 720p up is followed at once by one that takes what there is.
                        v.below_720p = std::mem::take(&mut v.hd_missing);
                        if v.below_720p {
                            "below-720p"
                        } else {
                            v.dl_failed = true;
                            "skip"
                        }
                    } else {
                        "retry"
                    }
                };
                if below_720p {
                    self.logs.event("warn", "download-low-quality", json!({"index": self.number(index), "id": self.id(index), "client": client}));
                }
                if result == "skip" {
                    let wait = self.retry_download_later(index);
                    // Many videos in a row is systemic (the merge, the token server, a player client) and
                    // needs a human; one video's later rounds count once.
                    if !std::mem::replace(&mut self.videos[index].dl_counted, true) {
                        self.dl_fail_streak += 1;
                    }
                    self.logs.event("warn", "download-failed", json!({"index": self.number(index), "id": self.id(index), "reason": reason, "inARow": self.dl_fail_streak, "retryInS": wait}));
                    if self.dl_fail_streak == DOWNLOAD_FAILS_CRITICAL {
                        self.logs.event("critical", "downloads-failing", json!({"inARow": self.dl_fail_streak, "reason": reason}));
                    }
                }
                if ok && used_token {
                    self.token_refusals = 0;
                } else if rules::token_refused(used_token, &reason) {
                    self.token_refusals += 1;
                    if rules::clear_token_caches(self.token_refusals, self.token_cleared_at.map(|t| t.elapsed())) {
                        let refusals = std::mem::take(&mut self.token_refusals);
                        self.token_cleared_at = Some(Instant::now());
                        let logs = self.logs.clone();
                        let token_port = self.args.token_port;
                        std::thread::spawn(move || {
                            let cleared = ytdlp::invalidate_token_caches(token_port);
                            logs.event(if cleared { "info" } else { "warn" }, "token-caches-cleared", json!({"refusals": refusals, "ok": cleared}));
                        });
                    }
                }
                let (format_cell, resolution) = match (result, &info) {
                    ("done", Some(i)) => (format.clone(), i.width.zip(i.height).map(|(w, h)| format!("{w}x{h}")).unwrap_or_default()),
                    ("done", None) => (format.clone(), String::new()),
                    _ => (String::new(), String::new()),
                };
                if result == "done" {
                    let record = cache_info::Record { info, format: Some(format).filter(|f| !f.is_empty()), client: Some(client.clone()), finished_at: Some(iso_now()) };
                    self.records.set(&id, record);
                    self.save_records();
                }
                let attempt = self.videos[index].dl_attempts;
                self.logs.csv("downloads", &[iso_now(), self.id(index), result.into(), attempt.to_string(), bytes.to_string(), ms.to_string(), reason, client, format_cell, resolution]);
            }
        }
    }

    /// A fetch's answer as (entries, why there are none), after the test knobs.
    fn fetched(&self, result: Result<Vec<Entry>, String>) -> (Vec<Entry>, String) {
        let (mut entries, mut reason) = match result {
            Ok(e) => (e, String::new()),
            Err(r) => (vec![], r),
        };
        entries.drain(..self.args.dev.start.min(entries.len()));
        if self.args.dev.max_videos > 0 {
            entries.truncate(self.args.dev.max_videos);
        }
        if entries.is_empty() && reason.is_empty() {
            reason = "the playlist has no entries (after --start/--max-videos)".into();
        }
        (entries, reason)
    }

    fn on_playlist(&mut self, id: String, result: Result<Vec<Entry>, String>) {
        let (entries, reason) = self.fetched(result);
        // An empty list counts as a failure too, or a refetch would run every 5 s.
        let probe = self.playlist_probe.as_ref() == Some(&id);
        if probe {
            self.playlist_probe = None;
        }
        self.breaker_result(!entries.is_empty(), rules::is_bot_check(&reason), true, probe, &reason);
        // A list played from playlist.json gives way to the first fetch of it that works.
        let refresh = self.from_saved && id == self.playlist && id == self.settings.playlist_id;
        let first = if refresh {
            false
        } else {
            match playlist_action(self.videos.is_empty(), &self.playlist, &id, &self.settings.playlist_id) {
                PlaylistAction::Drop => return,
                action => action == PlaylistAction::Load,
            }
        };
        if entries.is_empty() {
            if refresh {
                self.playlist_wanted = true;
                return;
            }
            let f = playlist_failure(first, self.playlist_problem.is_some());
            // A bot check can last hours: the last list of this playlist lets a cached video play on.
            let saved = f.refetch.then(|| std::fs::read_to_string(self.logs.dir.join("playlist.json")).ok().and_then(|t| saved_playlist(&t, &id))).flatten();
            match (f.event, &saved) {
                (_, Some(saved)) => self.logs.event("warn", "playlist-from-saved", json!({"playlistId": id, "count": saved.len(), "reason": reason})),
                // a switch keeps playing the old list
                (Some(level), None) => self.logs.event(level, "playlist-failed", json!({"playlistId": id, "reason": reason, "playing": self.playlist, "refetch": f.refetch})),
                (None, None) => {}
            }
            if f.refetch {
                self.playlist_problem = Some(reason);
                self.playlist_wanted = true;
            }
            if let Some(saved) = saved {
                self.load_list(id, saved, true, None);
                self.from_saved = true;
            }
            return;
        }
        if self.playlist_problem.take().is_some() {
            self.logs.event("info", "playlist-recovered", json!({"playlistId": id}));
        }
        self.logs.write("playlist.json", &saved_playlist_json(&id, &entries));
        if refresh {
            self.from_saved = false;
            let s = self.list_named(&id);
            let shown = &mut self.videos[s.start..s.start + s.len];
            if entries.len() == s.len && entries.iter().zip(shown.iter()).all(|(e, v)| e.id == v.entry.id) {
                for (e, v) in entries.into_iter().zip(shown) {
                    v.entry = e;
                }
                self.logs.event("info", "playlist", json!({"playlistId": id, "count": s.len}));
                return;
            }
            // The list changed meanwhile: go on with the video on air, from where it is, in the new list.
            let at = self.on_air_at();
            self.load_list(id, entries, false, Some(at));
            return;
        }
        self.load_list(id, entries, first, None);
    }

    /// `first` resumes from state.json; otherwise it is a switch to the reload's video, or on from
    /// `at` (id, number in its list, position): at that id when the ring has it, else that number here.
    fn load_list(&mut self, id: String, entries: Vec<Entry>, first: bool, at: Option<(String, usize, f64)>) {
        self.from_saved = false;
        self.playlist = id.clone();
        let old = self.set_ring(Some((id, entries)));
        self.after_ring_change(old, first, at);
    }

    /// The lists the ring should hold, in play order: the configured order from where the ring
    /// starts, limited to the lists it has and `adding`.
    fn wanted_order(&self, adding: Option<&str>) -> Vec<String> {
        let ids = &self.settings.playlist_ids;
        let pivot = self.spans.first().map(|s| s.id.as_str()).filter(|id| ids.iter().any(|c| c == id)).or(adding).unwrap_or("");
        let has = |id: &String| adding == Some(id.as_str()) || self.spans.iter().any(|s| s.id == *id);
        let mut order: Vec<String> = rules::ring_order(ids, pivot).into_iter().filter(has).collect();
        if let Some(a) = adding.filter(|a| !order.iter().any(|id| id == a)) {
            order.push(a.to_string());
        }
        order
    }

    fn ring_ids(&self) -> Vec<String> {
        self.spans.iter().map(|s| s.id.clone()).collect()
    }

    /// Lay `videos` out in the wanted order, with `add` as its list's videos. Returns the old videos.
    fn set_ring(&mut self, add: Option<(String, Vec<Entry>)>) -> Vec<Video> {
        let order = self.wanted_order(add.as_ref().map(|(id, _)| id.as_str()));
        let (mut videos, mut spans) = (vec![], vec![]);
        for id in order {
            let list: Vec<Entry> = match &add {
                Some((a, entries)) if *a == id => entries.clone(),
                _ => self.spans.iter().find(|s| s.id == id).map_or(vec![], |s| self.videos[s.start..s.start + s.len].iter().map(|v| v.entry.clone()).collect()),
            };
            spans.push(Span { id, start: videos.len(), len: list.len() });
            videos.extend(list.into_iter().map(Video::of));
        }
        if let Some((id, entries)) = &add {
            self.logs.event("info", "playlist", json!({"playlistId": id, "count": entries.len()}));
        }
        self.spans = spans;
        std::mem::replace(&mut self.videos, videos)
    }

    /// Finished downloads from the last run count as on disk for their videos. Once every configured
    /// list has answered, a file no video claims goes; until then it may belong to a list still on its way.
    fn claim_kept(&mut self) {
        for v in &mut self.videos {
            if let Some(b) = self.kept.remove(&v.entry.id) {
                (v.on_disk, v.disk_bytes, v.bytes) = (true, b, Some(b));
            }
        }
        let waiting = self.settings.playlist_ids.iter().any(|id| !self.spans.iter().any(|s| s.id == *id) && !self.list_retry.contains_key(id));
        if !waiting {
            for (stray, bytes) in std::mem::take(&mut self.kept) {
                if std::fs::remove_file(self.cache.join(format!("{stray}.mp4"))).is_ok() {
                    self.note_deletion(&stray, "", bytes, String::new(), "not-in-playlist");
                }
            }
        }
    }

    /// `videos` was laid out anew: see `load_list` for `first` and `at`.
    fn after_ring_change(&mut self, old: Vec<Video>, first: bool, at: Option<(String, usize, f64)>) {
        self.claim_kept();
        if !first {
            // A switch: indexes now mean other videos. Keep files the new list has, drop the rest.
            let reading = self.live.as_ref().filter(|f| f.source == Source::File && !f.filler).map(|f| f.index);
            for (i, v) in old.iter().enumerate().filter(|(_, v)| v.on_disk) {
                let path = self.cache.join(format!("{}.mp4", v.entry.id));
                match self.videos.iter().position(|n| n.entry.id == v.entry.id) {
                    Some(j) => {
                        let n = &mut self.videos[j];
                        (n.on_disk, n.disk_bytes, n.bytes) = (true, v.disk_bytes, Some(v.disk_bytes));
                    }
                    // A feeder still reads it: the next cache pass removes it.
                    None if reading == Some(i) => self.strays.push(Stray { path, id: v.entry.id.clone(), title: v.entry.title.clone(), bytes: v.disk_bytes }),
                    None => {
                        if std::fs::remove_file(&path).is_ok() {
                            self.note_deletion(&v.entry.id, &v.entry.title, v.disk_bytes, String::new(), "not-in-playlist");
                        }
                    }
                }
            }
            if let Some((_, _, cancel)) = &self.downloading {
                cancel.store(true, Ordering::Relaxed);
            }
            self.resolved.clear();
            (self.spare, self.spare_due) = (None, None);
            (self.refresh_pending, self.break_url, self.consecutive_skips) = (None, None, 0);
            self.unavailable_streak.clear();
            let list = self.list_named(&self.playlist);
            let (start, pos) = match at {
                Some((vid, number, pos)) => self.position(&vid).map_or((self.ring_index(&list, number, None), 0.0), |j| (j, pos)),
                None => (self.switch_start().unwrap_or(list.start), 0.0),
            };
            // Seams up to the cut still name positions in the old layout.
            self.last_view = None;
            self.ring_settled_at = i64::MAX;
            if let Err(e) = self.control_at("jump", Some(start as i64), None, pos) {
                self.logs.event("warn", "playlist-switch-failed", json!({"reason": e}));
            }
            self.ring_settled_at = self.queue_end();
            return;
        }
        // A switch asked for before any list loaded names its own start; state.json is the old list's.
        if let Some(start) = self.switch_start() {
            self.set_target(start, 0.0, "coldstart", false);
            return;
        }
        let resume = std::fs::read_to_string(self.state_file()).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
        // A state file from before lists were named holds a video of the first list.
        match resume.filter(|s| s["playlistId"].as_str().is_none_or(|l| l == self.playlist)) {
            Some(s) => {
                let id = s["id"].as_str().unwrap_or("");
                let index = self.videos.iter().position(|v| v.entry.id == id).or(s["index"].as_u64().map(|i| i as usize).filter(|&i| i < self.n())).unwrap_or(0);
                let pos = s["position"].as_f64().unwrap_or(0.0);
                self.logs.event("info", "resume", json!({"index": self.number(index), "id": self.id(index), "pos": pos}));
                self.set_target(index, pos, "resume", false);
            }
            None => self.set_target(0, 0.0, "coldstart", false),
        }
    }

    /// The other configured lists join the ring one at a time, once a video is on air and no video
    /// waits for YouTube. A list that fails waits its turn and holds up no other.
    fn fetch_missing_list(&mut self) {
        if self.list_fetching || !self.ever_played || self.target.is_some() || self.breaker.open || self.videos.is_empty() {
            return;
        }
        let now = Instant::now();
        let first = self.spans.first().map_or("", |s| s.id.as_str());
        let missing = rules::ring_order(&self.settings.playlist_ids, first).into_iter().find(|id| !self.spans.iter().any(|s| s.id == *id) && self.list_retry.get(id).is_none_or(|t| now >= *t));
        let Some(id) = missing else { return };
        if self.youtube_slot().is_none() {
            return;
        }
        self.last_resolve = Some(now);
        self.list_fetching = true;
        let (yt, l, tx) = (self.yt.clone(), self.logs.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let result = yt.playlist(&format!("https://www.youtube.com/playlist?list={id}"), &l);
            let _ = tx.send(Msg::ExtraList(id, result));
        });
    }

    /// One list that will not load costs only itself: it counts toward the breaker only for a bot
    /// check, it is reported once per streak, and it is tried again later.
    fn on_extra_list(&mut self, id: String, result: Result<Vec<Entry>, String>) {
        self.list_fetching = false;
        let (entries, reason) = self.fetched(result);
        self.breaker_result(!entries.is_empty(), rules::is_bot_check(&reason), false, false, &reason);
        if !self.settings.playlist_ids.contains(&id) || self.spans.iter().any(|s| s.id == id) {
            return;
        }
        if entries.is_empty() {
            if self.list_retry.insert(id.clone(), Instant::now() + LIST_RETRY).is_none() {
                self.logs.event("warn", "playlist-failed", json!({"playlistId": id, "reason": reason, "playing": self.playlist, "refetch": true}));
            }
            self.claim_kept();
            return;
        }
        if self.list_retry.remove(&id).is_some() {
            self.logs.event("info", "playlist-recovered", json!({"playlistId": id}));
        }
        if rules::only_appends(&self.ring_ids(), &self.wanted_order(Some(&id))) {
            self.logs.event("info", "playlist", json!({"playlistId": id, "count": entries.len()}));
            self.spans.push(Span { id, start: self.videos.len(), len: entries.len() });
            self.videos.extend(entries.into_iter().map(Video::of));
            self.claim_kept();
        } else {
            let at = self.on_air_at();
            let old = self.set_ring(Some((id, entries)));
            self.after_ring_change(old, false, Some(at));
        }
    }

    /// The list a start goes back to: the one state.json names while the config still has it.
    fn start_list(&self) -> Option<String> {
        let saved = std::fs::read_to_string(self.state_file()).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
        rules::pick_list(&self.settings.playlist_ids, saved.as_ref().and_then(|s| s["playlistId"].as_str()))
    }

    /// A list that would not load starts to matter when a list ends, so that is when it goes critical.
    /// playlist.json follows the list on air: a start during a bot check can only play the saved list.
    fn note_list_change(&mut self, index: usize, source: &Source) {
        if *source == Source::Slate || self.videos.is_empty() || self.view_timeline() < self.ring_settled_at {
            return;
        }
        let Some(was) = self.last_view.replace(index) else { return };
        let (from, to) = (self.list_of(was), self.list_of(index));
        let finished = was + 1 == from.start + from.len;
        let missing: Vec<&String> = self.settings.playlist_ids.iter().filter(|id| finished && !self.spans.iter().any(|s| s.id == **id)).collect();
        let level = if missing.is_empty() { "info" } else { "critical" };
        let missing = (!missing.is_empty()).then_some(missing);
        if from.id != to.id {
            self.logs.event(level, "playlist-advance", json!({"from": from.id, "to": to.id, "count": to.len, "finished": finished, "missing": missing}));
            let entries: Vec<Entry> = self.videos[to.start..to.start + to.len].iter().map(|v| v.entry.clone()).collect();
            self.logs.write("playlist.json", &saved_playlist_json(&to.id, &entries));
        } else if finished && was != index && index == to.start {
            self.logs.event(level, "playlist-restart", json!({"playlistId": to.id, "count": to.len, "missing": missing}));
        }
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.videos.iter().position(|v| v.entry.id == id)
    }

    /// Takes the pending switch's start in the list it went to.
    fn switch_start(&mut self) -> Option<usize> {
        let (number, id) = self.switch_to.take()?;
        Some(self.ring_index(&self.list_named(&self.playlist), number, id.as_deref()))
    }

    fn state_file(&self) -> PathBuf {
        self.args.paths.data.join("state.json")
    }

    /// Live fields apply now; ingest, key and encoder wait for a restart, except in needs-stream-key,
    /// where a working key starts the encoder. With no `playlist` named the stream stays on the list on air.
    fn reload(&mut self, playlist: Option<String>, index: Option<usize>, id: Option<String>) -> Result<Value, String> {
        let mut new = read_settings(&self.args)?;
        if let Some(p) = playlist.as_ref().filter(|p| !new.playlist_ids.contains(p)) {
            return Err(format!("playlist {p} is not in config.json"));
        }
        let on_air = if self.videos.is_empty() { self.settings.playlist_id.clone() } else { self.list_of(self.view().0).id };
        if let Some(want) = playlist.clone().or_else(|| rules::pick_list(&new.playlist_ids, Some(&on_air))) {
            new.playlist_id = want;
        }
        self.logs.add_key(&new.stream_key);
        let ready = config::stream_ready(&new);
        let old = &self.settings;
        if ready.is_err() {
            // An unusable new key changes nothing about the key that runs.
            (new.stream_key, new.key_error) = (old.stream_key.clone(), old.key_error.clone());
        }
        let plan = config::reload_plan(old, &new);
        let waiting = self.waiting_for_key;
        let running = if waiting { new } else { Settings { ingest_url: old.ingest_url.clone(), stream_key: old.stream_key.clone(), encoder: old.encoder.clone(), ..new } };
        if running.read_ahead_seconds != old.read_ahead_seconds {
            self.shared.q.lock().unwrap().ahead = ticks(running.read_ahead_seconds);
            self.shared.cv.notify_all();
        }
        *self.yt.player_client.lock().unwrap() = running.player_client.clone();
        if running.cookies_from_browser != old.cookies_from_browser {
            *self.yt.cookies.lock().unwrap() = running.cookies_from_browser.clone();
            // A new setting gets its own try at once, and its own event if it fails too.
            (self.cookie_after, self.cookie_problem) = (Instant::now(), None);
        }
        let want = running.playlist_id.clone();
        let switch = want != on_air || (playlist.is_some() && (index.is_some() || id.is_some()));
        self.settings = running;
        let restart = !waiting && plan == config::Reload::Restart;
        let key = key_after_reload(waiting, self.key_problem.is_some(), ready);
        self.logs.event("info", "reload", json!({"plan": format!("{plan:?}"), "restartRequired": restart, "playlistSwitch": switch, "streamKeyProblem": key.problem}));
        if let (Some((level, kind)), Some(reason)) = (key.event, &key.problem) {
            self.logs.event(level, kind, json!({"reason": reason, "running": "the running key carries on until the supervisor restarts"}));
        }
        self.key_problem = key.problem.clone();
        if key.start_encoder {
            self.waiting_for_key = false;
            self.start_encoder();
        }
        self.apply_lists(&want, switch, index, id);
        Ok(json!({"applied": true, "restartRequired": restart, "streamKeyProblem": key.problem}))
    }

    /// Bring the ring in line with the config and go where a reload asked.
    fn apply_lists(&mut self, want: &str, switch: bool, number: Option<usize>, id: Option<String>) {
        let order = self.wanted_order(None);
        if switch && !order.iter().any(|l| l == want) {
            // Until the list lands, the ring plays on as it is.
            self.playlist_wanted = true;
            self.switch_to = Some((number.unwrap_or(0), id));
            return;
        }
        if !switch && !self.videos.is_empty() {
            // Back on the list on air before an earlier switch landed. A list played from its saved
            // copy keeps asking for the real one.
            self.playlist_wanted &= self.from_saved;
            self.switch_to = None;
        }
        let reordered = !self.spans.is_empty() && order != self.ring_ids();
        if switch {
            self.playlist = want.to_string();
            if reordered {
                self.switch_to = Some((number.unwrap_or(0), id));
                let old = self.set_ring(None);
                self.after_ring_change(old, false, None);
            } else {
                let t = self.ring_index(&self.list_named(want), number.unwrap_or(0), id.as_deref());
                if let Err(e) = self.control_at("jump", Some(t as i64), None, 0.0) {
                    self.logs.event("warn", "playlist-switch-failed", json!({"reason": e}));
                }
            }
        } else if reordered {
            let at = self.on_air_at();
            let old = self.set_ring(None);
            self.after_ring_change(old, false, Some(at));
        }
    }

    fn on_resolved(&mut self, index: usize, id: &str, purpose: Purpose, result: Result<Resolved, String>) {
        let key = (index, purpose == Purpose::Size);
        self.resolving.remove(&key);
        if purpose == Purpose::Size {
            self.sizing = false;
        }
        let probe = self.probe_key == Some(key);
        if probe {
            self.probe_key = None;
        }
        let reason = result.as_ref().err().cloned().unwrap_or_default();
        let per_video = rules::is_video_unavailable(&reason);
        let counts = rules::unavailable_counts(&mut self.unavailable_streak, result.is_ok(), per_video, index);
        self.breaker_result(result.is_ok(), rules::is_bot_check(&reason), counts, probe, &reason);
        if self.id(index) != id {
            return; // resolved across a playlist switch
        }
        let mut r = match result {
            Ok(r) => r,
            Err(reason) => {
                self.logs.event("warn", "resolve-failed", json!({"index": self.number(index), "id": self.id(index), "purpose": format!("{purpose:?}"), "reason": reason}));
                // Not the video's fault: nothing is retried or skipped, the call runs again after COOKIE_RETRY.
                if rules::is_cookie_problem(&reason) {
                    return;
                }
                match purpose {
                    Purpose::Size => {
                        self.videos[index].dl_failed = true;
                        self.retry_download_later(index);
                        self.logs.csv("downloads", &[iso_now(), self.id(index), "skip".into(), "1".into(), "0".into(), "0".into(), reason, self.settings.player_client.clone()]);
                    }
                    // The video itself will not play: the ladder skips it, breaker open or not.
                    Purpose::Play | Purpose::Probe if per_video => match self.target.clone().filter(|t| t.index == index) {
                        Some(t) => self.fail(index, t.pos, "unavailable", json!({"reason": reason})),
                        // Not on air or next (the "prev" pre-resolve): skipped, so it is not asked for again.
                        None => {
                            self.videos[index].skipped = true;
                            self.logs.event("warn", "skip", json!({"index": self.number(index), "id": self.id(index), "why": "unavailable", "detail": {"reason": reason}}));
                        }
                    },
                    // Not the video's fault while YouTube is off limits: no retry, no skip, the
                    // target waits (slate or a cached file) until the breaker closes.
                    Purpose::Play if self.breaker.open => {}
                    Purpose::Play => {
                        if let Some(t) = self.target.clone().filter(|t| t.index == index) {
                            self.fail(index, t.pos, "resolve", json!({"reason": reason}));
                        }
                    }
                    // Try again in a minute, not at the next free slot.
                    Purpose::Spare => delay_spare(&mut self.spare_due, index, Instant::now()),
                    Purpose::Refresh | Purpose::Probe => {}
                }
                return;
            }
        };
        let number = self.number(index);
        if let Some((_, count)) = self.break_url.as_mut().filter(|(i, _)| *i == index) {
            r.video = rules::mangle_sig(&r.video);
            r.audio = rules::mangle_sig(&r.audio);
            self.logs.event("info", "fault-applied", json!({"fault": "break-url", "index": number}));
            if let Some(c) = count {
                *c -= 1;
                if *c == 0 {
                    self.break_url = None;
                }
            }
        }
        if let Some(v) = self.videos.get_mut(index) {
            v.looked_up = true;
            v.bytes = v.bytes.or(r.bytes);
            v.entry.duration = r.duration.or(v.entry.duration);
        }
        if purpose == Purpose::Spare {
            if self.target.as_ref().is_some_and(|t| t.index == index) && !self.fresh_url(index) {
                // A retry is already waiting on this video: the spare is its resolve.
                self.resolved.insert(index, (r, Instant::now()));
            } else if self.live.as_ref().is_some_and(|f| f.index == index && !f.filler) {
                store_spare(&mut self.spare, &mut self.spare_due, Spare { index, id: id.to_string(), r, at: Instant::now() }, Instant::now());
            }
            return;
        }
        self.resolved.insert(index, (r, Instant::now()));
        if purpose == Purpose::Refresh {
            self.refresh_pending = Some(index);
        }
    }

    fn on_feeder_exit(&mut self, seq: u64, code: Option<i32>, frames: u64) {
        if let Some(m) = self.metas.remove(&seq) {
            self.seam_rows += 1;
            self.logs.csv(
                "seams",
                &[
                    seq.to_string(), m.name, m.started_iso, format!("{:.6}", secs(m.offset)), frames.to_string(),
                    code.map_or("killed".into(), |c| c.to_string()), iso_now(), m.index.to_string(), m.source.name().into(),
                    format!("{:.3}", m.start_pos), m.reason.into(),
                ],
            );
        }
        if self.live.as_ref().is_none_or(|f| f.seq != seq) {
            return; // cut on purpose; already handled
        }
        let f = self.live.as_ref().unwrap();
        let (index, filler, source, start_pos, offset) = (f.index, f.filler, f.source.clone(), f.start_pos, f.offset);
        let last = self.shared.q.lock().unwrap().live.as_ref().and_then(|l| l.last_pts);
        self.cut_live();
        let fed = last.map_or(start_pos, |p| rules::fed_pos(start_pos, offset, p + FRAME));
        if filler || self.stopping {
            return;
        }
        let ok = code == Some(0);
        if rules::ended_early(ok, fed, self.duration(index)) {
            if source == Source::File && frames == 0 {
                // A zero-filled or truncated file (a power cut) fails before its first frame: the retry plays the URL.
                // A failure after frames keeps the file, so a crash mid-video never re-downloads it.
                let file = self.file_of(index);
                if std::fs::remove_file(&file).is_ok() {
                    let (id, title, bytes) = (self.id(index), self.videos[index].entry.title.clone(), self.videos[index].disk_bytes);
                    self.note_deletion(&id, &title, bytes, String::new(), "unreadable");
                }
                (self.videos[index].on_disk, self.videos[index].disk_bytes) = (false, 0);
                self.logs.event("warn", "cache-file-dropped", json!({"index": self.number(index), "id": self.id(index), "removed": !file.exists()}));
            }
            self.fail(index, fed, if ok { "early-eof" } else { "exit" }, json!({"code": code, "frames": frames, "fed": fed, "duration": self.duration(index), "source": source.name()}));
        } else {
            self.consecutive_skips = 0;
            // A video played to its end (short videos never reach the 5 min mark).
            self.hold.healthy();
            if self.target.is_none() {
                let next = self.next_playable(index + 1);
                self.set_target(next, 0.0, "normal", true);
            }
        }
    }


    /// GET /cache: the cache against its budget, the next download, every video from the one on air
    /// through the look-ahead and the last deletions, read from the rules `cache_work` follows.
    fn cache_report(&self) -> Value {
        let deletions: Vec<Value> = self.deletions.iter().map(|d| json!({"at": d.at, "id": d.id, "title": d.title, "bytes": d.bytes, "reason": d.reason})).collect();
        let (sizes, on_disk, stepped, budget) = self.look_ahead_inputs();
        let mut report = json!({"cacheBytes": self.cache_bytes, "budgetBytes": budget, "next": self.named_next("nothing", None, None), "videos": [], "deletions": deletions});
        if self.videos.is_empty() {
            return report;
        }
        let (view, pos, source) = self.cache_view();
        let rows = rules::look_ahead(view, &sizes, &on_disk, &stepped, budget);
        let durations: Vec<Option<f64>> = self.videos.iter().map(|v| v.entry.duration).collect();
        let downloading = self.downloading.as_ref().map(|d| d.0);
        let row = |&(i, ahead): &(usize, rules::Ahead)| {
            let v = &self.videos[i];
            let list = self.list_of(i);
            let state = if i == view {
                "on-air"
            } else if downloading == Some(i) {
                "downloading"
            } else if ahead == rules::Ahead::NoRoom {
                "waiting-for-room"
            } else if v.on_disk {
                "cached"
            } else if v.skipped {
                "skipped"
            } else if v.dl_failed {
                "failed"
            } else if v.bytes.is_none() {
                "size-unknown"
            } else {
                "queued"
            };
            let download = (downloading == Some(i)).then(|| {
                let p = self.dl_track.progress.unwrap_or_default();
                json!({"percent": self.downloading.as_ref().map_or(0.0, |d| d.1), "speedBps": p.speed_bps, "etaS": p.eta_s, "part": self.dl_track.part, "parts": self.dl_track.parts})
            });
            let room_at = (ahead == rules::Ahead::NoRoom).then(|| rules::room_in_s(view, pos, i, &sizes, &on_disk, &stepped, budget, &durations)).flatten().map(|s| iso(unix_ms() + (s * 1000.0) as u64));
            let file = v.on_disk.then(|| {
                let r = self.records.get(&v.entry.id);
                let info = r.and_then(|r| r.info.clone()).unwrap_or_default();
                let kbps = v.entry.duration.filter(|d| *d > 0.0).map(|d| (v.disk_bytes as f64 * 8.0 / d / 1000.0).round() as u64);
                json!({"width": info.width, "height": info.height, "fps": info.fps, "vcodec": info.vcodec, "acodec": info.acodec, "kbps": kbps, "format": r.and_then(|r| r.format.clone()), "client": r.and_then(|r| r.client.clone()), "finishedAt": r.and_then(|r| r.finished_at.clone())})
            });
            json!({
                "index": i - list.start, "playlistId": (!list.id.is_empty()).then_some(list.id), "id": v.entry.id, "title": v.entry.title, "duration": v.entry.duration,
                "state": state, "source": (i == view).then(|| source.name()), "bytes": if v.on_disk { Some(v.disk_bytes) } else { v.bytes }, "lookedUp": v.looked_up,
                "download": download, "retryAt": v.dl_retry_at.filter(|_| v.dl_failed).map(iso_at), "roomAt": room_at, "file": file,
            })
        };
        let videos: Vec<Value> = rows.iter().map(row).collect();
        report["next"] = self.next_download(&rows, &videos, view);
        report["videos"] = Value::Array(videos);
        report
    }

    /// `next` in GET /cache: why the downloader waits, or which video it takes and when. `videos` are
    /// the report's rows for `rows`, whose times it reuses.
    fn next_download(&self, rows: &[(usize, rules::Ahead)], videos: &[Value], view: usize) -> Value {
        let win: Vec<usize> = rows.iter().filter(|r| r.1 == rules::Ahead::Window).map(|r| r.0).collect();
        let first = self.first_download();
        let pick = self.next_pick(&win, first);
        let retry = rows.iter().enumerate().filter_map(|(k, &(i, _))| Some((self.videos[i].dl_retry_at.filter(|_| self.videos[i].dl_failed)?, k, i))).min();
        // With nothing else to fetch, a pause holds back the failed video's next try.
        let held = pick.or(retry.map(|r| r.2));
        let now = Instant::now();
        if let Some(wait) = rules::download_wait(self.downloading.is_some(), self.sizing, now, self.dl_after, self.cookie_after, self.breaker.open) {
            return match wait {
                rules::DownloadWait::Downloading => self.named_next("downloading", None, self.downloading.as_ref().map(|d| d.0)),
                rules::DownloadWait::SizeLookup => self.named_next("size-lookup", None, pick),
                rules::DownloadWait::AfterFailure => self.named_next("after-failure", Some(iso_at(self.dl_after)), held),
                rules::DownloadWait::Cookies => self.named_next("cookies", Some(iso_at(self.cookie_after)), held),
                rules::DownloadWait::YoutubePaused => self.named_next("youtube-paused", self.breaker_retry_iso(), held),
            };
        }
        if let Some(i) = pick {
            // A size lookup is a YouTube call, so it also waits out the spacing between calls.
            let spaced = self.last_resolve.map(|t| t + Duration::from_secs_f64(rules::RESOLVE_SPACING_S)).filter(|&t| t > now && self.needs_size(i, view, first));
            return match spaced {
                Some(t) => self.named_next("size-lookup", Some(iso_at(t)), Some(i)),
                None => self.named_next("now", None, Some(i)),
            };
        }
        let at_of = |k: usize, key: &str| videos[k][key].as_str().map(String::from);
        if let Some((_, k, i)) = retry {
            return self.named_next("retry", at_of(k, "retryAt"), Some(i));
        }
        match rows.iter().position(|r| r.1 == rules::Ahead::NoRoom) {
            Some(k) => self.named_next("room", at_of(k, "roomAt"), Some(rows[k].0)),
            None => self.named_next("nothing", None, None),
        }
    }

    fn named_next(&self, when: &str, at: Option<String>, video: Option<usize>) -> Value {
        // A download keeps its index until its job ends, also after a reload shrank the ring.
        let video = video.filter(|&i| i < self.videos.len());
        let list = video.map(|i| self.list_of(i));
        let v = video.map(|i| &self.videos[i]);
        json!({
            "when": when, "at": at, "index": video.zip(list.as_ref()).map(|(i, l)| i - l.start), "playlistId": list.filter(|l| !l.id.is_empty()).map(|l| l.id),
            "id": v.map(|v| v.entry.id.clone()), "title": v.map(|v| v.entry.title.clone()),
        })
    }

    /// A file the cache removed: a row of the deletes CSV (`end`: where its last airing ended on the
    /// timeline, if it aired this encoder generation) and the newest of the deletions kept for /cache.
    fn note_deletion(&mut self, id: &str, title: &str, bytes: u64, end: String, reason: &'static str) {
        self.logs.csv("deletes", &[iso_now(), id.to_string(), bytes.to_string(), format!("{:.6}", secs(self.view_timeline())), end, reason.to_string()]);
        self.deletions.push_front(Deletion { at: iso_now(), id: id.to_string(), title: title.to_string(), bytes, reason });
        self.deletions.truncate(DELETIONS_KEPT);
    }

    /// Writes the records of the files still on disk or adopted, and drops the rest.
    fn save_records(&mut self) {
        let keep: HashSet<String> = self.videos.iter().filter(|v| v.on_disk).map(|v| v.entry.id.clone()).chain(self.kept.keys().cloned()).collect();
        self.records.save(|id| keep.contains(id));
    }

    /// Files adopted at start with no streams on record (a 3.1 download) are read with ffmpeg, off the control loop.
    fn probe_kept(&self) {
        let missing: Vec<String> = self.kept.keys().filter(|id| self.records.get(id).is_none_or(|r| r.info.is_none())).cloned().collect();
        if missing.is_empty() {
            return;
        }
        let (tx, ffmpeg, cache) = (self.tx.clone(), self.args.paths.ffmpeg.clone(), self.cache.clone());
        std::thread::spawn(move || {
            for id in missing {
                let info = cache_info::probe(&ffmpeg, &cache.join(format!("{id}.mp4")));
                let _ = tx.send(Msg::Probed { id, info });
            }
        });
    }

    /// Build outside the lock, then swap, so the API thread never waits on status building.
    fn publish_status(&self) {
        let v = self.status();
        *self.snapshot.lock().unwrap() = v;
    }

    fn status(&self) -> Value {
        let (index, pos, source) = self.view();
        let mut head = status_head(
            self.stopping,
            self.waiting_for_key,
            self.key_problem.as_deref(),
            self.playlist_problem.as_deref().filter(|_| self.videos.is_empty()),
            self.ever_played,
            self.enc.child.is_none() || self.step != "none",
        );
        let v = self.videos.get(index);
        let list = self.list_of(index);
        // One lock per statement: json! keeps its temporaries (and their guards) alive to the end.
        let token = { let t = self.token.lock().unwrap(); json!({"state": t.state, "restarts": t.restarts, "server": t.server}) };
        let generation = self.shared.q.lock().unwrap().generation;
        let uptime_s = self.enc.child.is_some().then(|| self.enc.started.elapsed().as_secs());
        let mut body = json!({
            "version": streamloop_common::version::VERSION,
            "playing": {"index": index - list.start, "playlistId": (!list.id.is_empty()).then(|| list.id.clone()), "id": v.map(|v| v.entry.id.clone()), "title": v.map(|v| v.entry.title.clone()), "source": source.name(), "position": (pos * 1000.0).round() / 1000.0, "duration": v.and_then(|v| v.entry.duration), "spareReady": self.spare.as_ref().is_some_and(|s| s.index == index)},
            "timeline": secs(self.view_timeline()),
            "readAheadSeconds": (self.read_ahead() * 100.0).round() / 100.0,
            "cacheBytes": self.cache_bytes,
            "downloading": self.downloading.as_ref().map(|d| json!({"index": self.number(d.0), "percent": d.1})),
            "encoder": {"alive": self.enc.child.is_some(), "restarts": self.enc.restarts, "generation": generation, "mediaTime": self.enc.media, "speed": self.enc.speed, "cpuPercent": round2(self.cpu.encoder), "uptimeS": uptime_s},
            "cpu": {"encoder": round2(self.cpu.encoder), "feeder": round2(self.cpu.feeder), "system": round2(self.cpu.system)},
            "tokenServer": token,
            "recovery": {"step": self.step, "retries": v.map_or(0, |v| v.retries)},
            "watchdog": {"last": self.watch.last},
            "playlistCount": list.len,
            "hold": self.hold.holding(self.now_s()).then(|| json!({"reason": "every video in the playlist failed; the slate airs until the next try", "level": self.hold.level, "until": iso(unix_ms() + ((self.hold.until.unwrap_or(0.0) - self.now_s()).max(0.0) * 1000.0) as u64)})),
            "youtube": {"breaker": if self.breaker.open { "open" } else { "closed" }, "retryAt": self.breaker_retry_iso(), "level": self.breaker.level, "failures": self.breaker.failures, "cookieProblem": self.cookie_problem, "bot": self.breaker.bot},
        });
        if let (Some(h), Some(b)) = (head.as_object_mut(), body.as_object_mut()) {
            h.append(b);
        }
        head
    }

    /// `reason` is the caller's note for `restart-encoder`; the other commands ignore it.
    fn control(&mut self, cmd: &str, index: Option<i64>, reason: Option<String>) -> Result<Value, String> {
        self.control_at(cmd, index, reason, 0.0)
    }

    /// `control` with the target video starting at `pos` instead of its beginning.
    fn control_at(&mut self, cmd: &str, index: Option<i64>, reason: Option<String>, pos: f64) -> Result<Value, String> {
        if self.stopping {
            return Err("stopping".into());
        }
        if cmd == "restart-encoder" {
            if self.enc.child.is_none() {
                return if self.waiting_for_key {
                    Err("needs-stream-key: no encoder runs until a reload brings a working key".into())
                } else {
                    Ok(json!({"accepted": true, "alreadyRestarting": true}))
                };
            }
            self.logs.event("info", "encoder-restart-requested", json!({"reason": reason}));
            self.encoder_down("restart requested");
            return Ok(json!({"accepted": true}));
        }
        let view = self.view().0;
        let t = rules::control_target(cmd, index, view, self.n())?;
        self.cut_live();
        // The kept second is on air whatever it is; a later cut_filler only drops a new slate.
        self.filler_since = None;
        let source = if self.videos[t].on_disk { Source::File } else { Source::Url };
        let flushed = self.shared.q.lock().unwrap().flush_keeping(0, rules::cut_margin(&source, pos));
        let cut = self.queue_end();
        self.control_seq += 1;
        self.count("controls");
        self.videos[t].skipped = false;
        self.videos[t].retries = 0;
        self.hold.until = None;
        self.step = "none";
        self.set_target(t, pos, "control", false);
        self.logs.csv("controls", &[unix_ms().to_string(), cmd.into(), index.map_or(String::new(), |i| self.number(i as usize).to_string()), self.number(t).to_string(), self.id(t), format!("{:.6}", secs(cut)), flushed.to_string()]);
        self.logs.event("info", "control", json!({"cmd": cmd, "seq": self.control_seq, "from": self.number(view), "target": self.number(t), "id": self.id(t), "cutOffset": secs(cut), "flushedBytes": flushed}));
        self.tick();
        Ok(json!({"accepted": true, "seq": self.control_seq, "targetIndex": self.number(t), "targetId": self.id(t), "cutOffset": secs(cut)}))
    }

    fn fault(&mut self, kind: &str, count: Option<u32>) -> Result<Value, String> {
        self.logs.event("info", "fault", json!({"fault": kind, "count": count}));
        match kind {
            "kill-feeder" | "stall-feeder" => {
                let f = self.live.as_ref().ok_or("no live feeder")?;
                let child = f.child.lock().unwrap();
                if kind == "kill-feeder" {
                    procs::kill_tree(child.id());
                } else if !procs::suspend(&child) {
                    return Err("suspend failed".into());
                }
            }
            "break-url" => {
                let index = self.live.as_ref().filter(|f| !f.filler).map(|f| f.index).or(self.target.as_ref().map(|t| t.index)).ok_or("nothing playing")?;
                self.break_url = Some((index, count));
                self.resolved.remove(&index);
                self.spare = None;
            }
            "freeze-video" | "mute-audio" => {
                let index = self.live.as_ref().filter(|f| !f.filler).map(|f| f.index).ok_or("no live video feeder")?;
                let fault = if kind == "freeze-video" { media::FeederFault::Freeze } else { media::FeederFault::Mute };
                let (_, fed, _) = self.cut_live().unwrap();
                // The restart at P_fed picks the fault up in start_feeder and keeps it until the watchdog acts.
                self.set_target(index, fed, "fault", false);
                self.watch.fault = Some((index, fault));
            }
            "kill-encoder" => {
                procs::kill_tree(self.enc.child.as_ref().ok_or("no encoder")?.id());
            }
            "kill-token-server" => self.token.lock().unwrap().kill = true,
            "bot-check" => {
                self.fake_bot = true;
                let i = self.view().0;
                self.request_resolve(i, Purpose::Probe);
            }
            _ => return Err(format!("unknown fault {kind:?}")),
        }
        Ok(json!({"accepted": true, "kind": kind}))
    }

    fn save_run(&self) {
        let (a, d, st) = (&self.args, &self.args.dev, &self.settings);
        let token = { let t = self.token.lock().unwrap(); json!({"state": t.state, "restarts": t.restarts, "server": t.server}) };
        let v = json!({
            "startedAt": self.started_at, "endedAt": if self.stopping { Some(unix_ms()) } else { None },
            "root": a.paths.root, "data": a.paths.data, "config": a.config,
            "target": config::target_url(st), "encoder": st.encoder, "baseOffset": secs(BASE),
            "readAheadSeconds": st.read_ahead_seconds, "playlistId": st.playlist_id, "budgetBytes": st.cache_budget_mb * 1_048_576,
            "playerClient": st.player_client, "hours": d.hours, "limitRate": d.limit_rate, "start": d.start, "maxVideos": d.max_videos,
            "urlTtlS": d.url_ttl, "urlRefreshMarginS": d.refresh_margin, "debugFaults": a.debug_faults, "entries": self.n(),
            "seams": self.seam_rows, "encoderExitedEarly": self.counts.contains_key("encoderExits"),
            "maxCacheBytes": self.max_cache, "counts": self.counts,
            "skipped": self.videos.iter().filter(|v| v.skipped).map(|v| v.entry.id.clone()).collect::<Vec<_>>(),
            "tokenServer": token,
        });
        self.logs.write("run.json", &serde_json::to_string_pretty(&v).unwrap());
    }

    fn shutdown(&mut self) {
        self.shutdown_code(0);
    }

    fn shutdown_code(&mut self, code: i32) {
        self.stopping = true;
        self.logs.event("info", "shutdown", json!({"code": code}));
        // The process exits before the pumps report, so the live feeder's seams row is written here.
        let frames = self.shared.q.lock().unwrap().live.as_ref().map_or(0, |l| l.frames);
        let live = self.live.as_ref().map(|f| f.seq);
        self.cut_live();
        if let Some(seq) = live {
            self.on_feeder_exit(seq, None, frames);
        }
        if let Some((_, _, c)) = &self.downloading {
            c.store(true, Ordering::Relaxed);
        }
        self.token.lock().unwrap().stop = true;
        // Let the writer drop the encoder's stdin so it flushes and ends the RTMP stream cleanly.
        {
            let mut q = self.shared.q.lock().unwrap();
            q.shutdown = true;
            self.shared.cv.notify_all();
        }
        if let Some(mut c) = self.enc.child.take() {
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until && matches!(c.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(100));
            }
            procs::kill_tree(c.id());
        }
        std::thread::sleep(Duration::from_millis(500)); // downloader and token watchdog see their flags
        self.save_run();
        std::process::exit(code);
    }
}


/// Keeps finished downloads (`<id>.mp4`; yt-dlp only renames a whole file to that) and removes the
/// rest: `.part`, `.fNNN.` formats, `.temp.`, `.ytdl`, empty files. Returns id to bytes kept.
fn adopt_cache(cache: &std::path::Path) -> HashMap<String, u64> {
    let _ = std::fs::create_dir_all(cache);
    let mut kept = HashMap::new();
    for e in std::fs::read_dir(cache).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let id = name.strip_suffix(".mp4").filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        match (id, e.metadata()) {
            (Some(id), Ok(m)) if m.is_file() && m.len() > 0 => {
                kept.insert(id.to_string(), m.len());
            }
            _ => {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    kept
}

/// playlist.json: the list with the id it came from, so a fallback never plays another playlist.
fn saved_playlist_json(id: &str, entries: &[Entry]) -> String {
    let list: Vec<Value> = entries.iter().map(|e| json!({"id": e.id, "title": e.title, "duration": e.duration})).collect();
    serde_json::to_string_pretty(&json!({"playlistId": id, "entries": list})).unwrap()
}

/// The saved list of playlist `id`, if playlist.json holds that one (an older file without an id never matches).
fn saved_playlist(text: &str, id: &str) -> Option<Vec<Entry>> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v["playlistId"].as_str() != Some(id) {
        return None;
    }
    let entries: Vec<Entry> = v["entries"]
        .as_array()?
        .iter()
        .filter_map(|e| Some(Entry { id: e["id"].as_str().filter(|i| !i.is_empty())?.into(), title: e["title"].as_str().unwrap_or("").into(), duration: e["duration"].as_f64() }))
        .collect();
    (!entries.is_empty()).then_some(entries)
}

fn downloader(jobs: Receiver<Job>, yt: Arc<Ytdlp>, logs: Logs, tx: Sender<Msg>, cache: PathBuf, ffmpeg: PathBuf) {
    for job in jobs {
        match job {
            Job::Size(index, id) => {
                let result = yt.resolve(&id, &logs);
                let _ = tx.send(Msg::Resolved { index, id, purpose: Purpose::Size, result });
            }
            Job::Download(index, id, cancel, client, hd) => {
                let started = Instant::now();
                let file = cache.join(format!("{id}.mp4"));
                let mut track = ytdlp::DownloadTrack::default();
                let mut sent = (-1.0, 0);
                let out = yt.download(&client, &id, &file, hd, &logs, &cancel, |_| {}, |line| {
                    if !track.line(line) {
                        return;
                    }
                    let p = track.progress.unwrap_or_default();
                    if rules::progress_due(sent, p.percent, track.part) {
                        sent = (p.percent, track.part);
                        let _ = tx.send(Msg::DlProgress { index, percent: p.percent, speed_bps: p.speed_bps, eta_s: p.eta_s, part: track.part, parts: track.parts });
                    }
                });
                let ok = out.ok && !out.cancelled && file.exists();
                // yt-dlp leaves .part and per-format files behind; only the merged file stays.
                for e in std::fs::read_dir(&cache).into_iter().flatten().flatten() {
                    let p = e.path();
                    if e.file_name().to_string_lossy().starts_with(&id) && (p != file || !ok) {
                        let _ = std::fs::remove_file(&p);
                    }
                }
                let bytes = if ok { std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0) } else { 0 };
                let info = if ok { cache_info::probe(&ffmpeg, &file) } else { None };
                let reason = if ok || out.cancelled { String::new() } else { ytdlp::describe_error(&out.stderr, None) };
                let used_token = out.stdout.contains("[pot");
                let _ = tx.send(Msg::Downloaded { index, id, ok, cancelled: out.cancelled, bytes, ms: started.elapsed().as_millis(), reason, client, used_token, format: track.format, info });
            }
        }
    }
}

/// Asks for the token server's identity while it is unknown. `ask` runs only while `server` is `None`:
/// a missing answer is asked again on the next answering ping, and a known one stays until a spawn clears it.
fn fill_identity(server: &mut Option<String>, ask: impl FnOnce() -> Option<String>) {
    if server.is_none() {
        *server = ask();
    }
}

/// Adopt a running PO-token server, or own one; replace it when it dies or hangs.
fn token_watchdog(state: Arc<Mutex<TokenState>>, paths: Paths, port: u16, logs: Logs) {
    let mut owned: Option<Child> = None;
    let spawn = |logs: &Logs| {
        let Some(cmd) = ytdlp::token_server_command(&paths, port) else {
            logs.event("critical", "token-server-spawn-failed", json!({"error": "The token server is missing. Install the full ZIP."}));
            return None;
        };
        match ytdlp::spawn_token_server(&cmd, logs) {
            Ok(c) => {
                logs.event("info", "token-server-spawn", json!({"pid": c.id(), "exe": cmd.0.to_string_lossy()}));
                Some(c)
            }
            Err(e) => {
                logs.event("critical", "token-server-spawn-failed", json!({"error": e.to_string()}));
                None
            }
        }
    };
    // A `None` identity is asked again by the loop on the next answering ping, adopted or owned.
    if ytdlp::ping(port) {
        let server = ytdlp::server_identity(port);
        let mut s = state.lock().unwrap();
        s.state = "adopted";
        s.server = server.clone();
        logs.event("info", "token-server-adopt", json!({"port": port, "server": server}));
    } else {
        owned = spawn(&logs);
        let mut s = state.lock().unwrap();
        s.state = if owned.is_some() { "owned" } else { "down" };
        s.server = None;
    }
    let mut next_ping = Instant::now() + Duration::from_secs(15);
    let mut failed_pings = 0;
    let mut backoff_level = 0;
    let mut restart_at: Option<Instant> = None;
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let (kill, stop) = {
            let mut s = state.lock().unwrap();
            (std::mem::take(&mut s.kill), s.stop)
        };
        if stop {
            if let Some(c) = owned.take() {
                procs::kill_tree(c.id());
            }
            return;
        }
        if kill {
            match owned.as_mut() {
                Some(c) => {
                    procs::kill_tree(c.id());
                }
                None => {
                    if let Some(pid) = procs::pid_on_port(port) {
                        procs::kill_tree(pid);
                    }
                }
            }
        }
        let exited = owned.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(Some(_))));
        if Instant::now() >= next_ping && restart_at.is_none() {
            if ytdlp::ping(port) {
                // Copy out so the HTTP call runs without the lock that the status API reads.
                let mut server = state.lock().unwrap().server.clone();
                fill_identity(&mut server, || ytdlp::server_identity(port));
                state.lock().unwrap().server = server;
                failed_pings = 0;
                backoff_level = 0;
                next_ping = Instant::now() + Duration::from_secs(15);
            } else {
                failed_pings += 1;
                // The second ping comes sooner, so a dead adopted server is replaced well within 35 s.
                next_ping = Instant::now() + Duration::from_secs(5);
            }
        }
        if restart_at.is_none() && (exited || failed_pings >= 2) {
            let wait = rules::token_backoff_s(backoff_level);
            logs.event("warn", "token-server-down", json!({"exited": exited, "failedPings": failed_pings, "restartInS": wait}));
            state.lock().unwrap().state = "down";
            if let Some(mut c) = owned.take() {
                procs::kill_tree(c.id());
                let _ = c.wait();
            }
            restart_at = Some(Instant::now() + Duration::from_secs(wait));
        }
        if restart_at.is_some_and(|t| Instant::now() >= t) {
            restart_at = None;
            backoff_level += 1;
            failed_pings = 0;
            owned = spawn(&logs);
            let mut s = state.lock().unwrap();
            s.restarts += 1;
            s.state = if owned.is_some() { "owned" } else { "down" };
            s.server = None;
            logs.event("warn", "token-server-restart", json!({"restarts": s.restarts}));
            next_ping = Instant::now() + Duration::from_secs(15);
        }
    }
}

/// Not 4417 (the live supervisor's) and not 4416 (its token server's), so a check never meets either.
const CHECK_TOKEN_PORT: u16 = 4418;

/// Every tool the supervisor calls, and a token server it can run (`streamloop-pot.exe`, else the TypeScript
/// fallback an install updated without the full ZIP still has). Returns that server's command on the check's port.
fn check_install(p: &Paths) -> Result<(PathBuf, Vec<String>), String> {
    for path in [&p.ffmpeg, &p.ytdlp, &p.deno, &p.plugins, &p.slate] {
        if !path.exists() {
            return Err(format!("{} is missing", path.display()));
        }
    }
    ytdlp::token_server_command(p, CHECK_TOKEN_PORT).ok_or_else(|| format!("{} is missing", p.token_server.display()))
}

/// `streamloop.exe check`: proves this binary runs, reads the config and can start the token server. It binds no
/// supervisor port and enters no job; it writes only the token server's daily log and `data\pot`.
fn self_check(args: &Args) -> Result<(), String> {
    let settings = read_settings(args)?;
    let p = &args.paths;
    let token_server = check_install(p)?;
    let out = procs::command(&p.ffmpeg).arg("-version").output().map_err(|e| format!("ffmpeg did not start: {e}"))?;
    if !out.status.success() {
        return Err(format!("ffmpeg -version exited with {}", out.status));
    }
    let logs = Logs::new(p.data.join("logs"), &settings.stream_key);
    let _ = std::fs::create_dir_all(&logs.dir);
    // Something else on the port would answer for a token server that never started.
    if ytdlp::ping(CHECK_TOKEN_PORT) {
        return Err(format!("port {CHECK_TOKEN_PORT} is already in use"));
    }
    let mut child = ytdlp::spawn_token_server(&token_server, &logs).map_err(|e| format!("the token server did not start: {e}"))?;
    let spawned = Instant::now();
    let (answered, exited) = {
        let child = std::cell::RefCell::new(&mut child);
        wait_for_token_server(
            || spawned.elapsed(),
            || child.borrow_mut().try_wait().ok().flatten().map(|s| s.to_string()),
            || ytdlp::ping(CHECK_TOKEN_PORT),
            std::thread::sleep,
        )
    };
    let _ = child.kill();
    let _ = child.wait();
    token_verdict(answered, exited)
}

/// A fresh token server gets as long as token_watchdog gives it before its first ping, so a slow
/// first start (antivirus scanning a just-installed streamloop-pot.exe, or the TypeScript fallback's node\ and
/// pot\) does not fail the check.
const CHECK_TOKEN_GRACE: Duration = Duration::from_secs(15);

/// Pings every second until the token server answers or exits, or the grace from its spawn is over.
/// Returns whether it answered and how it exited, if it did.
fn wait_for_token_server(
    since_spawn: impl Fn() -> Duration,
    mut exited: impl FnMut() -> Option<String>,
    mut ping: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
) -> (bool, Option<String>) {
    loop {
        if let Some(status) = exited() {
            return (false, Some(status));
        }
        if ping() {
            return (true, exited());
        }
        if since_spawn() >= CHECK_TOKEN_GRACE {
            return (false, exited());
        }
        sleep(Duration::from_secs(1));
    }
}

/// A ping only counts while the token server we started is still running.
fn token_verdict(answered: bool, exited: Option<String>) -> Result<(), String> {
    match (exited, answered) {
        (Some(status), _) => Err(format!("the token server exited ({status})")),
        (None, true) => Ok(()),
        (None, false) => Err("the token server did not answer".into()),
    }
}

/// `streamloop.exe check ARGS`: `ok` on stdout and 0, or the reason on stderr and 1. The
/// `streamloop-supervisor check:` prefix stays: the landing's check in the control process strips it.
pub fn check_main(args: Vec<String>) -> i32 {
    match parse_args(&args).and_then(|a| self_check(&a)) {
        Ok(()) => {
            if writeln!(std::io::stdout().lock(), "ok").is_err() {
                return 1;
            }
            0
        }
        Err(e) => {
            logs::echo(&mut std::io::stderr().lock(), &format!("streamloop-supervisor check: {e}"));
            1
        }
    }
}

/// `streamloop.exe protect`: plain key on stdin, DPAPI blob on stdout. Returns the exit code.
pub fn protect_main() -> i32 {
    match protect_stdin() {
        Ok(blob) => {
            // Node reads the blob from stdout: a failed write is a failed protect.
            if writeln!(std::io::stdout().lock(), "{blob}").is_err() {
                return 1;
            }
            0
        }
        Err(e) => {
            logs::echo(&mut std::io::stderr().lock(), &format!("streamloop protect: {e}"));
            1
        }
    }
}

/// `streamloop.exe launch ARGS`: `args` are the supervisor's own arguments. Returns the exit code.
pub fn launch_main(args: Vec<String>) -> i32 {
    let logs = parse_args(&args).ok().map(|a| a.paths.data.join("logs"));
    launch::run(&args, PORT, |breakaway, pid| {
        if let Some(dir) = &logs {
            let _ = std::fs::create_dir_all(dir);
            Logs::new(dir.clone(), "").event("info", "launched", json!({"breakaway": breakaway, "pid": pid}));
        }
    })
}

/// Served between the port bind and the first status publish. It carries the version so the control process, which restarts a supervisor of another version, never mistakes a fresh one for an old one.
fn placeholder_status() -> Value {
    json!({"state": "starting", "version": streamloop_common::version::VERSION, "encoder": {"alive": false}})
}

/// `streamloop.exe supervisor ARGS`: runs until killed; returns only an exit code for a start that failed.
pub fn run(argv: Vec<String>) -> i32 {
    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            logs::echo(&mut std::io::stderr().lock(), &format!("streamloop supervisor: {e}"));
            return CONFIG_REFUSED_EXIT;
        }
    };
    let (tx, rx) = channel::<Msg>();
    let snapshot: api::Snapshot = Arc::new(Mutex::new(placeholder_status()));
    let cache_snapshot: api::Snapshot = Arc::new(Mutex::new(json!({"videos": [], "deletions": []})));
    let settings = match bind_then_settings(&args, args.api_port, tx.clone(), snapshot.clone(), cache_snapshot.clone()) {
        Ok(s) => s,
        Err(code) => return code,
    };
    if let Err(e) = procs::enter_job() {
        logs::echo(&mut std::io::stderr().lock(), &format!("warning: {e}; children will not die with the supervisor"));
    }
    let logs = Logs::new(args.paths.data.join("logs"), &settings.stream_key);
    let _ = std::fs::create_dir_all(&logs.dir);
    logs.prune();
    let cache = args.paths.data.join("cache");
    let kept = adopt_cache(&cache);

    let yt = Arc::new(Ytdlp::new(&args.paths, &settings.player_client, args.dev.limit_rate.clone(), args.token_port));
    *yt.cookies.lock().unwrap() = settings.cookies_from_browser.clone();
    let mut queue = Queue::new(192 * 1024 * 1024);
    queue.ahead = ticks(settings.read_ahead_seconds);
    let shared = Arc::new(Shared { q: Mutex::new(queue), cv: Condvar::new() });
    let token = Arc::new(Mutex::new(TokenState { state: "down", restarts: 0, kill: false, stop: false, server: None }));
    let (jobs_tx, jobs_rx) = channel::<Job>();

    {
        let s = shared.clone();
        std::thread::spawn(move || media::writer(&s));
    }
    {
        let (t, p, l, port) = (token.clone(), args.paths.clone(), logs.clone(), args.token_port);
        std::thread::spawn(move || token_watchdog(t, p, port, l));
    }
    {
        let (yt, l, tx, c, f) = (yt.clone(), logs.clone(), tx.clone(), cache.clone(), args.paths.ffmpeg.clone());
        std::thread::spawn(move || downloader(jobs_rx, yt, l, tx, c, f));
    }

    let mut ctl = Ctl::new(args, settings, logs, tx, shared, yt, cache, jobs_tx, token, snapshot);
    ctl.kept = kept;
    ctl.cache_snapshot = cache_snapshot;
    ctl.probe_kept();
    if let Some(list) = ctl.start_list() {
        ctl.settings.playlist_id = list;
    }
    let p = &ctl.args.paths;
    ctl.logs.event("info", "start", json!({"keptFiles": ctl.kept.len(), "target": config::target_url(&ctl.settings), "encoder": ctl.settings.encoder, "root": p.root, "data": p.data, "ffmpeg": p.ffmpeg, "deno": p.deno}));
    match config::stream_ready(&ctl.settings) {
        Ok(()) => ctl.start_encoder(),
        // The API and token server stay up so Node and the dashboard can show it.
        Err((kind, reason)) => ctl.logs.event("critical", kind, json!({"reason": reason})),
    }
    ctl.save_run();
    let mut last_tick = Instant::now();
    let mut log_day = logs::local_date();
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(msg) => {
                ctl.handle(msg);
                ctl.publish_status();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => unreachable!("the control loop holds a sender"),
        }
        if last_tick.elapsed() >= Duration::from_millis(100) {
            last_tick = Instant::now();
            ctl.tick();
            ctl.publish_status();
        }
        let today = logs::local_date();
        if today != log_day {
            log_day = today;
            ctl.logs.prune();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn root_defaults_to_the_exes_folder() {
        let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();

        let args = parse_args(&[]).unwrap();

        assert_eq!(args.paths.root, exe_dir);
    }

    #[test]
    fn an_explicit_root_wins_over_the_exes_folder() {
        let args = parse_args(&["--root".into(), "R".into()]).unwrap();

        assert_eq!(args.paths.root, std::env::current_dir().unwrap().join("R"));
    }


    #[test]
    fn identity_is_asked_again_after_a_missing_answer_until_it_answers() {
        let mut server = None;
        let mut asks = 0;
        fill_identity(&mut server, || { asks += 1; None });
        assert_eq!(server, None);
        fill_identity(&mut server, || { asks += 1; Some("streamloop-pot 2.0.0".to_string()) });
        assert_eq!(server.as_deref(), Some("streamloop-pot 2.0.0"));
        assert_eq!(asks, 2);
    }

    #[test]
    fn a_known_identity_is_not_asked_again() {
        let mut server = Some("bgutil 2.0.0".to_string());
        fill_identity(&mut server, || panic!("asked for an identity that is already known"));
        assert_eq!(server.as_deref(), Some("bgutil 2.0.0"));
    }

    #[test]
    fn a_restart_that_clears_the_identity_asks_again() {
        let mut server = Some("bgutil 2.0.0".to_string());
        fill_identity(&mut server, || panic!("asked for an identity that is already known"));
        // A spawn or restart clears the identity, as the watchdog does.
        server = None;
        let mut asked = false;
        fill_identity(&mut server, || { asked = true; Some("streamloop-pot 2.0.0".to_string()) });
        assert!(asked);
        assert_eq!(server.as_deref(), Some("streamloop-pot 2.0.0"));
    }

    /// A `Ctl` whose temp folder is removed when this drops.
    struct TestCtl {
        ctl: Ctl,
        _dir: tempfile::TempDir,
    }

    impl std::ops::Deref for TestCtl {
        type Target = Ctl;
        fn deref(&self) -> &Ctl {
            &self.ctl
        }
    }

    impl std::ops::DerefMut for TestCtl {
        fn deref_mut(&mut self) -> &mut Ctl {
            &mut self.ctl
        }
    }

    /// A control loop over `ids` with no encoder, feeder or yt-dlp behind it; logs go to a temp folder.
    fn test_ctl(name: &str, ids: &[&str]) -> TestCtl {
        let tmp = tempfile::Builder::new().prefix(&format!("sl-ctl-{name}-")).tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        let d = dir.to_string_lossy().into_owned();
        let args = parse_args(&["--root".into(), d.clone(), "--data".into(), d]).unwrap();
        let logs = Logs::new(dir.join("logs"), "");
        let yt = Arc::new(Ytdlp::new(&args.paths, "web", None, args.token_port));
        let shared = Arc::new(Shared { q: Mutex::new(Queue::new(1 << 20)), cv: Condvar::new() });
        let token = Arc::new(Mutex::new(TokenState { state: "down", restarts: 0, kill: false, stop: false, server: None }));
        let (tx, _) = channel();
        let (jobs, _) = channel();
        let mut ctl = Ctl::new(args, Settings::default(), logs, tx, shared, yt, dir.join("cache"), jobs, token, Arc::default());
        ctl.playlist_wanted = false;
        ctl.videos = ids.iter().map(|id| Video { entry: Entry { id: id.to_string(), title: id.to_string(), duration: Some(100.0) }, bytes: None, looked_up: false, on_disk: false, disk_bytes: 0, dl_attempts: 0, dl_failed: false, dl_retry_at: None, dl_counted: false, hd_missing: false, below_720p: false, skipped: false, retries: 0 }).collect();
        TestCtl { ctl, _dir: tmp }
    }

    #[test]
    fn a_test_ctl_folder_is_removed_when_its_test_ends() {
        let root = {
            let ctl = test_ctl("ends", &["a"]);
            assert!(ctl.logs.dir.is_dir());
            ctl.args.paths.root.clone()
        };

        assert!(!root.exists(), "{} was left behind", root.display());
    }

    /// Keeping the previous video's URL fresh asked YouTube every 10 minutes for the whole of a
    /// long video and tripped the bot check on the box; a "prev" now resolves when pressed.
    #[test]
    fn the_cache_never_resolves_the_previous_video_ahead_of_a_prev() {
        let mut ctl = test_ctl("no-prev-resolve", &["a", "b", "c"]);
        let prev = (ctl.view().0 + 2) % 3;

        ctl.cache_work();

        assert!(!ctl.resolving.contains(&(prev, false)), "resolved the previous video ahead of time");
    }

    #[test]
    fn an_unavailable_video_is_skipped_at_once_without_opening_the_breaker() {
        let mut ctl = test_ctl("unavailable", &["a", "b", "c"]);
        ctl.set_target(0, 0.0, "coldstart", false);
        let reason = "ERROR: [youtube] a: Private video. Sign in if you've been granted access to this video";

        ctl.on_resolved(0, "a", Purpose::Play, Err(reason.into()));

        assert_eq!((ctl.breaker.open, ctl.breaker.failures), (false, 0), "a private video counted toward the breaker");
        assert!(ctl.videos[0].skipped);
        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((1, "skip")), "the next video is not up");
    }

    #[test]
    fn a_bot_check_on_a_play_resolve_still_opens_the_breaker_and_skips_nothing() {
        let mut ctl = test_ctl("botcheck", &["a", "b"]);
        ctl.set_target(0, 0.0, "coldstart", false);

        ctl.on_resolved(0, "a", Purpose::Play, Err("ERROR: [youtube] a: Sign in to confirm you're not a bot".into()));

        assert!(ctl.breaker.open);
        assert!(!ctl.videos[0].skipped);
        assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(0), "the target waits for the breaker");
    }

    #[test]
    fn an_unavailable_video_that_is_not_the_target_is_skipped_so_it_is_not_resolved_again() {
        let mut ctl = test_ctl("unavailable-prev", &["a", "b", "c"]);
        ctl.set_target(1, 0.0, "coldstart", false);

        ctl.on_resolved(0, "a", Purpose::Play, Err("ERROR: [youtube] a: Video unavailable. This video has been removed by the uploader".into()));

        assert!(ctl.videos[0].skipped);
        assert_eq!(ctl.breaker.failures, 0);
        assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(1));
    }

    #[test]
    fn all_skipped_holds_the_target_off_and_a_control_lifts_the_hold() {
        let mut ctl = test_ctl("all-skipped", &["a", "b"]);
        ctl.videos[0].skipped = true;
        ctl.set_target(1, 0.0, "coldstart", false);
        ctl.videos[1].retries = rules::MAX_RETRIES;

        ctl.fail(1, 0.0, "exit", json!({}));

        let now = ctl.now_s();
        assert!(ctl.hold.holding(now), "no hold after every video was skipped");
        assert!(ctl.status()["hold"]["reason"].is_string(), "{}", ctl.status());
        ctl.control("next", None, None).unwrap();
        assert!(!ctl.hold.holding(now), "a control did not lift the hold");
    }

    fn exited_child() -> Child {
        procs::command("cmd").args(["/c", "exit 1"]).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap()
    }

    #[test]
    fn an_encoder_restart_right_after_a_switch_to_a_shorter_list_targets_a_video_that_exists() {
        let mut ctl = test_ctl("short-list", &["a", "b"]);
        // the viewer is still on video 5 of the old, longer list
        ctl.seams.push(Seam { offset: BASE, index: 5, source: Source::File, start_pos: 12.0 });
        ctl.enc.child = Some(exited_child());

        ctl.encoder_down("test");

        let t = ctl.target.clone().expect("no target after the encoder went down");
        assert!(t.index < ctl.n(), "target {} on a list of {}", t.index, ctl.n());
    }

    /// A control loop playing PLa whose config.json now names `next`; the fetch of `next` has not landed.
    fn reload_ctl(name: &str, next: &str) -> TestCtl {
        let mut ctl = test_ctl(name, &["a", "b"]);
        (ctl.playlist, ctl.settings.playlist_id) = ("PLa".into(), "PLa".into());
        std::fs::create_dir_all(ctl.args.config.parent().unwrap()).unwrap();
        std::fs::write(&ctl.args.config, json!({"playlists": [{"id": next}], "supervisor": {}}).to_string()).unwrap();
        ctl
    }

    fn entries(ids: &[&str]) -> Result<Vec<Entry>, String> {
        Ok(ids.iter().map(|id| Entry { id: id.to_string(), title: id.to_string(), duration: Some(100.0) }).collect())
    }

    #[test]
    fn a_reload_to_another_playlist_with_an_index_starts_at_that_video() {
        let mut ctl = reload_ctl("reload-index", "PLb");

        ctl.reload(None, Some(3), None).unwrap();
        ctl.on_playlist("PLb".into(), entries(&["p", "q", "r", "s", "t"]));

        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((3, "control")));
    }

    #[test]
    fn a_reload_index_past_the_end_of_the_new_playlist_clamps_to_its_last_video() {
        let mut ctl = reload_ctl("reload-clamp", "PLb");

        ctl.reload(None, Some(9), None).unwrap();
        ctl.on_playlist("PLb".into(), entries(&["p", "q", "r"]));

        assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(2));
    }

    #[test]
    fn a_reload_to_another_playlist_without_an_index_starts_at_video_0() {
        let mut ctl = reload_ctl("reload-no-index", "PLb");

        ctl.reload(None, None, None).unwrap();
        ctl.on_playlist("PLb".into(), entries(&["p", "q", "r", "s"]));

        assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(0));
    }

    #[test]
    fn a_reload_of_the_same_playlist_ignores_the_index() {
        let mut ctl = reload_ctl("reload-same", "PLa");
        ctl.set_target(1, 4.0, "coldstart", false);

        ctl.reload(None, Some(0), Some("b".into())).unwrap();

        assert!(!ctl.playlist_wanted, "the same playlist was fetched again");
        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((1, "coldstart")));
        assert_eq!(ctl.control_seq, 0, "the index jumped");
    }

    #[test]
    fn a_reload_id_found_in_the_new_playlist_wins_over_the_index() {
        let mut ctl = reload_ctl("reload-id", "PLb");

        // Node's row 3 counted a private video the supervisor's list leaves out
        ctl.reload(None, Some(3), Some("s".into())).unwrap();
        ctl.on_playlist("PLb".into(), entries(&["p", "q", "s", "t"]));

        assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(2));
    }

    #[test]
    fn a_reload_id_missing_from_the_new_playlist_falls_back_to_the_index() {
        let mut ctl = reload_ctl("reload-unknown-id", "PLb");

        ctl.reload(None, Some(1), Some("gone".into())).unwrap();
        ctl.on_playlist("PLb".into(), entries(&["p", "q", "r"]));

        assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(1));
    }

    #[test]
    fn a_switch_before_the_first_playlist_loads_starts_at_its_video_not_the_resume_point() {
        let mut ctl = reload_ctl("reload-first", "PLb");
        (ctl.videos, ctl.playlist) = (vec![], String::new());
        std::fs::write(ctl.state_file(), json!({"id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

        ctl.reload(None, Some(3), None).unwrap();
        ctl.on_playlist("PLb".into(), entries(&["p", "q", "r", "s", "t"]));

        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos)), Some((3, 0.0)));
    }

    /// Sends a control through the loop's message handler, as the HTTP API does.
    fn send_control(ctl: &mut Ctl, cmd: &str, index: Option<i64>, id: Option<&str>) -> Result<Value, String> {
        let (reply, rx) = channel();
        ctl.handle(Msg::Control { cmd: cmd.into(), index, id: id.map(String::from), reason: None, reply });
        rx.recv().unwrap()
    }

    #[test]
    fn a_jump_by_id_lands_on_that_video_when_the_index_counts_a_video_the_list_left_out() {
        // Node's list had a private video at 1, so "c" is its row 3; here "c" is at 2
        let mut ctl = test_ctl("jump-id", &["a", "b", "c"]);

        let reply = send_control(&mut ctl, "jump", Some(3), Some("c")).unwrap();

        assert_eq!((reply["targetIndex"].clone(), reply["targetId"].clone()), (json!(2), json!("c")));
    }

    #[test]
    fn a_jump_with_an_unknown_id_falls_back_to_the_index() {
        let mut ctl = test_ctl("jump-unknown-id", &["a", "b", "c"]);

        assert_eq!(send_control(&mut ctl, "jump", Some(1), Some("gone")).unwrap()["targetIndex"], json!(1));
        assert!(send_control(&mut ctl, "jump", Some(5), Some("gone")).is_err(), "an out-of-range index still errors");
        assert_eq!(send_control(&mut ctl, "jump", Some(0), None).unwrap()["targetIndex"], json!(0));
    }

    #[test]
    fn an_encoder_restart_keeps_a_pending_control_target() {
        let mut ctl = test_ctl("keep-control", &["a", "b", "c"]);
        ctl.seams.push(Seam { offset: BASE, index: 0, source: Source::File, start_pos: 12.0 });
        ctl.set_target(2, 0.0, "control", false);
        ctl.enc.child = Some(exited_child());

        ctl.encoder_down("test");

        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((2, "control")));
    }

    #[test]
    fn restart_encoder_control_takes_the_encoder_down_path() {
        let mut ctl = test_ctl("restart-encoder", &["a", "b", "c"]);
        ctl.seams.push(Seam { offset: BASE, index: 1, source: Source::File, start_pos: 12.0 });
        (ctl.enc.child, ctl.waiting_for_key) = (Some(exited_child()), false);

        let reply = ctl.control("restart-encoder", None, Some("twitch shows the channel offline".into()));

        assert_eq!(reply, Ok(json!({"accepted": true})));
        assert!(ctl.enc.child.is_none() && ctl.enc.restart_at.is_some(), "the encoder is not down with a restart scheduled");
        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 12.0, "encoder-restart")), "does not resume at P_view");
        let ev = events(&ctl);
        assert!(ev.contains(&("info".into(), "encoder-restart-requested".into())) && ev.iter().any(|(_, k)| k == "encoder-exit"), "{ev:?}");
        let log = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-")).unwrap();
        assert!(std::fs::read_to_string(log.path()).unwrap().contains("twitch shows the channel offline"));
        assert_eq!(ctl.control("restart-encoder", None, None), Ok(json!({"accepted": true, "alreadyRestarting": true})), "a restart is already pending");
        ctl.waiting_for_key = true;
        assert!(ctl.control("restart-encoder", None, None).is_err(), "no encoder until a key arrives");
    }

    /// The encoder went down for the 5th time in a row, so the restart waits out the 60 s step.
    fn ingest_ctl(name: &str) -> TestCtl {
        let mut ctl = test_ctl(name, &["a", "b"]);
        ctl.seams.push(Seam { offset: BASE, index: 0, source: Source::File, start_pos: 3.0 });
        (ctl.enc.child, ctl.enc.failures) = (Some(exited_child()), 4);
        ctl.encoder_down("test");
        ctl
    }

    fn restart_in_s(ctl: &Ctl) -> u64 {
        ctl.enc.restart_at.expect("no restart scheduled").saturating_duration_since(Instant::now()).as_secs()
    }

    #[test]
    fn an_ingest_seen_down_that_answers_again_restarts_the_encoder_at_once() {
        // Arrange
        let mut ctl = ingest_ctl("ingest-back");
        let outage = ctl.enc.outage;
        assert!(restart_in_s(&ctl) > 50, "the test needs the 60 s step");

        // Act
        ctl.handle(Msg::Ingest { outage, up: false });
        ctl.handle(Msg::Ingest { outage, up: true });

        // Assert
        assert_eq!(restart_in_s(&ctl), 0, "the restart still waits out the backoff");
        assert!(ctl.enc.ingest_back);
    }

    #[test]
    fn an_ingest_that_never_went_down_leaves_the_backoff_alone() {
        let mut ctl = ingest_ctl("ingest-always-up");
        let outage = ctl.enc.outage;

        ctl.handle(Msg::Ingest { outage, up: true });

        assert!(restart_in_s(&ctl) > 50, "an encoder that failed with the ingest up restarted early");
    }

    #[test]
    fn a_probe_from_an_earlier_outage_does_not_count_toward_this_one() {
        let mut ctl = ingest_ctl("ingest-stale");
        let outage = ctl.enc.outage;

        ctl.handle(Msg::Ingest { outage: outage - 1, up: false });
        ctl.handle(Msg::Ingest { outage, up: true });

        assert!(restart_in_s(&ctl) > 50, "a down from an earlier outage cut this backoff short");
    }

    #[test]
    fn the_ingest_is_probed_off_the_control_loop_one_probe_at_a_time_every_2_s() {
        // Arrange: nothing listens on the discard port, so the probe answers down
        let mut ctl = ingest_ctl("ingest-probe");
        ctl.settings.ingest_url = "rtmp://127.0.0.1:9/live".into();
        let (tx, rx) = channel();
        ctl.tx = tx;

        // Act
        let started = Instant::now();
        ctl.ingest_work();
        ctl.ingest_work();
        let spawn_s = started.elapsed().as_secs_f64();
        let first = rx.recv_timeout(Duration::from_secs(5)).expect("no probe result");
        let second_in_flight = rx.recv_timeout(Duration::from_millis(300)).is_ok();
        ctl.handle(first);
        ctl.ingest_work();
        let probed_again_at_once = rx.recv_timeout(Duration::from_millis(300)).is_ok();

        // Assert
        assert!(spawn_s < 0.1, "the probe ran on the control loop ({spawn_s:.2} s)");
        assert!(!second_in_flight, "two probes were in flight");
        assert!(!probed_again_at_once, "the next probe did not wait");
        assert!(ctl.enc.ingest_was_down && !ctl.enc.probing);
    }

    /// Video 1 on air from timeline 0 at position 0; the stretch began at 5 s, the encoder is at `media`.
    fn watchdog_ctl(name: &str, freeze: bool, media: f64) -> TestCtl {
        let mut ctl = test_ctl(name, &["a", "b", "c"]);
        ctl.seams.push(Seam { offset: BASE, index: 1, source: Source::File, start_pos: 0.0 });
        ctl.enc.media = media;
        if freeze { ctl.watch.freeze = Some((5.0, false)) } else { ctl.watch.silence = Some((5.0, false)) }
        ctl
    }

    /// The retry's feeder went on air where the queue ends: its seam is pushed as `start_feeder` would.
    fn retry_aired(ctl: &mut Ctl) -> f64 {
        let t = ctl.target.take().expect("no retry target");
        let offset = ctl.queue_end();
        ctl.seams.push(Seam { offset, index: t.index, source: Source::File, start_pos: t.pos });
        secs(offset - BASE)
    }

    #[test]
    fn a_silence_is_reported_as_content_and_never_cuts_the_stream() {
        let mut ctl = watchdog_ctl("wd-silence", false, 40.0);
        ctl.shared.q.lock().unwrap().written_pts = Some(BASE + ticks(50.0));

        ctl.watchdog_work();

        assert_eq!((ctl.watch.last["outcome"].as_str(), ctl.watch.last["verdict"].as_str()), (Some("content"), Some("silence")), "{}", ctl.watch.last);
        assert_eq!(events(&ctl).last(), Some(&("info".into(), "watchdog-silence".into())));
        assert!(ctl.target.is_none(), "a silence changed the target");
        assert!(!ctl.videos[1].skipped);
    }

    #[test]
    fn a_freeze_still_there_after_its_retries_is_skipped() {
        let mut ctl = watchdog_ctl("wd-freeze", true, 30.0);
        ctl.shared.q.lock().unwrap().written_pts = Some(BASE + ticks(40.0));
        let mut outcomes = vec![];

        for _ in 0..3 {
            ctl.watchdog_work();
            outcomes.push(ctl.watch.last["outcome"].as_str().unwrap_or("").to_string());
            if ctl.videos[1].skipped {
                break;
            }
            let aired = retry_aired(&mut ctl);
            ctl.enc.media = aired + 5.0 + 20.0 + 1.0;
            ctl.shared.q.lock().unwrap().written_pts = Some(BASE + ticks(ctl.enc.media + 2.0));
        }

        assert_eq!(outcomes, ["retry", "retry", "skip"]);
        assert!(ctl.videos[1].skipped);
        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((2, "skip")));
    }

    /// The tree-kill run of 2026-10-25: 21 s of slate came out frozen, then the video's bt709 tags
    /// rebuilt the filter graph, which resets freezedetect, so no freeze_end ever came.
    #[test]
    fn a_slate_freeze_cut_off_by_a_filter_graph_rebuild_does_not_carry_into_the_video() {
        let mut ctl = test_ctl("wd-rebuild", &["a", "b"]);
        ctl.seams.push(Seam { offset: BASE, index: 0, source: Source::Slate, start_pos: 0.0 });
        ctl.seams.push(Seam { offset: BASE + ticks(21.0), index: 0, source: Source::Url, start_pos: 0.0 });
        ctl.enc.child = Some(exited_child());
        let generation = ctl.shared.q.lock().unwrap().generation;
        let feed = |ctl: &mut Ctl, line: &str| {
            let (tx, rx) = channel();
            encoder_stderr_line(&ctl.logs, &tx, generation, line, &mut None, &mut String::new());
            rx.try_iter().for_each(|m| ctl.handle(m));
        };
        let play = |ctl: &mut Ctl, from: f64, to: f64| {
            let mut m = from;
            while m < to && ctl.target.is_none() {
                ctl.enc.media = m;
                ctl.shared.q.lock().unwrap().written_pts = Some(BASE + ticks(m + 2.0));
                ctl.watchdog_work();
                m += 0.5;
            }
        };

        feed(&mut ctl, "[freezedetect @ 00000208bbfa5440] lavfi.freezedetect.freeze_start: 0.0100222");
        feed(&mut ctl, "[vf#0:0 @ 00000208bbfbe440] Reconfiguring filter graph because video parameters changed to yuv420p(tv, bt709), 1920x1080");
        play(&mut ctl, 20.0, 65.0);

        assert!(ctl.target.is_none(), "moving video judged frozen: {}", ctl.watch.last);
        assert!(!events(&ctl).iter().any(|(_, k)| k == "watchdog-freeze"), "{:?}", events(&ctl));

        // A real freeze after the rebuild is still caught once it has lasted d. The line is from the
        // offline run: slate, then this video, frozen from 45 s by the freeze-video feeder filter.
        feed(&mut ctl, "[freezedetect @ 0000018d23ae6c00] lavfi.freezedetect.freeze_start: 45.010022");
        play(&mut ctl, 65.0, 90.0);
        assert_eq!(ctl.enc.media, 65.5);
        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((0, "retry")), "{}", ctl.watch.last);
        assert_eq!(ctl.watch.last["verdict"].as_str(), Some("freeze"));
    }

    /// (level, kind) of every event the test control loop logged.
    fn events(ctl: &Ctl) -> Vec<(String, String)> {
        let file = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-"));
        file.map_or(String::new(), |f| std::fs::read_to_string(f.path()).unwrap()).lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).map(|v| (v["level"].as_str().unwrap().to_string(), v["kind"].as_str().unwrap().to_string())).collect()
    }

    #[test]
    fn a_failed_download_is_an_event_and_three_in_a_row_are_critical() {
        let mut ctl = test_ctl("dl-failed", &["a", "b", "c", "d"]);
        let fail = |ctl: &mut Ctl, index: usize, id: &str| {
            for _ in 0..2 {
                ctl.handle(Msg::Downloaded { index, id: id.into(), ok: false, cancelled: false, bytes: 0, ms: 10, reason: "ERROR: Postprocessing: ffmpeg not found".into(), client: String::new(), used_token: false, format: String::new(), info: None });
            }
        };

        fail(&mut ctl, 0, "a");
        fail(&mut ctl, 1, "b");
        fail(&mut ctl, 2, "c");
        fail(&mut ctl, 3, "d");

        let ev = events(&ctl);
        let count = |level: &str, kind: &str| ev.iter().filter(|(l, k)| l == level && k == kind).count();
        assert_eq!(count("warn", "download-failed"), 4, "{ev:?}");
        assert_eq!(count("critical", "downloads-failing"), 1, "{ev:?}");
    }

    /// On the box a video refused with a 403 was cleared as "outside the window" and downloaded again every 35 s.
    #[test]
    fn a_failed_download_stays_failed_while_it_is_still_ahead_of_the_viewer() {
        let (mut ctl, ahead) = forbidden_ctl("dl-failed-stays");

        fail_round(&mut ctl, ahead);
        ctl.cache_work();

        assert!(ctl.videos[ahead].dl_failed, "a failed video still ahead of the viewer is asked for again");
        assert_ne!(ctl.downloading.as_ref().map(|d| d.0), Some(ahead));
        // 100 s until it airs: a quarter of that is under the 2 min floor.
        let wait = ctl.videos[ahead].dl_retry_at.unwrap() - Instant::now();
        assert!((118..=120).contains(&wait.as_secs()), "{wait:?}");

        ctl.videos[ahead].dl_retry_at = Some(Instant::now() - Duration::from_secs(1));
        ctl.dl_after = Instant::now() - Duration::from_secs(1);
        ctl.cache_work();

        assert_eq!(ctl.downloading.as_ref().map(|d| d.0), Some(ahead), "the scheduled retry never came");
        assert_eq!(ctl.videos[ahead].dl_attempts, 0, "a new round starts with the full client list");
    }

    /// On the box a size lookup that failed in an outage was never retried, and the cache sat empty while the video aired.
    #[test]
    fn a_failed_size_lookup_is_asked_for_again_when_its_retry_time_comes() {
        let (mut ctl, ahead) = forbidden_ctl("size-failed");
        ctl.videos[ahead].bytes = None;
        let reason = "ERROR: [youtube] b: Requested format is not available. Use --list-formats for a list of available formats";

        let after = (ahead + 1) % 4;

        let id = ctl.id(ahead);
        ctl.handle(Msg::Resolved { index: ahead, id, purpose: Purpose::Size, result: Err(reason.into()) });
        ctl.cache_work();

        assert!(!ctl.sizing, "a failed size lookup was asked for again at once");
        assert_eq!(ctl.downloading.as_ref().map(|d| d.0), Some(after), "the look-ahead goes on past the failed video");
        let wait = ctl.videos[ahead].dl_retry_at.expect("a failed size lookup has no retry time") - Instant::now();
        assert!((118..=120).contains(&wait.as_secs()), "{wait:?}");

        ctl.videos[ahead].dl_retry_at = Some(Instant::now() - Duration::from_secs(1));
        ctl.cache_work();
        assert!(ctl.downloading.as_ref().is_some_and(|d| d.2.load(Ordering::Relaxed)), "the download past it was not cancelled");
        let id = ctl.id(after);
        ctl.handle(Msg::Downloaded { index: after, id, ok: false, cancelled: true, bytes: 0, ms: 10, reason: String::new(), client: "mweb".into(), used_token: false, format: String::new(), info: None });
        ctl.last_resolve = None;
        ctl.cache_work();

        assert!(ctl.sizing, "the scheduled size lookup never came");
    }

    #[test]
    fn a_video_whose_size_lookup_gives_no_size_is_downloaded_without_asking_again() {
        let (mut ctl, ahead) = forbidden_ctl("size-none");
        ctl.videos[ahead].bytes = None;
        let r = Resolved { video: "v".into(), audio: "a".into(), headers: String::new(), duration: Some(100.0), bytes: None, expire: None, available_at: None };

        let id = ctl.id(ahead);
        ctl.handle(Msg::Resolved { index: ahead, id, purpose: Purpose::Size, result: Ok(r) });
        ctl.last_resolve = None;
        ctl.cache_work();

        assert!(!ctl.sizing, "a size lookup that gave no size was asked again");
        assert_eq!(ctl.downloading.as_ref().map(|d| d.0), Some(ahead));
    }

    #[test]
    fn a_round_tries_each_client_and_one_video_counts_once_toward_the_critical() {
        let (mut ctl, ahead) = forbidden_ctl("dl-failed-once");

        for _ in 0..3 {
            fail_round(&mut ctl, ahead);
        }

        let ev = events(&ctl);
        assert_eq!(ev.iter().filter(|(_, k)| k == "download-failed").count(), 3, "{ev:?}");
        assert!(!ev.iter().any(|(_, k)| k == "downloads-failing"), "one video tripped the critical: {ev:?}");
        assert_eq!(ctl.dl_fail_streak, 1);
        // Rounds 1 and 2 each had an mweb try refused with a token: cleared once, then counting again.
        assert!(ctl.token_cleared_at.is_some(), "two token refusals did not clear the token server's caches");
        assert_eq!(ctl.token_refusals, 1, "round 3's refusal counts toward the next clear");
        let csv = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("downloads-")).unwrap();
        let clients: Vec<String> = std::fs::read_to_string(csv.path()).unwrap().lines().map(|l| l.split(',').nth(7).unwrap().to_string()).collect();
        assert_eq!(clients[..2], ["mweb", "web_embedded"], "each row names the client it tried");
    }

    /// One round in which each client answers but offers nothing from 720p up.
    fn no_hd_round(ctl: &mut Ctl, index: usize) {
        for client in ["mweb", "web_embedded"] {
            ctl.handle(Msg::Downloaded { index, id: ctl.id(index), ok: false, cancelled: false, bytes: 0, ms: 10, reason: "ERROR: [youtube] b: Requested format is not available. Use --list-formats for a list of available formats".into(), client: client.into(), used_token: false, format: String::new(), info: None });
        }
    }

    /// On the box every download came down at 360p for two days: mweb offered only that, and it "succeeded".
    #[test]
    fn a_round_with_nothing_from_720p_up_is_followed_by_one_that_takes_the_best_there_is() {
        // Arrange
        let (mut ctl, ahead) = forbidden_ctl("no-hd");

        // Act
        no_hd_round(&mut ctl, ahead);
        ctl.dl_after = Instant::now() - Duration::from_secs(1);
        ctl.cache_work();

        // Assert
        let v = &ctl.videos[ahead];
        assert!(!v.dl_failed, "the video waits for a retry instead of taking what there is");
        assert!(v.below_720p, "the next round still asks for 720p or more");
        assert_eq!(ctl.downloading.as_ref().map(|d| d.0), Some(ahead), "the next round does not start at once");
        assert!(!events(&ctl).iter().any(|(_, k)| k == "download-failed"), "{:?}", events(&ctl));
    }

    #[test]
    fn a_download_below_720p_is_a_warning_and_the_next_round_asks_for_720p_again() {
        // Arrange
        let (mut ctl, ahead) = forbidden_ctl("low-done");
        no_hd_round(&mut ctl, ahead);

        // Act
        let id = ctl.id(ahead);
        ctl.handle(Msg::Downloaded { index: ahead, id, ok: true, cancelled: false, bytes: 1_000, ms: 10, reason: String::new(), client: "mweb".into(), used_token: false, format: String::new(), info: None });

        // Assert
        assert!(events(&ctl).contains(&("warn".into(), "download-low-quality".into())), "{:?}", events(&ctl));
        assert!(!ctl.videos[ahead].below_720p, "a later download of this video takes below 720p without asking for more first");
    }

    #[test]
    fn a_round_that_fails_from_720p_up_and_below_waits_for_its_retry() {
        // Arrange
        let (mut ctl, ahead) = forbidden_ctl("low-fails");
        no_hd_round(&mut ctl, ahead);

        // Act
        fail_round(&mut ctl, ahead);

        // Assert
        let v = &ctl.videos[ahead];
        assert!(v.dl_failed && v.dl_retry_at.is_some());
        assert!(!v.below_720p, "the retry would not ask for 720p first");
        assert_eq!(events(&ctl).iter().filter(|(_, k)| k == "download-failed").count(), 1);
    }

    #[test]
    fn a_refused_download_does_not_lower_the_quality() {
        // Arrange
        let (mut ctl, ahead) = forbidden_ctl("refused-hd");

        // Act
        fail_round(&mut ctl, ahead);

        // Assert
        assert!(ctl.videos[ahead].dl_failed);
        assert!(!ctl.videos[ahead].below_720p);
    }

    /// Four 100 s videos, sizes known, the one on air on disk, both clients configured; returns the video after it.
    fn forbidden_ctl(name: &str) -> (TestCtl, usize) {
        let mut ctl = test_ctl(name, &["a", "b", "c", "d"]);
        ctl.settings.cache_budget_mb = 50;
        ctl.settings.player_client = "mweb,web_embedded".into();
        for v in &mut ctl.videos {
            v.bytes = Some(1_000);
        }
        let view = ctl.view().0;
        (ctl.videos[view].on_disk, ctl.videos[view].disk_bytes) = (true, 1_000);
        (ctl, (view + 1) % 4)
    }

    /// One round: mweb, then web_embedded, each refused.
    fn fail_round(ctl: &mut Ctl, index: usize) {
        for client in ["mweb", "web_embedded"] {
            assert!(ctl.videos[index].dl_attempts < 2);
            ctl.handle(Msg::Downloaded { index, id: ctl.id(index), ok: false, cancelled: false, bytes: 0, ms: 10, reason: "ERROR: unable to download video data: HTTP Error 403: Forbidden".into(), client: client.into(), used_token: client == "mweb", format: String::new(), info: None });
        }
    }

    #[test]
    fn a_feeder_that_will_not_spawn_logs_once_backs_off_and_keeps_its_target() {
        // test_ctl's root has no ffmpeg
        let mut ctl = test_ctl("spawn-failed", &["a", "b"]);

        for _ in 0..5 {
            ctl.start_feeder(1, Source::File, 30.0, "normal", false);
        }

        let critical = events(&ctl).iter().filter(|(l, k)| l == "critical" && k == "feeder-spawn-failed").count();
        assert_eq!(critical, 1, "one event per failure streak");
        assert!(ctl.feeder_after > Instant::now(), "the respawn is not backed off");
        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "normal")), "the video to feed was lost");
    }

    fn spare(index: usize, id: &str, expire: Option<u64>) -> Option<Spare> {
        let r = Resolved { video: "v".into(), audio: "a".into(), headers: String::new(), duration: None, bytes: None, expire, available_at: None };
        Some(Spare { index, id: id.into(), r, at: Instant::now() })
    }

    #[test]
    fn a_spare_arriving_inside_the_refresh_margin_is_not_resolved_again_before_the_interval() {
        let t0 = Instant::now();
        let mut due = Some((4, t0));
        let mut slot = None;

        store_spare(&mut slot, &mut due, spare(4, "abc", Some(2800)).unwrap(), t0);

        let ask = |after: f64| spare_wanted(due, 4, t0 + Duration::from_secs_f64(after), slot.as_ref(), "abc", 1000, None, 1800);
        assert!(!ask(5.0), "asked again at the next free slot");
        assert!(!ask(rules::SPARE_AFTER_S - 1.0));
        assert!(ask(rules::SPARE_AFTER_S + 1.0), "an expiring spare is replaced after the interval");
    }

    #[test]
    fn a_retry_that_used_the_spare_asks_for_the_next_one_at_once() {
        let t0 = Instant::now();
        let mut due = Some((4, t0));
        let mut slot = None;
        store_spare(&mut slot, &mut due, spare(4, "abc", Some(10_000)).unwrap(), t0);
        let t1 = t0 + Duration::from_secs(10);

        let used = retry_spare(&mut slot, &mut due, 4, "abc", 1000, 1800, None, t1);

        assert!(used.is_some());
        assert!(spare_wanted(due, 4, t1, slot.as_ref(), "abc", 1000, None, 1800), "no spare asked for after the retry used it");
    }

    #[test]
    fn a_retry_uses_the_spare_for_its_own_video() {
        let mut s = spare(4, "abc", Some(10_000));

        let taken = take_spare(&mut s, 4, "abc", 1000, 1800, None);

        assert!(taken.is_some());
        assert!(s.is_none(), "a used spare is gone");
    }

    #[test]
    fn a_retry_never_uses_another_videos_spare() {
        // Another index, and the same index after a playlist switch (another id).
        let mut other_index = spare(3, "abc", Some(10_000));
        let mut other_id = spare(4, "old", Some(10_000));

        assert!(take_spare(&mut other_index, 4, "abc", 1000, 1800, None).is_none());
        assert!(take_spare(&mut other_id, 4, "abc", 1000, 1800, None).is_none());
        assert!(other_index.is_none() && other_id.is_none(), "an unusable spare is dropped");
    }

    #[test]
    fn a_retry_never_uses_an_expired_or_expiring_spare() {
        let mut expired = spare(4, "abc", Some(900));
        let mut in_margin = spare(4, "abc", Some(2800));
        let mut unknown = spare(4, "abc", None);
        let mut ttl_expired = spare(4, "abc", Some(10_000));

        assert!(take_spare(&mut expired, 4, "abc", 1000, 1800, None).is_none());
        assert!(take_spare(&mut in_margin, 4, "abc", 1000, 1800, None).is_none());
        assert!(take_spare(&mut unknown, 4, "abc", 1000, 1800, None).is_none());
        assert!(take_spare(&mut ttl_expired, 4, "abc", 1000, 1800, Some(60)).is_none(), "the dev TTL wins over the URL's expiry");
    }

    fn only_log(dir: &std::path::Path, prefix: &str) -> String {
        let hits: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(prefix) && n.ends_with(".log")).collect();
        assert_eq!(hits.len(), 1, "{hits:?}");
        hits[0].clone()
    }

    #[test]
    fn encoder_log_keeps_the_stream_key_out() {
        let dir = std::env::temp_dir().join(format!("sl-redact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings { ingest_url: "rtmp://live.twitch.tv/app".into(), stream_key: "live_987654_SeCrEt".into(), ..Settings::default() };
        let logs = Logs::new(dir.clone(), &settings.stream_key);
        let line = format!("[flv @ 000001] {}: I/O error", config::target_url(&settings));

        encoder_log_line(&logs, 3, &line);

        let written = std::fs::read_to_string(dir.join(only_log(&dir, "encoder-"))).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(written.contains("rtmp://live.twitch.tv/app/***: I/O error"), "{written}");
        assert!(!written.contains("SeCrEt"), "{written}");
    }

    #[test]
    fn info_level_encoder_lines_are_logged_redacted_and_detector_lines_reach_the_loop() {
        let dir = std::env::temp_dir().join(format!("sl-redact-info-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings { ingest_url: "rtmp://live.twitch.tv/app".into(), stream_key: "live_987654_SeCrEt".into(), ..Settings::default() };
        let logs = Logs::new(dir.clone(), &settings.stream_key);
        let (tx, rx) = channel();
        let (mut out_us, mut speed) = (None, String::new());
        let lines = [
            format!("Output #0, flv, to '{}':", config::target_url(&settings)),
            "[freezedetect @ 0000029387615f40] lavfi.freezedetect.freeze_start: 12.5".to_string(),
            "out_time_us=2000000".to_string(),
            "progress=continue".to_string(),
        ];

        for l in &lines {
            encoder_stderr_line(&logs, &tx, 4, l, &mut out_us, &mut speed);
        }

        let written = std::fs::read_to_string(dir.join(only_log(&dir, "encoder-"))).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(written.contains("Output #0, flv, to 'rtmp://live.twitch.tv/app/***':"), "{written}");
        assert!(!written.contains("SeCrEt"), "{written}");
        assert!(written.contains("freeze_start: 12.5"));
        assert!(!written.contains("out_time_us"), "progress keys stay out of the log");
        let msgs: Vec<Msg> = rx.try_iter().collect();
        assert!(matches!(msgs[0], Msg::Detect { generation: 4, d: Detect::FreezeStart(t) } if t == 12.5));
        assert!(matches!(msgs[1], Msg::EncProgress { generation: 4, media, .. } if media == 2.0));
    }

    #[test]
    fn a_bad_key_on_reload_while_streaming_warns_once_and_stays_visible() {
        let unreadable = || Err(("stream-key-unreadable", "cannot decrypt".to_string()));
        assert_eq!(
            key_after_reload(false, false, unreadable()),
            KeyReload { problem: Some("cannot decrypt".into()), event: Some(("warn", "stream-key-unreadable")), start_encoder: false }
        );
        assert_eq!(key_after_reload(false, true, unreadable()).event, None, "one warning per streak");
        assert_eq!(key_after_reload(false, true, unreadable()).problem.as_deref(), Some("cannot decrypt"));
        assert_eq!(key_after_reload(false, true, Ok(())), KeyReload { problem: None, event: None, start_encoder: false });
        // needs-stream-key: the startup event was the one; a working key starts the encoder
        assert_eq!(key_after_reload(true, true, Err(("stream-key-missing", "none".into()))).event, None);
        assert_eq!(key_after_reload(true, true, Ok(())), KeyReload { problem: None, event: None, start_encoder: true });
    }

    #[test]
    fn status_shows_the_key_problem_and_what_it_waits_for() {
        let head = status_head(false, false, Some("cannot decrypt"), None, true, false);
        assert_eq!(head, json!({"state": "playing", "reason": null, "streamKeyProblem": "cannot decrypt"}));
        let head = status_head(false, true, Some("missing"), None, false, true);
        assert_eq!(head, json!({"state": "needs-stream-key", "reason": "missing", "streamKeyProblem": "missing"}));
        let head = status_head(false, false, None, Some("no such playlist"), false, false);
        assert_eq!(head, json!({"state": "waiting-for-playlist", "reason": "no such playlist", "streamKeyProblem": null}));
        assert_eq!(status_head(false, false, None, None, false, false)["state"], "starting");
        assert_eq!(status_head(false, false, None, None, true, true)["state"], "recovering");
        assert_eq!(status_head(true, true, Some("x"), None, true, false)["state"], "stopping");
    }

    #[test]
    fn a_failed_first_playlist_fetch_is_retried_and_reported_once() {
        assert_eq!(playlist_failure(true, false), PlaylistFailure { refetch: true, event: Some("critical") });
        assert_eq!(playlist_failure(true, true), PlaylistFailure { refetch: true, event: None });
        assert_eq!(playlist_failure(false, false), PlaylistFailure { refetch: false, event: Some("warn") });
    }

    #[test]
    fn a_duplicate_fetch_of_the_loaded_playlist_does_not_switch() {
        use PlaylistAction::*;
        // cold start: the first result loads (and resumes), a second one for the same id is dropped
        assert_eq!(playlist_action(true, "", "PLa", "PLa"), Load);
        assert_eq!(playlist_action(false, "PLa", "PLa", "PLa"), Drop);
        // a real switch, and a fetch a later reload superseded
        assert_eq!(playlist_action(false, "PLa", "PLb", "PLb"), Switch);
        assert_eq!(playlist_action(false, "PLa", "PLb", "PLa"), Drop);
        assert_eq!(playlist_action(true, "", "PLa", "PLb"), Drop);
    }

    /// A process that stands in for a running encoder until the test kills it.
    fn running_child() -> Child {
        procs::command("cmd").args(["/c", "ping -n 30 127.0.0.1 >nul"]).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap()
    }

    fn event_lines(ctl: &Ctl, kind: &str) -> Vec<Value> {
        let file = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-"));
        let text = file.map_or(String::new(), |f| std::fs::read_to_string(f.path()).unwrap());
        text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|v| v["kind"] == kind).collect()
    }

    #[test]
    fn finished_downloads_are_kept_at_start_and_partials_removed() {
        let tmp = tempfile::Builder::new().prefix("sl-adopt-").tempdir().unwrap();
        let dir = tmp.path();
        for (name, bytes) in [("dQw4w9WgXcQ.mp4", 7), ("a-b_c.mp4", 3), ("x1.mp4.part", 5), ("x1.f137.mp4", 5), ("x1.f140.m4a", 5), ("x1.temp.mp4", 5), ("x1.mp4.ytdl", 5), ("x1.f137.mp4.part-Frag3", 5), ("empty.mp4", 0)] {
            std::fs::write(dir.join(name), vec![0u8; bytes]).unwrap();
        }

        let kept = adopt_cache(&dir);

        assert_eq!(kept, HashMap::from([("dQw4w9WgXcQ".to_string(), 7), ("a-b_c".to_string(), 3)]));
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["a-b_c.mp4", "dQw4w9WgXcQ.mp4"]);
        assert!(adopt_cache(&dir.join("missing")).is_empty() && dir.join("missing").is_dir(), "the cache folder is made when absent");
    }

    #[test]
    fn a_resume_with_the_video_on_disk_feeds_the_file_and_asks_youtube_nothing() {
        let mut ctl = test_ctl("resume-on-disk", &[]);
        ctl.playlist_wanted = true;
        ctl.settings.playlist_id = "PLa".into();
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::write(ctl.cache.join("b.mp4"), [0u8; 10]).unwrap();
        ctl.kept = adopt_cache(&ctl.cache);
        std::fs::write(ctl.state_file(), json!({"index": 1, "id": "b", "position": 50.5}).to_string()).unwrap();
        ctl.enc.child = Some(running_child());

        ctl.on_playlist("PLa".into(), entries(&["a", "b", "c"]));
        ctl.playlist_wanted = false;
        ctl.tick();

        let _ = ctl.enc.child.take().map(|mut c| c.kill());
        assert!(ctl.videos[1].on_disk && ctl.videos[1].disk_bytes == 10);
        assert!(ctl.resolving.is_empty(), "a resolve was requested: {:?}", ctl.resolving);
        // test_ctl has no ffmpeg: the attempt shows up as a failed spawn of a file feeder at the resume point
        let spawn = event_lines(&ctl, "feeder-spawn-failed");
        assert_eq!((spawn[0]["index"].as_u64(), spawn[0]["source"].as_str()), (Some(1), Some("file")), "{spawn:?}");
        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos)), Some((1, 50.5)));
    }

    #[test]
    fn kept_bytes_count_toward_the_budget() {
        let mut ctl = test_ctl("kept-budget", &[]);
        ctl.settings.playlist_id = "PLa".into();
        ctl.settings.cache_budget_mb = 50;
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::File::create(ctl.cache.join("b.mp4")).unwrap().set_len(60 * 1_048_576).unwrap();
        ctl.kept = adopt_cache(&ctl.cache);

        ctl.on_playlist("PLa".into(), entries(&["a", "b", "c"]));
        ctl.videos[0].bytes = Some(1);

        assert_eq!((ctl.videos[1].disk_bytes, ctl.videos[1].bytes), (60 * 1_048_576, Some(60 * 1_048_576)));
        assert_eq!(ctl.window(), [0], "a 60 MB kept file fits a 50 MB budget");
    }

    #[test]
    fn a_kept_file_for_a_video_not_in_the_playlist_is_deleted_at_load() {
        let mut ctl = test_ctl("kept-stray", &[]);
        ctl.settings.playlist_id = "PLa".into();
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::write(ctl.cache.join("gone.mp4"), [0u8; 4]).unwrap();
        ctl.kept = adopt_cache(&ctl.cache);

        ctl.on_playlist("PLa".into(), entries(&["a", "b"]));

        assert!(!ctl.cache.join("gone.mp4").exists());
        assert!(ctl.kept.is_empty());
    }

    fn save_playlist(ctl: &Ctl, id: &str, ids: &[&str]) {
        ctl.logs.write("playlist.json", &saved_playlist_json(id, &entries(ids).unwrap()));
    }

    #[test]
    fn a_failed_first_fetch_falls_back_to_the_saved_list_of_the_same_playlist() {
        let mut ctl = test_ctl("from-saved", &[]);
        ctl.settings.playlist_id = "PLa".into();
        save_playlist(&ctl, "PLa", &["a", "b", "c"]);

        ctl.on_playlist("PLa".into(), Err("YouTube bot check: sign in to confirm you're not a bot".into()));

        assert_eq!(ctl.videos.iter().map(|v| v.entry.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(ctl.playlist, "PLa");
        assert!(ctl.playlist_wanted, "the fetch is not tried again");
        assert!(ctl.target.is_some(), "nothing to play from the saved list");
        assert_eq!(events(&ctl).iter().filter(|(_, k)| k == "playlist-from-saved").count(), 1, "{:?}", events(&ctl));
    }

    #[test]
    fn a_saved_list_of_another_playlist_is_never_used() {
        let mut ctl = test_ctl("from-saved-other", &[]);
        ctl.settings.playlist_id = "PLa".into();
        save_playlist(&ctl, "PLb", &["x", "y"]);
        // the format before 3.0.2 has no playlist id at all
        let mut old = test_ctl("from-saved-old", &[]);
        old.settings.playlist_id = "PLa".into();
        old.logs.write("playlist.json", r#"[{"id":"x","title":"x","duration":1}]"#);

        ctl.on_playlist("PLa".into(), Err("bot check".into()));
        old.on_playlist("PLa".into(), Err("bot check".into()));

        for c in [&ctl, &old] {
            assert!(c.videos.is_empty() && c.target.is_none());
            assert!(c.playlist_wanted);
            assert!(!events(c).iter().any(|(_, k)| k == "playlist-from-saved"));
        }
    }

    #[test]
    fn the_fetched_list_replaces_the_saved_one_without_cutting_what_plays() {
        let mut ctl = test_ctl("from-saved-back", &[]);
        ctl.settings.playlist_id = "PLa".into();
        save_playlist(&ctl, "PLa", &["a", "b"]);
        ctl.on_playlist("PLa".into(), Err("bot check".into()));
        ctl.playlist_wanted = false;
        let target = ctl.target.clone().map(|t| (t.index, t.pos, t.reason));

        ctl.on_playlist("PLa".into(), Ok(vec![Entry { id: "a".into(), title: "New title".into(), duration: Some(5.0) }, Entry { id: "b".into(), title: "b".into(), duration: None }]));

        assert_eq!(ctl.videos[0].entry.title, "New title");
        assert!(!ctl.playlist_wanted, "fetched again after it worked");
        assert_eq!(ctl.target.clone().map(|t| (t.index, t.pos, t.reason)), target, "the same list cut the stream");
        let saved = std::fs::read_to_string(ctl.logs.dir.join("playlist.json")).unwrap();
        assert!(saved.contains("New title") && saved.contains("PLa"), "{saved}");
    }

    #[test]
    fn a_fetched_list_that_differs_from_the_saved_one_goes_on_with_the_same_video() {
        let mut ctl = test_ctl("from-saved-moved", &[]);
        ctl.settings.playlist_id = "PLa".into();
        save_playlist(&ctl, "PLa", &["a", "b"]);
        ctl.on_playlist("PLa".into(), Err("bot check".into()));
        ctl.seams.push(Seam { offset: BASE, index: 1, source: Source::File, start_pos: 40.0 });
        ctl.enc.media = 2.0;

        ctl.on_playlist("PLa".into(), entries(&["new", "a", "b"]));

        let t = ctl.target.clone().expect("no target");
        assert_eq!(ctl.id(t.index), "b");
        assert!((t.pos - 42.0).abs() < 0.1, "{}", t.pos);
    }

    #[test]
    fn a_cookie_store_failure_never_counts_toward_the_breaker_and_is_critical_once() {
        let mut ctl = test_ctl("cookies", &["a", "b", "c"]);
        ctl.settings.cookies_from_browser = "firefox".into();
        ctl.set_target(0, 0.0, "coldstart", false);
        let reason = "ERROR: could not find firefox cookies database in 'C:\\nope'";

        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            ctl.on_resolved(i, id, Purpose::Play, Err(reason.into()));
        }

        assert_eq!((ctl.breaker.open, ctl.breaker.failures), (false, 0));
        assert!(ctl.videos.iter().all(|v| !v.skipped && v.retries == 0), "a cookie failure moved the ladder");
        let ev = event_lines(&ctl, "cookies-unreadable");
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_eq!((ev[0]["level"].as_str(), ev[0]["browser"].as_str()), (Some("critical"), Some("firefox")));
        assert!(ev[0]["reason"].as_str().unwrap().starts_with("could not find firefox cookies database"), "{}", ev[0]);
        assert!(ctl.youtube_slot().is_none(), "yt-dlp runs again at once with the same broken cookies");
        assert!(ctl.status()["youtube"]["cookieProblem"].as_str().unwrap().contains("firefox"), "{}", ctl.status());
    }

    #[test]
    fn the_status_says_whether_a_bot_check_paused_youtube() {
        let mut failing = test_ctl("status-failing", &["a"]);
        let mut blocked = test_ctl("status-bot", &["a"]);

        for _ in 0..3 {
            failing.breaker_result(false, false, true, false, "ERROR: [youtube] a: Requested format is not available");
        }
        blocked.breaker_result(false, true, true, false, "bot check");

        assert_eq!(failing.status()["youtube"]["bot"], json!(false), "{}", failing.status());
        assert_eq!(blocked.status()["youtube"]["bot"], json!(true), "{}", blocked.status());
    }

    #[test]
    fn a_probe_that_fails_on_cookies_frees_the_probe_and_keeps_the_level() {
        let mut ctl = test_ctl("cookies-probe", &["a"]);
        ctl.breaker_result(false, true, true, false, "bot check");
        ctl.breaker.probing = true;

        ctl.breaker_result(false, false, true, true, "ERROR: Could not copy Chrome cookie database. See  https://github.com/yt-dlp/yt-dlp/issues/7271  for more info");

        assert!(ctl.breaker.open && !ctl.breaker.probing);
        assert_eq!(ctl.breaker.level, 0);
    }

    #[test]
    fn a_reload_applies_the_cookie_browser_to_yt_dlp_at_once() {
        let mut ctl = reload_ctl("reload-cookies", "PLa");
        std::fs::write(&ctl.args.config, json!({"playlists": [{"id": "PLa"}], "supervisor": {}, "ytdlCookiesFromBrowser": "firefox"}).to_string()).unwrap();

        let r = ctl.reload(None, None, None).unwrap();

        assert_eq!(*ctl.yt.cookies.lock().unwrap(), "firefox");
        assert_eq!(r["restartRequired"], false);
    }

    /// Args for a root in a fresh temp folder whose config.json is `config`. The folder goes when
    /// the `TempDir` drops: bind it as `_dir`, since `_` drops it at once.
    fn startup_args(name: &str, config: &Value) -> (tempfile::TempDir, Args) {
        let dir = tempfile::Builder::new().prefix(&format!("sl-startup-{name}-")).tempdir().unwrap();
        let d = dir.path().to_string_lossy().into_owned();
        let args = parse_args(&["--root".into(), d.clone(), "--data".into(), d]).unwrap();
        std::fs::create_dir_all(args.config.parent().unwrap()).unwrap();
        std::fs::write(&args.config, config.to_string()).unwrap();
        (dir, args)
    }

    #[test]
    fn a_startup_root_is_removed_when_its_test_ends() {
        let root = {
            let (_dir, args) = startup_args("ends", &json!({"playlists": []}));
            assert!(args.config.is_file());
            args.paths.root.clone()
        };

        assert!(!root.exists(), "{} was left behind", root.display());
    }

    #[test]
    fn a_startup_root_is_removed_when_its_test_panics() {
        let mut root = std::path::PathBuf::new();

        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (_dir, args) = startup_args("panics", &json!({"playlists": []}));
            root = args.paths.root.clone();
            panic!("the test failed");
        }));

        assert!(r.is_err());
        assert!(!root.as_os_str().is_empty() && !root.exists(), "{} was left behind", root.display());
    }

    fn refused_events(args: &Args) -> Vec<Value> {
        let dir = args.paths.data.join("logs");
        let text: String = std::fs::read_dir(&dir).into_iter().flatten().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-")).map(|e| std::fs::read_to_string(e.path()).unwrap()).collect();
        text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|v| v["kind"] == "config-refused").collect()
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn a_refused_config_is_logged_and_exits_3_never_2() {
        let (_dir, args) = startup_args("refused", &json!({"playlists": [{"id": "P"}], "supervisor": {}, "ytdlCookiesFromBrowser": "x".repeat(201)}));
        let (tx, _rx) = channel();

        let r = bind_then_settings(&args, free_port(), tx, Arc::default(), Arc::default());

        assert_eq!(r.err(), Some(CONFIG_REFUSED_EXIT));
        assert_eq!(CONFIG_REFUSED_EXIT, 3);
        let ev = refused_events(&args);
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_eq!(ev[0]["level"], "critical");
        assert!(ev[0]["reason"].as_str().unwrap().contains("ytdlCookiesFromBrowser"), "{}", ev[0]);
    }

    #[test]
    fn unknown_encoder_is_still_refused() {
        let (_dir, args) = startup_args("unknown-encoder", &json!({"playlists": [{"id": "P"}], "supervisor": {"encoder": "h265"}}));
        let (tx, _rx) = channel();

        let r = bind_then_settings(&args, free_port(), tx, Arc::default(), Arc::default());

        assert_eq!(r.err(), Some(CONFIG_REFUSED_EXIT));
        let ev = refused_events(&args);
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_eq!(ev[0]["reason"], "unknown encoder \"h265\" (h264_nvenc, h264_amf, h264_qsv, libx264)");
    }

    #[test]
    fn bad_cookie_value_is_still_refused() {
        let (_dir, args) = startup_args("bad-cookies", &json!({"playlists": [{"id": "P"}], "supervisor": {}, "ytdlCookiesFromBrowser": "fire\u{7}fox"}));
        let (tx, _rx) = channel();

        let r = bind_then_settings(&args, free_port(), tx, Arc::default(), Arc::default());

        assert_eq!(r.err(), Some(CONFIG_REFUSED_EXIT));
        let ev = refused_events(&args);
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_eq!(ev[0]["reason"], "config.json: ytdlCookiesFromBrowser contains a control character");
    }

    #[test]
    fn a_taken_port_exits_2_even_with_a_bad_config() {
        let (_dir, args) = startup_args("taken", &json!({"playlists": []}));
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (tx, _rx) = channel();

        let r = bind_then_settings(&args, held.local_addr().unwrap().port(), tx, Arc::default(), Arc::default());

        assert_eq!(r.err(), Some(2));
        assert!(refused_events(&args).is_empty(), "a duplicate launch wrote the live one's logs");
    }

    #[test]
    fn a_good_config_binds_and_loads() {
        let (_dir, args) = startup_args("good", &json!({"playlists": [{"id": "P"}], "supervisor": {"encoder": "libx264"}}));
        let (tx, _rx) = channel();

        let s = bind_then_settings(&args, free_port(), tx, Arc::default(), Arc::default()).unwrap();

        assert_eq!(s.playlist_id, "P");
    }

    #[test]
    fn cookies_yt_dlp_went_on_without_are_a_warning_once_per_streak() {
        let mut ctl = test_ctl("cookies-skipped", &["a"]);
        ctl.settings.cookies_from_browser = "chrome".into();
        let dpapi = "Failed to decrypt with DPAPI. See  https://github.com/yt-dlp/yt-dlp/issues/10927  for more info";

        ctl.yt.note_cookies(Some(dpapi.into()));
        ctl.yt.note_cookies(Some(dpapi.into()));
        ctl.tick();
        ctl.yt.note_cookies(None);
        ctl.yt.note_cookies(Some(dpapi.into()));
        ctl.tick();

        let ev = event_lines(&ctl, "cookies-unreadable");
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert!(ev.iter().all(|e| e["level"] == "warn" && e["browser"] == "chrome"), "{ev:?}");
        assert!(ev[0]["reason"].as_str().unwrap().starts_with("Failed to decrypt with DPAPI"), "{}", ev[0]);
    }

    #[test]
    fn a_file_feeder_that_fails_before_any_frame_drops_the_file_and_retries_from_the_url() {
        let mut ctl = test_ctl("bad-file", &["a", "b"]);
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::write(ctl.cache.join("b.mp4"), [0u8; 64]).unwrap();
        (ctl.videos[1].on_disk, ctl.videos[1].disk_bytes) = (true, 64);
        ctl.feeder_seq = 7;
        ctl.live = Some(Feeder { seq: 7, child: Arc::new(Mutex::new(exited_child())), index: 1, source: Source::File, start_pos: 30.0, offset: BASE, started: Instant::now(), filler: false, expire: None });

        ctl.on_feeder_exit(7, Some(1), 0);

        assert!(!ctl.videos[1].on_disk && ctl.videos[1].disk_bytes == 0);
        assert!(!ctl.cache.join("b.mp4").exists(), "the broken file is still there");
        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "retry")));
    }

    #[test]
    fn a_file_feeder_that_fails_after_frames_keeps_the_file_and_retries_from_it() {
        let mut ctl = test_ctl("crash-mid-file", &["a", "b"]);
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::write(ctl.cache.join("b.mp4"), [0u8; 64]).unwrap();
        (ctl.videos[1].on_disk, ctl.videos[1].disk_bytes) = (true, 64);
        ctl.feeder_seq = 7;
        ctl.live = Some(Feeder { seq: 7, child: Arc::new(Mutex::new(exited_child())), index: 1, source: Source::File, start_pos: 30.0, offset: BASE, started: Instant::now(), filler: false, expire: None });

        ctl.on_feeder_exit(7, Some(1), 500);

        assert!(ctl.videos[1].on_disk && ctl.videos[1].disk_bytes == 64, "a crash mid-file threw away the download");
        assert!(ctl.cache.join("b.mp4").exists());
        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "retry")));
    }

    #[test]
    fn an_on_air_video_missing_from_the_fetched_list_goes_on_at_its_index_and_keeps_its_file() {
        let mut ctl = test_ctl("from-saved-gone", &[]);
        ctl.settings.playlist_id = "PLa".into();
        save_playlist(&ctl, "PLa", &["a", "b", "c", "d"]);
        ctl.on_playlist("PLa".into(), Err("bot check".into()));
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::write(ctl.cache.join("c.mp4"), [0u8; 8]).unwrap();
        (ctl.videos[2].on_disk, ctl.videos[2].disk_bytes) = (true, 8);
        ctl.seams.push(Seam { offset: BASE, index: 2, source: Source::File, start_pos: 40.0 });
        ctl.live = Some(Feeder { seq: 1, child: Arc::new(Mutex::new(running_child())), index: 2, source: Source::File, start_pos: 40.0, offset: BASE, started: Instant::now(), filler: false, expire: None });
        let file_in_use = ctl.cache.join("c.mp4").exists();

        ctl.on_playlist("PLa".into(), entries(&["a", "b", "x", "y", "z"]));

        assert!(file_in_use);
        assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(2), "went back to video 0");
        assert!(ctl.strays.iter().any(|s| s.path == ctl.cache.join("c.mp4")), "the on-air file was not left for the next pass");
    }

    #[test]
    fn a_failed_first_fetch_with_a_saved_list_sends_no_playlist_failed_alert() {
        let mut ctl = test_ctl("from-saved-quiet", &[]);
        ctl.settings.playlist_id = "PLa".into();
        save_playlist(&ctl, "PLa", &["a", "b"]);

        ctl.on_playlist("PLa".into(), Err("bot check".into()));

        assert!(!events(&ctl).iter().any(|(_, k)| k == "playlist-failed"), "{:?}", events(&ctl));
    }

    #[test]
    fn a_playlist_switch_ends_the_saved_list_mode() {
        let mut ctl = reload_ctl("from-saved-switch", "PLb");
        ctl.from_saved = true;

        ctl.reload(None, None, None).unwrap();
        ctl.on_playlist("PLb".into(), entries(&["p", "q"]));

        assert!(!ctl.from_saved);
    }

    #[test]
    fn test_flags_need_debug_faults_and_old_flags_are_gone() {
        let args = |a: &[&str]| parse_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(args(&["--root", "x", "--hours", "1"]).err().unwrap().contains("--debug-faults"));
        assert!(args(&["--root", "x", "--port", "1"]).err().unwrap().contains("--port"));
        let a = args(&["--root", "x", "--debug-faults", "--hours", "0.5", "--data", "d"]).unwrap();
        assert_eq!(a.dev.hours, Some(0.5));
        assert!(a.paths.data.ends_with("d") && a.config.ends_with("app/config.json"));
    }

    #[test]
    fn ports_are_test_knobs_with_the_production_defaults() {
        let args = |a: &[&str]| parse_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let a = args(&["--root", "x"]).unwrap();
        assert_eq!((a.api_port, a.token_port), (4417, 4416));
        assert!(args(&["--root", "x", "--token-port", "4426"]).err().unwrap().contains("--debug-faults"));
        let b = args(&["--root", "x", "--debug-faults", "--api-port", "4427", "--token-port", "4426"]).unwrap();
        assert_eq!((b.api_port, b.token_port), (4427, 4426));
    }

    fn write_config(ctl: &Ctl, ids: &[&str]) {
        std::fs::create_dir_all(ctl.args.config.parent().unwrap()).unwrap();
        let lists: Vec<Value> = ids.iter().map(|id| json!({"id": id})).collect();
        std::fs::write(&ctl.args.config, json!({"playlists": lists, "supervisor": {}}).to_string()).unwrap();
    }

    /// A control loop with `ids` configured and `first` loaded, nothing fed yet.
    fn list_ctl(name: &str, ids: &[&str], first: &str, videos: &[&str]) -> TestCtl {
        let mut ctl = test_ctl(name, &[]);
        write_config(&ctl, ids);
        ctl.settings.playlist_id = first.into();
        ctl.settings.playlist_ids = ids.iter().map(|id| id.to_string()).collect();
        ctl.on_playlist(first.into(), entries(videos));
        ctl
    }

    /// PLa (a, b) loaded first, PLb (p, q, r) after it, config.json naming both.
    fn ring_ctl(name: &str) -> TestCtl {
        let mut ctl = list_ctl(name, &["PLa", "PLb"], "PLa", &["a", "b"]);
        ctl.on_extra_list("PLb".into(), entries(&["p", "q", "r"]));
        ctl.target = None;
        ctl
    }

    fn on_air(ctl: &mut Ctl, index: usize, pos: f64) {
        ctl.seams.clear();
        ctl.seams.push(Seam { offset: BASE, index, source: Source::File, start_pos: pos });
    }

    fn ring(ctl: &Ctl) -> Vec<String> {
        ctl.videos.iter().map(|v| v.entry.id.clone()).collect()
    }

    fn event_kinds(ctl: &Ctl, kind: &str) -> Vec<Value> {
        let file = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-"));
        file.map_or(String::new(), |f| std::fs::read_to_string(f.path()).unwrap()).lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|v| v["kind"] == kind).collect()
    }

    /// Every condition `periodic` asks of a state write, so a test sees only the one it is about.
    fn ready_to_save_state(ctl: &mut Ctl) {
        ctl.enc.child = Some(exited_child());
        ctl.target = None;
        ctl.step = "none";
        ctl.last_state = Instant::now() - Duration::from_secs(3);
    }

    /// The video at `index` has just played to its end.
    fn finish_video(ctl: &mut Ctl, index: usize) {
        ctl.feeder_seq = 7;
        ctl.live = Some(Feeder { seq: 7, child: Arc::new(Mutex::new(exited_child())), index, source: Source::File, start_pos: 100.0, offset: BASE, started: Instant::now(), filler: false, expire: None });
        ctl.on_feeder_exit(7, Some(0), 3000);
    }

    #[test]
    fn a_configured_list_joins_the_ring_after_the_loaded_one() {
        let ctl = ring_ctl("ring-joins");

        assert_eq!(ring(&ctl), ["a", "b", "p", "q", "r"]);
        assert_eq!(ctl.spans, [Span { id: "PLa".into(), start: 0, len: 2 }, Span { id: "PLb".into(), start: 2, len: 3 }]);
    }

    #[test]
    fn a_list_that_played_to_its_end_goes_on_to_the_next_list() {
        let mut ctl = ring_ctl("ring-advance");

        finish_video(&mut ctl, 1);

        assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos, t.reason, t.gated)), Some(("p".to_string(), 0.0, "normal", true)));
    }

    #[test]
    fn the_last_list_goes_on_to_the_first() {
        let mut ctl = ring_ctl("ring-wrap");

        finish_video(&mut ctl, 4);

        assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("a".to_string()));
    }

    #[test]
    fn a_single_list_goes_back_to_its_first_video() {
        let mut ctl = list_ctl("ring-single", &["PLa"], "PLa", &["a", "b"]);
        ctl.target = None;

        finish_video(&mut ctl, 1);

        assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(0));
    }

    #[test]
    fn the_look_ahead_reaches_into_the_next_list() {
        let mut ctl = ring_ctl("ring-window");
        ctl.settings.cache_budget_mb = 1000;
        ctl.videos.iter_mut().for_each(|v| v.bytes = Some(1_000_000));
        on_air(&mut ctl, 1, 50.0);

        assert!(ctl.window().contains(&2), "{:?}", ctl.window());
    }

    #[test]
    fn status_counts_videos_within_the_list_on_air() {
        let mut ctl = ring_ctl("ring-status");
        on_air(&mut ctl, 3, 12.0);

        let s = ctl.status();

        assert_eq!(s["playing"]["id"], "q");
        assert_eq!(s["playing"]["index"], 1);
        assert_eq!(s["playing"]["playlistId"], "PLb");
        assert_eq!(s["playlistCount"], 3);
    }

    #[test]
    fn status_has_no_list_before_one_loads() {
        let ctl = test_ctl("ring-status-empty", &[]);

        assert_eq!(ctl.status()["playing"]["playlistId"], Value::Null);
    }

    #[test]
    fn a_jump_number_counts_within_the_list_on_air() {
        let mut ctl = ring_ctl("ring-jump");
        on_air(&mut ctl, 3, 12.0);

        send_control(&mut ctl, "jump", Some(2), None).unwrap();

        assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("r".to_string()));
    }

    #[test]
    fn a_jump_number_past_the_end_of_the_list_is_refused() {
        let mut ctl = ring_ctl("ring-jump-past");
        on_air(&mut ctl, 0, 12.0);

        let r = send_control(&mut ctl, "jump", Some(2), None);

        assert_eq!(r.unwrap_err(), "index 2 out of range 0..1");
        assert_eq!(ctl.target.as_ref().map(|t| t.index), None);
    }

    #[test]
    fn a_jump_by_id_prefers_the_list_on_air_when_a_video_is_in_two_lists() {
        let mut ctl = list_ctl("ring-jump-dup", &["PLa", "PLb"], "PLa", &["a", "same"]);
        ctl.on_extra_list("PLb".into(), entries(&["p", "same"]));
        ctl.target = None;
        on_air(&mut ctl, 2, 12.0);

        send_control(&mut ctl, "jump", Some(0), Some("same")).unwrap();

        assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(3));
    }

    #[test]
    fn next_on_the_last_video_of_a_list_goes_to_the_next_list() {
        let mut ctl = ring_ctl("ring-next");
        on_air(&mut ctl, 1, 12.0);

        send_control(&mut ctl, "next", None, None).unwrap();

        assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("p".to_string()));
    }

    #[test]
    fn a_reload_naming_a_list_in_the_ring_starts_at_its_video_without_a_fetch() {
        let mut ctl = ring_ctl("ring-named");
        on_air(&mut ctl, 0, 12.0);

        ctl.reload(Some("PLb".into()), Some(1), None).unwrap();

        assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.reason)), Some(("q".to_string(), "control")));
        assert!(!ctl.playlist_wanted, "the list was fetched again");
        assert_eq!(ctl.settings.playlist_ids, ["PLa", "PLb"], "the configured order changed");
    }

    #[test]
    fn a_reload_naming_a_video_id_finds_it_in_that_list() {
        let mut ctl = ring_ctl("ring-named-id");
        on_air(&mut ctl, 0, 12.0);

        ctl.reload(Some("PLb".into()), Some(0), Some("r".into())).unwrap();

        assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("r".to_string()));
    }

    #[test]
    fn a_reload_naming_a_list_with_no_video_starts_at_its_first() {
        let mut ctl = ring_ctl("ring-named-first");
        on_air(&mut ctl, 0, 12.0);

        ctl.reload(Some("PLb".into()), None, None).unwrap();

        assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("p".to_string()));
    }

    #[test]
    fn a_reload_naming_a_video_in_the_list_on_air_starts_there() {
        let mut ctl = ring_ctl("ring-named-same");
        on_air(&mut ctl, 2, 12.0);

        ctl.reload(Some("PLb".into()), Some(2), None).unwrap();

        assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("r".to_string()));
    }

    #[test]
    fn a_reload_naming_the_list_on_air_with_no_video_moves_nothing() {
        let mut ctl = ring_ctl("ring-named-same-no-video");
        on_air(&mut ctl, 2, 12.0);

        ctl.reload(Some("PLb".into()), None, None).unwrap();

        assert_eq!(ctl.control_seq, 0);
    }

    #[test]
    fn a_reload_naming_a_list_not_in_the_config_is_refused() {
        let mut ctl = ring_ctl("ring-named-unknown");
        on_air(&mut ctl, 0, 12.0);

        let r = ctl.reload(Some("PLother".into()), None, None);

        assert!(r.is_err());
        assert_eq!(ctl.target.as_ref().map(|t| t.index), None);
    }

    #[test]
    fn a_reload_naming_a_list_that_has_not_loaded_fetches_it_and_starts_there() {
        let mut ctl = ring_ctl("ring-named-fetch");
        on_air(&mut ctl, 0, 12.0);
        write_config(&ctl, &["PLa", "PLb", "PLc"]);

        ctl.reload(Some("PLc".into()), Some(1), None).unwrap();
        assert!(ctl.playlist_wanted);
        ctl.on_playlist("PLc".into(), entries(&["x", "y"]));

        assert_eq!(ring(&ctl), ["a", "b", "p", "q", "r", "x", "y"]);
        assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("y".to_string()));
    }

    #[test]
    fn a_reload_with_no_name_stays_on_the_list_the_ring_moved_on_to() {
        let mut ctl = ring_ctl("ring-settings-save");
        on_air(&mut ctl, 3, 12.0);

        ctl.reload(None, None, None).unwrap();

        assert_eq!(ctl.control_seq, 0, "a settings save moved the stream");
        assert!(!ctl.playlist_wanted);
        assert_eq!(ctl.settings.playlist_id, "PLb");
    }

    #[test]
    fn a_reload_with_no_name_keeps_trying_a_list_played_from_its_saved_copy() {
        let mut ctl = ring_ctl("ring-settings-save-saved");
        on_air(&mut ctl, 0, 12.0);
        (ctl.from_saved, ctl.playlist_wanted) = (true, true);

        ctl.reload(None, None, None).unwrap();

        assert!(ctl.playlist_wanted, "the retry of the real list stopped");
    }

    #[test]
    fn a_reload_dropping_the_list_on_air_goes_to_a_list_that_is_left() {
        let mut ctl = ring_ctl("ring-dropped");
        on_air(&mut ctl, 0, 12.0);
        write_config(&ctl, &["PLb"]);

        ctl.reload(None, None, None).unwrap();

        assert_eq!(ring(&ctl), ["p", "q", "r"]);
        assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("p".to_string(), 0.0)));
    }

    #[test]
    fn a_reload_dropping_another_list_keeps_the_video_on_air() {
        let mut ctl = ring_ctl("ring-dropped-other");
        on_air(&mut ctl, 1, 42.0);
        write_config(&ctl, &["PLa"]);

        ctl.reload(None, None, None).unwrap();

        assert_eq!(ring(&ctl), ["a", "b"]);
        assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("b".to_string(), 42.0)));
    }

    #[test]
    fn a_rebuilt_ring_waits_for_the_seams_from_before_it_to_leave() {
        let mut ctl = ring_ctl("ring-settling");
        on_air(&mut ctl, 1, 42.0);
        ctl.last_view = Some(1);
        write_config(&ctl, &["PLa"]);

        ctl.reload(None, None, None).unwrap();

        assert_eq!(ctl.last_view, None);
        assert_eq!(ctl.ring_settled_at, ctl.queue_end());
    }

    #[test]
    fn a_list_added_at_the_end_joins_without_touching_the_stream() {
        let mut ctl = ring_ctl("ring-added");
        on_air(&mut ctl, 1, 12.0);
        write_config(&ctl, &["PLa", "PLb", "PLc"]);

        ctl.reload(None, None, None).unwrap();
        ctl.on_extra_list("PLc".into(), entries(&["x"]));

        assert_eq!(ring(&ctl), ["a", "b", "p", "q", "r", "x"]);
        assert_eq!(ctl.control_seq, 0, "adding a list jumped");
    }

    #[test]
    fn a_new_order_keeps_the_video_on_air_at_its_position() {
        let mut ctl = ring_ctl("ring-reorder");
        write_config(&ctl, &["PLa", "PLb", "PLc"]);
        ctl.reload(None, None, None).unwrap();
        ctl.on_extra_list("PLc".into(), entries(&["x"]));
        on_air(&mut ctl, 3, 42.0);
        write_config(&ctl, &["PLa", "PLc", "PLb"]);

        ctl.reload(None, None, None).unwrap();

        assert_eq!(ring(&ctl), ["a", "b", "x", "p", "q", "r"]);
        assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("q".to_string(), 42.0)));
    }

    #[test]
    fn a_list_that_loads_late_takes_its_place_in_the_order() {
        let mut ctl = list_ctl("ring-late", &["PLa", "PLb", "PLc"], "PLa", &["a"]);
        ctl.on_extra_list("PLb".into(), Err("not now".into()));
        ctl.on_extra_list("PLc".into(), entries(&["x", "y"]));
        ctl.target = None;
        on_air(&mut ctl, 2, 42.0);

        ctl.on_extra_list("PLb".into(), entries(&["p"]));

        assert_eq!(ring(&ctl), ["a", "p", "x", "y"]);
        assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("y".to_string(), 42.0)));
    }

    #[test]
    fn the_ring_started_on_a_later_list_keeps_who_follows_whom() {
        let mut ctl = list_ctl("ring-rotated", &["PLa", "PLb", "PLc"], "PLb", &["p"]);

        ctl.on_extra_list("PLc".into(), entries(&["x"]));
        ctl.on_extra_list("PLa".into(), entries(&["a"]));

        assert_eq!(ring(&ctl), ["p", "x", "a"]);
        assert_eq!(ctl.control_seq, 0, "lists joining in order moved no video");
    }

    #[test]
    fn a_file_kept_for_a_later_list_waits_until_that_list_answers() {
        let mut ctl = test_ctl("ring-kept", &[]);
        write_config(&ctl, &["PLa", "PLb"]);
        ctl.settings.playlist_id = "PLa".into();
        ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
        std::fs::create_dir_all(&ctl.cache).unwrap();
        for f in ["p", "stray"] {
            std::fs::write(ctl.cache.join(format!("{f}.mp4")), [0u8; 8]).unwrap();
            ctl.kept.insert(f.to_string(), 8);
        }

        ctl.on_playlist("PLa".into(), entries(&["a"]));
        assert!(ctl.cache.join("p.mp4").exists(), "the later list's file went before that list answered");

        ctl.on_extra_list("PLb".into(), entries(&["p"]));
        assert!(ctl.videos[1].on_disk, "the later list did not claim its file");
        assert!(ctl.cache.join("p.mp4").exists());
        assert!(!ctl.cache.join("stray.mp4").exists(), "a file no list claims is still there");
    }

    #[test]
    fn a_file_kept_for_a_list_that_cannot_load_goes_once_it_has_answered() {
        let mut ctl = test_ctl("ring-kept-failed", &[]);
        write_config(&ctl, &["PLa", "PLb"]);
        ctl.settings.playlist_id = "PLa".into();
        ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::write(ctl.cache.join("p.mp4"), [0u8; 8]).unwrap();
        ctl.kept.insert("p".to_string(), 8);
        ctl.on_playlist("PLa".into(), entries(&["a"]));

        ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));

        assert!(!ctl.cache.join("p.mp4").exists());
    }

    #[test]
    fn a_list_that_fails_is_reported_once_and_tried_again_later() {
        let mut ctl = list_ctl("ring-failed", &["PLa", "PLb"], "PLa", &["a"]);

        ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
        ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));

        let failed = event_kinds(&ctl, "playlist-failed");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0]["level"], "warn");
        assert_eq!(failed[0]["playlistId"], "PLb");
        assert!(ctl.list_retry.get("PLb").is_some_and(|t| *t > Instant::now()), "no later try is planned");
        assert_eq!(ring(&ctl), ["a"]);
    }

    #[test]
    fn a_list_that_fails_never_opens_the_breaker_on_its_own() {
        let mut ctl = list_ctl("ring-failed-breaker", &["PLa", "PLb"], "PLa", &["a"]);

        for _ in 0..5 {
            ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
        }

        assert!(!ctl.breaker.open);
    }

    #[test]
    fn a_bot_check_on_a_list_opens_the_breaker() {
        let mut ctl = list_ctl("ring-failed-bot", &["PLa", "PLb"], "PLa", &["a"]);

        ctl.on_extra_list("PLb".into(), Err("Sign in to confirm you are not a bot".into()));

        assert!(ctl.breaker.open);
    }

    #[test]
    fn a_list_that_loads_after_failing_is_reported_as_recovered() {
        let mut ctl = list_ctl("ring-recovered", &["PLa", "PLb"], "PLa", &["a"]);
        ctl.on_extra_list("PLb".into(), Err("not now".into()));

        ctl.on_extra_list("PLb".into(), entries(&["p"]));

        assert_eq!(event_kinds(&ctl, "playlist-recovered").len(), 1);
        assert!(ctl.list_retry.is_empty());
    }

    #[test]
    fn a_list_taken_out_of_the_config_while_it_was_fetched_stays_out() {
        let mut ctl = ring_ctl("ring-removed-in-flight");

        ctl.on_extra_list("PLgone".into(), entries(&["z"]));

        assert_eq!(ring(&ctl), ["a", "b", "p", "q", "r"]);
    }

    /// PLa on air and PLb not in the ring yet.
    fn fetch_ctl(name: &str) -> TestCtl {
        let mut ctl = list_ctl(name, &["PLa", "PLb"], "PLa", &["a"]);
        ctl.target = None;
        ctl.ever_played = true;
        ctl
    }

    #[test]
    fn a_missing_list_is_fetched_once_a_video_is_on_air() {
        let mut ctl = fetch_ctl("ring-fetch");

        ctl.fetch_missing_list();

        assert!(ctl.list_fetching);
    }

    #[test]
    fn a_missing_list_waits_while_a_video_waits_for_youtube() {
        let mut ctl = fetch_ctl("ring-fetch-target");
        ctl.set_target(0, 0.0, "coldstart", false);

        ctl.fetch_missing_list();

        assert!(!ctl.list_fetching);
    }

    #[test]
    fn a_missing_list_is_not_asked_for_past_an_open_breaker() {
        let mut ctl = fetch_ctl("ring-fetch-breaker");
        ctl.breaker.open = true;
        ctl.breaker.retry_at = 0.0;

        ctl.fetch_missing_list();

        assert!(!ctl.list_fetching);
        assert!(!ctl.breaker.probing, "the list took the breaker's probe");
    }

    #[test]
    fn a_failed_list_is_not_asked_for_before_its_time() {
        let mut ctl = fetch_ctl("ring-fetch-retry");
        ctl.list_retry.insert("PLb".into(), Instant::now() + Duration::from_secs(60));

        ctl.fetch_missing_list();

        assert!(!ctl.list_fetching);
    }

    #[test]
    fn a_failed_list_does_not_hold_up_the_one_after_it() {
        let mut ctl = fetch_ctl("ring-fetch-next");
        ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into(), "PLc".into()];
        ctl.list_retry.insert("PLb".into(), Instant::now() + Duration::from_secs(60));

        ctl.fetch_missing_list();

        assert!(ctl.list_fetching);
    }

    #[test]
    fn a_start_goes_back_to_the_list_in_state_json() {
        let mut ctl = test_ctl("ring-start", &[]);
        ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
        std::fs::write(ctl.state_file(), json!({"playlistId": "PLb", "id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

        assert_eq!(ctl.start_list(), Some("PLb".to_string()));
    }

    #[test]
    fn a_start_with_a_list_no_longer_configured_takes_the_first() {
        let mut ctl = test_ctl("ring-start-gone", &[]);
        ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
        std::fs::write(ctl.state_file(), json!({"playlistId": "PLgone", "id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

        assert_eq!(ctl.start_list(), Some("PLa".to_string()));
    }

    #[test]
    fn a_start_from_a_state_file_with_no_list_takes_the_first() {
        let mut ctl = test_ctl("ring-start-old", &[]);
        ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
        std::fs::write(ctl.state_file(), json!({"id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

        assert_eq!(ctl.start_list(), Some("PLa".to_string()));
    }

    #[test]
    fn a_resume_in_the_later_list_goes_to_its_video_and_position() {
        let mut ctl = test_ctl("ring-resume", &[]);
        ctl.settings.playlist_id = "PLb".into();
        ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
        std::fs::write(ctl.state_file(), json!({"playlistId": "PLb", "id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

        ctl.on_playlist("PLb".into(), entries(&["p", "q", "r"]));

        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "resume")));
    }

    #[test]
    fn a_state_file_with_no_list_still_resumes_its_video() {
        let mut ctl = test_ctl("ring-resume-old", &[]);
        ctl.settings.playlist_id = "PLa".into();
        ctl.settings.playlist_ids = vec!["PLa".into()];
        std::fs::write(ctl.state_file(), json!({"id": "b", "index": 1, "position": 30.0}).to_string()).unwrap();

        ctl.on_playlist("PLa".into(), entries(&["a", "b", "c"]));

        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "resume")));
    }

    #[test]
    fn a_state_file_from_another_list_does_not_place_the_start() {
        let mut ctl = test_ctl("ring-resume-other", &[]);
        ctl.settings.playlist_id = "PLa".into();
        ctl.settings.playlist_ids = vec!["PLa".into()];
        std::fs::write(ctl.state_file(), json!({"playlistId": "PLgone", "id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

        ctl.on_playlist("PLa".into(), entries(&["a", "b", "c"]));

        assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((0, 0.0, "coldstart")));
    }

    #[test]
    fn the_state_file_names_the_list_and_counts_within_it() {
        let mut ctl = ring_ctl("ring-state");
        on_air(&mut ctl, 3, 12.0);
        ready_to_save_state(&mut ctl);

        ctl.periodic();

        let s: Value = serde_json::from_str(&std::fs::read_to_string(ctl.state_file()).unwrap()).unwrap();
        assert_eq!((s["playlistId"].as_str(), s["id"].as_str(), s["index"].as_u64()), (Some("PLb"), Some("q"), Some(1)));
    }

    #[test]
    fn no_state_is_saved_while_seams_from_before_a_rebuilt_ring_are_on_air() {
        let mut ctl = ring_ctl("ring-state-settling");
        on_air(&mut ctl, 3, 12.0);
        ready_to_save_state(&mut ctl);
        ctl.ring_settled_at = BASE + ticks(5.0);

        ctl.periodic();

        assert!(!ctl.state_file().exists());
    }

    #[test]
    fn an_encoder_restart_ends_the_wait_for_a_rebuilt_ring_to_settle() {
        let mut ctl = ring_ctl("ring-settle-restart");
        on_air(&mut ctl, 3, 12.0);
        ctl.enc.child = Some(exited_child());
        ctl.ring_settled_at = BASE + ticks(99999.0);

        ctl.encoder_down("test");

        assert_eq!(ctl.ring_settled_at, 0);
    }

    #[test]
    fn a_list_ending_is_logged_once_and_names_the_next_one() {
        let mut ctl = ring_ctl("ring-event");
        on_air(&mut ctl, 1, 90.0);
        ctl.periodic();

        on_air(&mut ctl, 2, 0.0);
        ctl.periodic();
        ctl.periodic();

        let advances = event_kinds(&ctl, "playlist-advance");
        assert_eq!(advances.len(), 1, "{advances:?}");
        assert_eq!((advances[0]["from"].as_str(), advances[0]["to"].as_str(), advances[0]["count"].as_u64(), advances[0]["finished"].as_bool()), (Some("PLa"), Some("PLb"), Some(3), Some(true)));
    }

    #[test]
    fn a_jump_to_another_list_is_logged_as_not_finished() {
        let mut ctl = ring_ctl("ring-event-jump");
        on_air(&mut ctl, 0, 90.0);
        ctl.periodic();

        on_air(&mut ctl, 3, 0.0);
        ctl.periodic();

        assert_eq!(event_kinds(&ctl, "playlist-advance")[0]["finished"], false);
    }

    #[test]
    fn a_single_list_going_round_is_logged() {
        let mut ctl = list_ctl("ring-event-restart", &["PLa"], "PLa", &["a", "b"]);
        ctl.target = None;
        on_air(&mut ctl, 1, 90.0);
        ctl.periodic();

        on_air(&mut ctl, 0, 0.0);
        ctl.periodic();

        let restarts = event_kinds(&ctl, "playlist-restart");
        assert_eq!(restarts.len(), 1, "{restarts:?}");
        assert_eq!((restarts[0]["playlistId"].as_str(), restarts[0]["count"].as_u64()), (Some("PLa"), Some(2)));
    }

    #[test]
    fn the_slate_between_two_videos_does_not_hide_a_list_ending() {
        let mut ctl = ring_ctl("ring-event-slate");
        on_air(&mut ctl, 1, 90.0);
        ctl.periodic();

        ctl.seams.clear();
        ctl.seams.push(Seam { offset: BASE, index: 2, source: Source::Slate, start_pos: 0.0 });
        ctl.periodic();
        on_air(&mut ctl, 2, 0.0);
        ctl.periodic();

        assert_eq!(event_kinds(&ctl, "playlist-advance").len(), 1);
    }

    #[test]
    fn nothing_is_logged_for_a_view_still_on_seams_from_before_a_rebuilt_ring() {
        let mut ctl = ring_ctl("ring-event-settling");
        on_air(&mut ctl, 1, 90.0);
        ctl.periodic();
        ctl.ring_settled_at = BASE + ticks(5.0);

        on_air(&mut ctl, 3, 90.0);
        ctl.periodic();

        assert!(event_kinds(&ctl, "playlist-advance").is_empty());
    }

    #[test]
    fn the_saved_list_follows_the_list_on_air() {
        let mut ctl = ring_ctl("ring-saved");
        on_air(&mut ctl, 1, 90.0);
        ctl.periodic();

        on_air(&mut ctl, 2, 0.0);
        ctl.periodic();

        let text = std::fs::read_to_string(ctl.logs.dir.join("playlist.json")).unwrap();
        let saved = saved_playlist(&text, "PLb").expect("playlist.json does not hold the list on air");
        assert_eq!(saved.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["p", "q", "r"]);
    }

    #[test]
    fn a_later_list_does_not_take_over_the_saved_list() {
        let ctl = ring_ctl("ring-saved-first");

        let text = std::fs::read_to_string(ctl.logs.dir.join("playlist.json")).unwrap();

        assert!(saved_playlist(&text, "PLa").is_some());
    }

    #[test]
    fn a_fetch_replacing_a_saved_list_leaves_the_other_list_in_the_ring() {
        let mut ctl = ring_ctl("ring-refresh");
        ctl.from_saved = true;
        on_air(&mut ctl, 1, 42.0);

        ctl.on_playlist("PLa".into(), entries(&["a", "new", "b"]));

        assert_eq!(ring(&ctl), ["a", "new", "b", "p", "q", "r"]);
        assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("b".to_string(), 42.0)));
    }

    #[test]
    fn a_fetch_matching_a_saved_list_moves_nothing() {
        let mut ctl = ring_ctl("ring-refresh-same");
        ctl.from_saved = true;
        on_air(&mut ctl, 1, 42.0);

        ctl.on_playlist("PLa".into(), entries(&["a", "b"]));

        assert_eq!(ctl.control_seq, 0);
        assert!(!ctl.from_saved);
    }

    #[test]
    fn events_number_videos_within_their_list() {
        let mut ctl = ring_ctl("ring-event-index");

        ctl.fail(3, 10.0, "stall", json!({}));

        assert_eq!(event_kinds(&ctl, "retry")[0]["index"], 1);
    }

    #[test]
    fn a_list_going_round_because_the_next_would_not_load_is_critical() {
        let mut ctl = list_ctl("ring-missing-round", &["PLa", "PLb"], "PLa", &["a", "b"]);
        ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
        ctl.target = None;
        on_air(&mut ctl, 1, 90.0);
        ctl.periodic();

        on_air(&mut ctl, 0, 0.0);
        ctl.periodic();

        let restart = &event_kinds(&ctl, "playlist-restart")[0];
        assert_eq!(restart["level"], "critical");
        assert_eq!(restart["missing"], json!(["PLb"]));
    }

    #[test]
    fn a_list_moving_on_past_one_that_would_not_load_is_critical() {
        let mut ctl = list_ctl("ring-missing-advance", &["PLa", "PLb", "PLc"], "PLa", &["a"]);
        ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
        ctl.on_extra_list("PLc".into(), entries(&["x"]));
        ctl.target = None;
        on_air(&mut ctl, 0, 90.0);
        ctl.periodic();

        on_air(&mut ctl, 1, 0.0);
        ctl.periodic();

        let advance = &event_kinds(&ctl, "playlist-advance")[0];
        assert_eq!(advance["level"], "critical");
        assert_eq!(advance["missing"], json!(["PLb"]));
    }

    #[test]
    fn a_list_ending_with_every_list_loaded_names_none_as_missing() {
        let mut ctl = ring_ctl("ring-missing-none");
        on_air(&mut ctl, 1, 90.0);
        ctl.periodic();

        on_air(&mut ctl, 2, 0.0);
        ctl.periodic();

        let advance = &event_kinds(&ctl, "playlist-advance")[0];
        assert_eq!(advance["level"], "info");
        assert_eq!(advance["missing"], Value::Null);
    }

    #[test]
    fn a_jump_away_while_a_list_would_not_load_is_no_alert() {
        let mut ctl = list_ctl("ring-missing-jump", &["PLa", "PLb", "PLc"], "PLa", &["a", "b"]);
        ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
        ctl.on_extra_list("PLc".into(), entries(&["x"]));
        ctl.target = None;
        on_air(&mut ctl, 0, 90.0);
        ctl.periodic();

        on_air(&mut ctl, 2, 0.0);
        ctl.periodic();

        assert_eq!(event_kinds(&ctl, "playlist-advance")[0]["level"], "info");
    }

    #[test]
    fn status_numbers_a_download_within_its_list() {
        let mut ctl = ring_ctl("ring-status-download");
        ctl.downloading = Some((3, 10.0, Arc::new(AtomicBool::new(false))));

        assert_eq!(ctl.status()["downloading"]["index"], 1);
    }

    #[test]
    fn download_progress_keeps_speed_time_left_and_part_for_the_download_running() {
        let mut ctl = test_ctl("dl-progress", &["a", "b"]);
        ctl.downloading = Some((1, 0.0, Arc::new(AtomicBool::new(false))));

        ctl.handle(Msg::DlProgress { index: 1, percent: 40.0, speed_bps: Some(1e6), eta_s: Some(60), part: 1, parts: 2 });

        assert_eq!(ctl.downloading.as_ref().map(|d| d.1), Some(40.0));
        assert_eq!(ctl.dl_track.progress.and_then(|p| p.speed_bps), Some(1e6));
        assert_eq!(ctl.dl_track.progress.and_then(|p| p.eta_s), Some(60));
        assert_eq!((ctl.dl_track.part, ctl.dl_track.parts), (1, 2));
    }

    /// Today's rows of the daily CSV `base`.
    fn csv_rows(ctl: &Ctl, base: &str) -> Vec<String> {
        let file = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with(&format!("{base}-")));
        file.map_or(String::new(), |f| std::fs::read_to_string(f.path()).unwrap()).lines().map(String::from).collect()
    }

    fn hd_info() -> cache_info::FileInfo {
        cache_info::FileInfo { width: Some(1920), height: Some(1080), fps: Some(30.0), vcodec: Some("h264".into()), acodec: Some("aac".into()) }
    }

    #[test]
    fn a_finished_download_records_its_format_client_and_resolution() {
        let mut ctl = test_ctl("dl-record", &["a", "b"]);

        ctl.handle(Msg::Downloaded { index: 1, id: "b".into(), ok: true, cancelled: false, bytes: 100, ms: 10, reason: String::new(), client: "mweb".into(), used_token: false, format: "137+140".into(), info: Some(hd_info()) });

        let r = ctl.records.get("b").expect("the download left no record");
        assert_eq!((r.format.as_deref(), r.client.as_deref(), r.info.as_ref().and_then(|i| i.height)), (Some("137+140"), Some("mweb"), Some(1080)));
        assert!(r.finished_at.is_some(), "no finish time");
        let row = csv_rows(&ctl, "downloads").pop().unwrap();
        assert!(row.ends_with(",done,0,100,10,,mweb,137+140,1920x1080"), "{row}");
        assert!(cache_info::Records::load(ctl.args.paths.data.join("cache.json")).get("b").is_some(), "the record was not saved");
    }

    #[test]
    fn a_failed_download_writes_empty_format_and_resolution_cells() {
        let mut ctl = test_ctl("dl-record-failed", &["a", "b"]);

        ctl.handle(Msg::Downloaded { index: 1, id: "b".into(), ok: false, cancelled: false, bytes: 0, ms: 10, reason: "ERROR: x".into(), client: "mweb".into(), used_token: false, format: "137+140".into(), info: None });

        let row = csv_rows(&ctl, "downloads").pop().unwrap();
        assert!(row.ends_with(",ERROR: x,mweb,,"), "{row}");
        assert_eq!(ctl.records.get("b"), None);
    }

    #[test]
    fn a_probe_of_an_adopted_file_fills_in_its_record() {
        let mut ctl = test_ctl("probe-adopted", &["a"]);
        ctl.kept.insert("zz".into(), 5);

        ctl.handle(Msg::Probed { id: "zz".into(), info: Some(hd_info()) });

        let r = ctl.records.get("zz").expect("the probe left no record");
        assert_eq!((r.info.as_ref().and_then(|i| i.height), r.client.as_deref()), (Some(1080), None));
    }

    /// Four 10 MiB videos on disk, each with a small file in the cache folder, a 25 MB budget, on air at `view`.
    fn full_cache_ctl(name: &str, view: usize) -> TestCtl {
        let mut ctl = test_ctl(name, &["a", "b", "c", "d"]);
        ctl.settings.cache_budget_mb = 25;
        std::fs::create_dir_all(&ctl.cache).unwrap();
        for i in 0..4 {
            std::fs::write(ctl.file_of(i), [0u8; 8]).unwrap();
            let v = &mut ctl.videos[i];
            (v.on_disk, v.disk_bytes, v.bytes) = (true, 10 * 1_048_576, Some(10 * 1_048_576));
        }
        on_air(&mut ctl, view, 0.0);
        ctl
    }

    fn deletion_of<'a>(ctl: &'a Ctl, id: &str) -> &'a Deletion {
        ctl.deletions.iter().find(|d| d.id == id).unwrap_or_else(|| panic!("no deletion of {id}"))
    }

    #[test]
    fn a_played_video_is_deleted_as_played() {
        let mut ctl = full_cache_ctl("del-played", 1);

        ctl.cache_work();

        assert_eq!(deletion_of(&ctl, "a").reason, "played");
        let row = csv_rows(&ctl, "deletes").into_iter().find(|r| r.contains(",a,")).unwrap();
        assert!(row.ends_with(",played"), "{row}");
    }

    #[test]
    fn a_file_outside_the_look_ahead_that_did_not_air_is_deleted_as_outside_the_look_ahead() {
        let mut ctl = full_cache_ctl("del-outside", 1);

        ctl.cache_work();

        let d = deletion_of(&ctl, "d");
        assert_eq!((d.reason, d.bytes, d.title.as_str()), ("outside-look-ahead", 10 * 1_048_576, "d"));
    }

    #[test]
    fn a_cached_file_past_a_video_whose_size_is_unknown_is_not_deleted() {
        // b's size lookup has not answered yet; c and d fit the budget behind it.
        let mut ctl = test_ctl("keep-past-unknown", &["a", "b", "c", "d", "e"]);
        ctl.settings.cache_budget_mb = 45;
        std::fs::create_dir_all(&ctl.cache).unwrap();
        for i in [0, 2, 3] {
            std::fs::write(ctl.file_of(i), [0u8; 8]).unwrap();
            (ctl.videos[i].on_disk, ctl.videos[i].disk_bytes) = (true, MB10);
        }
        on_air(&mut ctl, 0, 0.0);

        ctl.cache_work();

        assert!(ctl.file_of(2).exists() && ctl.file_of(3).exists());
        assert!(ctl.deletions.is_empty(), "{:?}", ctl.deletions.iter().map(|d| (&d.id, d.reason)).collect::<Vec<_>>());
    }

    #[test]
    fn a_video_youtube_gives_no_size_for_is_not_downloaded_when_its_estimate_does_not_fit() {
        // a, b and c (10 MiB for 100 s each) fill 30 of the 35 MB budget; d's lookup gave no size, as for HLS.
        let mut ctl = test_ctl("estimate-no-room", &["a", "b", "c", "d", "e"]);
        ctl.settings.cache_budget_mb = 35;
        std::fs::create_dir_all(&ctl.cache).unwrap();
        for i in [0, 1, 2] {
            std::fs::write(ctl.file_of(i), [0u8; 8]).unwrap();
            (ctl.videos[i].on_disk, ctl.videos[i].disk_bytes) = (true, MB10);
        }
        ctl.videos[3].looked_up = true;
        on_air(&mut ctl, 0, 0.0);

        ctl.cache_work();

        assert_eq!(ctl.downloading.as_ref().map(|d| d.0), None);
        assert_eq!(states(&ctl.cache_report())[3], ("d".to_string(), "waiting-for-room".to_string()));
    }

    #[test]
    fn a_resume_from_a_cached_file_keeps_the_files_ahead_of_it_while_the_slate_airs() {
        // The cold-start slate (index 0) is still on air; e resumes from its file, f and g are cached behind it.
        let mut ctl = test_ctl("resume-keeps-ahead", &["a", "b", "c", "d", "e", "f", "g"]);
        ctl.settings.cache_budget_mb = 45;
        std::fs::create_dir_all(&ctl.cache).unwrap();
        for i in [4, 5, 6] {
            std::fs::write(ctl.file_of(i), [0u8; 8]).unwrap();
            let v = &mut ctl.videos[i];
            (v.on_disk, v.disk_bytes, v.bytes) = (true, MB10, Some(MB10));
        }
        let resumed_at = BASE + ticks(20.0);
        ctl.seams = vec![Seam { offset: BASE, index: 0, source: Source::Slate, start_pos: 0.0 }, Seam { offset: resumed_at, index: 4, source: Source::File, start_pos: 30.0 }];
        ctl.live = Some(Feeder { seq: 1, child: Arc::new(Mutex::new(exited_child())), index: 4, source: Source::File, start_pos: 30.0, offset: resumed_at, started: Instant::now(), filler: false, expire: None });

        ctl.cache_work();

        assert!(ctl.file_of(5).exists() && ctl.file_of(6).exists());
        assert!(ctl.deletions.is_empty(), "{:?}", ctl.deletions.iter().map(|d| (&d.id, d.reason)).collect::<Vec<_>>());
        assert_eq!(ctl.window().first(), Some(&4));
    }

    #[test]
    fn a_file_a_switch_drops_is_deleted_as_no_longer_in_a_playlist() {
        let mut ctl = test_ctl("del-switch", &[]);
        ctl.settings.playlist_id = "PLa".into();
        save_playlist(&ctl, "PLa", &["a", "b", "c"]);
        ctl.on_playlist("PLa".into(), Err("bot check".into()));
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::write(ctl.cache.join("b.mp4"), [0u8; 8]).unwrap();
        (ctl.videos[1].on_disk, ctl.videos[1].disk_bytes) = (true, 8);

        ctl.on_playlist("PLa".into(), entries(&["a", "x", "c"]));

        assert!(!ctl.cache.join("b.mp4").exists());
        assert_eq!((deletion_of(&ctl, "b").reason, deletion_of(&ctl, "b").bytes), ("not-in-playlist", 8));
    }

    #[test]
    fn an_unclaimed_kept_file_is_deleted_as_no_longer_in_a_playlist() {
        let mut ctl = test_ctl("del-kept", &[]);
        write_config(&ctl, &["PLa"]);
        (ctl.settings.playlist_id, ctl.settings.playlist_ids) = ("PLa".into(), vec!["PLa".into()]);
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::write(ctl.cache.join("zz.mp4"), [0u8; 8]).unwrap();
        ctl.kept.insert("zz".into(), 8);

        ctl.on_playlist("PLa".into(), entries(&["a"]));

        assert!(!ctl.cache.join("zz.mp4").exists());
        assert_eq!((deletion_of(&ctl, "zz").reason, deletion_of(&ctl, "zz").bytes), ("not-in-playlist", 8));
    }

    #[test]
    fn a_file_that_fails_before_its_first_frame_is_deleted_as_unreadable() {
        let mut ctl = test_ctl("del-unreadable", &["a", "b"]);
        std::fs::create_dir_all(&ctl.cache).unwrap();
        std::fs::write(ctl.cache.join("b.mp4"), [0u8; 64]).unwrap();
        (ctl.videos[1].on_disk, ctl.videos[1].disk_bytes) = (true, 64);
        ctl.feeder_seq = 7;
        ctl.live = Some(Feeder { seq: 7, child: Arc::new(Mutex::new(exited_child())), index: 1, source: Source::File, start_pos: 30.0, offset: BASE, started: Instant::now(), filler: false, expire: None });

        ctl.on_feeder_exit(7, Some(1), 0);

        assert_eq!((deletion_of(&ctl, "b").reason, deletion_of(&ctl, "b").bytes), ("unreadable", 64));
    }

    #[test]
    fn only_the_last_20_deletions_are_kept_newest_first() {
        let mut ctl = test_ctl("del-cap", &["a"]);

        for n in 0..25 {
            ctl.note_deletion(&format!("v{n}"), "t", 1, String::new(), "played");
        }

        assert_eq!(ctl.deletions.len(), 20);
        assert_eq!(ctl.deletions[0].id, "v24");
        assert_eq!(csv_rows(&ctl, "deletes").len(), 25, "the CSV keeps every deletion");
    }

    const MB10: u64 = 10 * 1_048_576;

    /// Seven 10 MiB videos and a 45 MB budget, on air at 0 from its file: b cached, c downloading at
    /// 40 %, d failed, e not on disk yet and f past the budget.
    fn look_ahead_ctl(name: &str) -> TestCtl {
        let mut ctl = test_ctl(name, &["a", "b", "c", "d", "e", "f", "g"]);
        ctl.settings.cache_budget_mb = 45;
        for v in &mut ctl.ctl.videos {
            v.bytes = Some(MB10);
        }
        for i in [0, 1] {
            (ctl.videos[i].on_disk, ctl.videos[i].disk_bytes) = (true, MB10);
        }
        ctl.downloading = Some((2, 40.0, Arc::new(AtomicBool::new(false))));
        ctl.dl_track.progress = Some(ytdlp::Progress { percent: 40.0, speed_bps: Some(1e6), eta_s: Some(60) });
        (ctl.videos[3].dl_failed, ctl.videos[3].dl_retry_at) = (true, Some(Instant::now() + Duration::from_secs(120)));
        ctl.records.set("b", cache_info::Record { info: Some(hd_info()), format: Some("137+140".into()), client: Some("mweb".into()), finished_at: Some("2026-11-28T09:14:02.000Z".into()) });
        on_air(&mut ctl, 0, 0.0);
        ctl
    }

    fn states(report: &Value) -> Vec<(String, String)> {
        report["videos"].as_array().unwrap().iter().map(|v| (v["id"].as_str().unwrap().to_string(), v["state"].as_str().unwrap().to_string())).collect()
    }

    #[test]
    fn cache_report_lists_the_look_ahead_with_each_videos_state() {
        let ctl = look_ahead_ctl("report-rows");

        let report = ctl.cache_report();

        let want = [("a", "on-air"), ("b", "cached"), ("c", "downloading"), ("d", "failed"), ("e", "queued"), ("f", "waiting-for-room")];
        assert_eq!(states(&report), want.map(|(i, s)| (i.to_string(), s.to_string())));
        let rows = report["videos"].as_array().unwrap();
        assert_eq!((rows[0]["source"].as_str(), rows[2]["download"]["percent"].as_f64(), rows[2]["download"]["speedBps"].as_f64()), (Some("file"), Some(40.0), Some(1e6)));
        assert!(rows[3]["retryAt"].is_string() && rows[5]["roomAt"].is_string(), "{report}");
        assert_eq!((rows[1]["file"]["height"].as_u64(), rows[1]["file"]["client"].as_str(), rows[1]["file"]["format"].as_str()), (Some(1080), Some("mweb"), Some("137+140")));
        assert_eq!((report["cacheBytes"].as_u64(), report["budgetBytes"].as_u64()), (Some(0), Some(45 * 1_048_576)));
    }

    #[test]
    fn cache_report_names_the_next_download_and_when() {
        let downloading = look_ahead_ctl("report-next-downloading");
        let mut idle = look_ahead_ctl("report-next-now");
        idle.downloading = None;
        let mut paused = look_ahead_ctl("report-next-paused");
        paused.downloading = None;
        (paused.breaker.open, paused.breaker.retry_at) = (true, paused.now_s() + 600.0);
        let mut done = test_ctl("report-next-nothing", &["a", "b", "c"]);
        done.settings.cache_budget_mb = 1000;
        for v in &mut done.ctl.videos {
            (v.on_disk, v.disk_bytes, v.bytes) = (true, MB10, Some(MB10));
        }
        on_air(&mut done, 0, 0.0);

        let next = |ctl: &Ctl| ctl.cache_report()["next"].clone();

        assert_eq!((next(&downloading)["when"].as_str(), next(&downloading)["id"].as_str()), (Some("downloading"), Some("c")));
        assert_eq!((next(&idle)["when"].as_str(), next(&idle)["id"].as_str()), (Some("now"), Some("c")));
        assert_eq!(next(&paused)["when"].as_str(), Some("youtube-paused"));
        // The breaker's retry time, 10 min from now; ISO strings of one shape sort as times do.
        let at = next(&paused)["at"].as_str().unwrap().to_string();
        assert!(at > iso(unix_ms() + 590_000) && at < iso(unix_ms() + 610_000), "{at}");
        assert_eq!(next(&done)["when"].as_str(), Some("nothing"));
    }

    #[test]
    fn cache_report_says_retry_when_only_failed_videos_are_left_to_fetch() {
        let mut ctl = test_ctl("report-next-retry", &["a", "b", "c", "d"]);
        ctl.settings.cache_budget_mb = 1000;
        for v in &mut ctl.ctl.videos {
            (v.on_disk, v.disk_bytes, v.bytes) = (true, MB10, Some(MB10));
        }
        (ctl.videos[2].on_disk, ctl.videos[2].dl_failed, ctl.videos[2].dl_retry_at) = (false, true, Some(Instant::now() + Duration::from_secs(120)));
        on_air(&mut ctl, 0, 0.0);

        let report = ctl.cache_report();

        assert_eq!((report["next"]["when"].as_str(), report["next"]["id"].as_str()), (Some("retry"), Some("c")));
        assert_eq!(report["next"]["at"], report["videos"][2]["retryAt"]);
    }

    #[test]
    fn cache_report_names_no_video_for_a_download_past_a_ring_that_shrank() {
        // A reload dropped the list whose video downloads; the job ends a moment later.
        let mut ctl = look_ahead_ctl("report-shrunk");
        ctl.downloading = Some((6, 10.0, Arc::new(AtomicBool::new(true))));
        ctl.videos.truncate(3);

        let report = ctl.cache_report();

        assert_eq!((report["next"]["when"].as_str(), report["next"]["id"].clone()), (Some("downloading"), Value::Null));
    }

    #[test]
    fn cache_report_names_the_failed_video_while_youtube_is_paused() {
        let mut ctl = test_ctl("report-paused-failed", &["a", "b", "c", "d"]);
        ctl.settings.cache_budget_mb = 1000;
        for v in &mut ctl.ctl.videos {
            (v.on_disk, v.disk_bytes, v.bytes) = (true, MB10, Some(MB10));
        }
        (ctl.videos[2].on_disk, ctl.videos[2].dl_failed, ctl.videos[2].dl_retry_at) = (false, true, Some(Instant::now() + Duration::from_secs(120)));
        (ctl.breaker.open, ctl.breaker.retry_at) = (true, ctl.now_s() + 600.0);
        on_air(&mut ctl, 0, 0.0);

        let report = ctl.cache_report();

        assert_eq!((report["next"]["when"].as_str(), report["next"]["id"].as_str()), (Some("youtube-paused"), Some("c")));
    }

    #[test]
    fn cache_report_lists_the_files_kept_past_a_size_still_to_look_up_and_looks_it_up_next() {
        let mut ctl = test_ctl("report-past-unknown", &["a", "b", "c", "d", "e"]);
        ctl.settings.cache_budget_mb = 45;
        for i in [0, 2, 3] {
            (ctl.videos[i].on_disk, ctl.videos[i].disk_bytes) = (true, MB10);
        }
        on_air(&mut ctl, 0, 0.0);

        let report = ctl.cache_report();

        let want = [("a", "on-air"), ("b", "size-unknown"), ("c", "cached"), ("d", "cached")];
        assert_eq!(states(&report), want.map(|(i, s)| (i.to_string(), s.to_string())));
        assert_eq!((report["next"]["when"].as_str(), report["next"]["id"].as_str()), (Some("now"), Some("b")));
    }

    #[test]
    fn cache_report_shows_a_video_downloading_past_the_budget_as_downloading() {
        // The video on air from its URL is fetched first, whether it fits or not.
        let mut ctl = look_ahead_ctl("report-downloading-no-room");
        ctl.downloading = Some((5, 10.0, Arc::new(AtomicBool::new(false))));

        let report = ctl.cache_report();

        assert_eq!(states(&report)[5], ("f".to_string(), "downloading".to_string()));
    }

    #[test]
    fn the_cache_report_is_refreshed_while_no_encoder_runs() {
        let mut ctl = look_ahead_ctl("report-no-encoder");
        ctl.last_scan = Instant::now() - Duration::from_secs(2);

        ctl.tick();

        assert_eq!(ctl.cache_snapshot.lock().unwrap()["videos"].as_array().map(Vec::len), Some(6));
    }

    #[test]
    fn cache_report_of_an_empty_ring_has_no_rows() {
        let ctl = test_ctl("report-empty", &[]);

        let report = ctl.cache_report();

        assert_eq!(report["videos"], json!([]));
        assert_eq!(report["next"]["when"], "nothing");
    }

    #[test]
    fn cache_report_round_trips_through_the_common_types() {
        let mut full = look_ahead_ctl("report-round-trip");
        full.note_deletion("z", "Zed", 5, String::new(), "played");
        let empty = test_ctl("report-round-trip-empty", &[]);

        for ctl in [&full, &empty] {
            let report = ctl.cache_report();

            assert_eq!(through_common::<streamloop_common::api::CacheReport>(&report), report);
        }
    }

    /// What the control process would send back after reading `v` through the shared types.
    fn through_common<T: serde::de::DeserializeOwned + serde::Serialize>(v: &Value) -> Value {
        serde_json::to_value(serde_json::from_value::<T>(v.clone()).unwrap()).unwrap()
    }

    #[test]
    fn status_round_trips_through_the_common_types() {
        let mut on_list = ring_ctl("api-status-list");
        on_air(&mut on_list, 3, 12.0);
        on_list.downloading = Some((3, 10.0, Arc::new(AtomicBool::new(false))));
        let empty = test_ctl("api-status-empty", &[]);

        for ctl in [&on_list, &empty] {
            let status = ctl.status();

            assert_eq!(through_common::<streamloop_common::api::SupervisorStatus>(&status), status);
        }
    }

    #[test]
    fn status_names_the_token_server_and_it_round_trips_through_the_common_types() {
        // Arrange
        let ctl = test_ctl("api-status-token", &["a"]);
        ctl.token.lock().unwrap().server = Some("streamloop-pot 0.1.0".into());
        // Act
        let status = ctl.status();
        // Assert
        assert_eq!(status["tokenServer"]["server"], "streamloop-pot 0.1.0");
        assert_eq!(through_common::<streamloop_common::api::SupervisorStatus>(&status), status);
    }

    #[test]
    fn status_round_trips_through_the_common_types_with_an_encoder_running() {
        let mut ctl = ring_ctl("api-status-encoder");
        on_air(&mut ctl, 3, 12.0);
        ctl.enc.child = Some(running_child());
        ctl.enc.speed = Some(1.01);

        let status = ctl.status();

        ctl.enc.child.take().unwrap().kill().unwrap();
        assert_eq!(through_common::<streamloop_common::api::SupervisorStatus>(&status), status);
    }

    #[test]
    fn control_replies_round_trip_through_the_common_types() {
        let mut ctl = test_ctl("api-control", &["a", "b", "c"]);
        ctl.waiting_for_key = false;

        let jump = send_control(&mut ctl, "jump", Some(2), None).unwrap();
        let restart_encoder = send_control(&mut ctl, "restart-encoder", None, None).unwrap();

        assert_eq!(through_common::<streamloop_common::api::ControlReply>(&jump), jump);
        assert_eq!(restart_encoder, json!({"accepted": true, "alreadyRestarting": true}));
        assert_eq!(through_common::<streamloop_common::api::ControlReply>(&restart_encoder), restart_encoder);
    }

    #[test]
    fn reload_reply_round_trips_through_the_common_types() {
        let mut ctl = reload_ctl("api-reload", "PLa");

        let reply = ctl.reload(None, None, None).unwrap();

        assert!(reply["streamKeyProblem"].is_string(), "the fixture has no key: {reply}");
        assert_eq!(through_common::<streamloop_common::api::ReloadReply>(&reply), reply);
    }

    #[test]
    fn placeholder_status_reports_the_exe_version_and_starting() {
        let status = placeholder_status();

        assert_eq!(status["version"], streamloop_common::version::VERSION);
        assert_eq!(status["state"], "starting");
        assert_eq!(status["encoder"]["alive"], false);
    }

    #[test]
    fn status_reports_the_exe_version() {
        let ctl = test_ctl("api-version", &["a"]);

        assert_eq!(ctl.status()["version"], streamloop_common::version::VERSION);
    }

    #[test]
    fn encoder_uptime_counts_from_the_encoder_start() {
        let mut ctl = test_ctl("api-uptime", &["a"]);
        ctl.enc.child = Some(running_child());
        ctl.enc.started = Instant::now() - Duration::from_secs(90);

        let status = ctl.status();

        ctl.enc.child.take().unwrap().kill().unwrap();
        assert_eq!(status["encoder"]["uptimeS"], json!(90));
    }

    #[test]
    fn encoder_uptime_is_null_without_an_encoder() {
        let mut ctl = test_ctl("api-no-uptime", &["a"]);
        ctl.enc.started = Instant::now() - Duration::from_secs(90);

        assert_eq!(ctl.status()["encoder"]["uptimeS"], Value::Null);
    }

    #[test]
    fn check_names_the_first_missing_install_file() {
        let (_dir, args) = startup_args("check-missing", &json!({"playlists": [{"id": "P"}], "supervisor": {"encoder": "libx264"}}));

        let r = self_check(&args);

        let e = r.unwrap_err();
        assert!(e.contains("ffmpeg.exe") && e.ends_with("is missing"), "{e}");
    }

    #[test]
    fn check_refuses_a_config_the_supervisor_would_refuse() {
        let (_dir, args) = startup_args("check-refused", &json!({"playlists": [{"id": "P"}], "supervisor": {"encoder": "no-such-encoder"}}));
        let reason = read_settings(&args).err().unwrap();

        let r = self_check(&args);

        assert_eq!(r.unwrap_err(), reason);
    }

    /// An install root in a fresh temp folder with the tools the check requires, plus `extra`.
    fn check_root(name: &str, extra: &[&str]) -> Paths {
        let root = std::env::temp_dir().join(format!("sl-check-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tools = ["ffmpeg/ffmpeg.exe", "yt-dlp/yt-dlp.exe", "yt-dlp/deno.exe", "yt-dlp/plugins/bgutil-ytdlp-pot-provider.zip", "supervisor/slate.mp4"];
        for f in tools.iter().chain(extra) {
            let p = f.split('/').fold(root.clone(), |p, part| p.join(part));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        Paths::new(&root)
    }

    #[test]
    fn check_runs_the_rust_token_server_on_its_own_port_without_node() {
        // Arrange
        let p = check_root("rust", &["supervisor/streamloop-pot.exe"]);
        // Act
        let (exe, args) = check_install(&p).unwrap();
        // Assert
        let _ = std::fs::remove_dir_all(&p.root);
        assert_eq!(exe, p.token_server);
        assert!(args.windows(2).any(|w| *w == ["--port", "4418"]), "{args:?}");
    }

    #[test]
    fn check_falls_back_to_the_typescript_token_server_without_the_exe() {
        // Arrange
        let p = check_root("ts", &["node/node.exe", "pot/build/main.js"]);
        // Act
        let (exe, args) = check_install(&p).unwrap();
        // Assert
        let _ = std::fs::remove_dir_all(&p.root);
        assert_eq!(exe, p.root.join("node").join("node.exe"));
        assert!(args.windows(2).any(|w| *w == ["-p", "4418"]), "{args:?}");
    }

    #[test]
    fn check_names_the_token_server_exe_when_no_token_server_is_installed() {
        // Arrange: node\ alone runs nothing
        let p = check_root("none", &["node/node.exe"]);
        // Act
        let r = check_install(&p);
        // Assert
        let _ = std::fs::remove_dir_all(&p.root);
        assert_eq!(r.unwrap_err(), format!("{} is missing", p.token_server.display()));
    }

    #[test]
    fn check_still_requires_every_tool_beside_a_token_server() {
        // Arrange
        let p = check_root("tools", &["supervisor/streamloop-pot.exe"]);
        std::fs::remove_file(&p.deno).unwrap();
        // Act
        let r = check_install(&p);
        // Assert
        let _ = std::fs::remove_dir_all(&p.root);
        assert_eq!(r.unwrap_err(), format!("{} is missing", p.deno.display()));
    }

    #[test]
    fn check_fails_when_the_token_server_exited_even_if_something_answered() {
        let r = token_verdict(true, Some("exit code: 1".into()));

        assert_eq!(r.unwrap_err(), "the token server exited (exit code: 1)");
    }

    #[test]
    fn check_names_a_token_server_that_exited_before_answering() {
        assert!(token_verdict(false, Some("exit code: 1".into())).unwrap_err().contains("exited"));
    }

    #[test]
    fn check_passes_only_on_an_answer_from_a_running_token_server() {
        assert!(token_verdict(true, None).is_ok());
        assert_eq!(token_verdict(false, None).unwrap_err(), "the token server did not answer");
    }

    /// A clock that moves only when the wait sleeps, and the pings it was asked for, by second.
    fn token_wait(answer_at_s: Option<u64>, exit_at_s: Option<u64>) -> ((bool, Option<String>), Vec<u64>) {
        let now = std::cell::Cell::new(Duration::ZERO);
        let pings = std::cell::RefCell::new(Vec::new());
        let r = wait_for_token_server(
            || now.get(),
            || exit_at_s.filter(|&s| now.get().as_secs() >= s).map(|_| "exit code: 1".to_string()),
            || {
                pings.borrow_mut().push(now.get().as_secs());
                answer_at_s.is_some_and(|s| now.get().as_secs() >= s)
            },
            |d| now.set(now.get() + d),
        );
        (r, pings.into_inner())
    }

    #[test]
    fn check_waits_for_a_slow_token_server_as_the_watchdog_does() {
        let ((answered, exited), pings) = token_wait(Some(12), None);

        assert!(answered && exited.is_none());
        assert_eq!(pings.last(), Some(&12));
    }

    #[test]
    fn check_pings_every_second_for_15_s_from_the_spawn_before_it_gives_up() {
        let ((answered, exited), pings) = token_wait(None, None);

        assert!(!answered && exited.is_none());
        assert_eq!(pings, (0..=15).collect::<Vec<u64>>());
    }

    #[test]
    fn check_stops_waiting_when_the_token_server_exits() {
        let ((answered, exited), pings) = token_wait(None, Some(5));

        assert!(!answered);
        assert_eq!(exited.as_deref(), Some("exit code: 1"));
        assert_eq!(pings, (0..5).collect::<Vec<u64>>());
    }
}
