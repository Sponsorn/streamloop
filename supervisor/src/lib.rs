//! The supervisor, one mode of streamloop.exe (from spike 5, Notion: "Spike 5: supervisor (Rust)"). The control loop owns all state;
//! the API, downloader, resolves, pumps and encoder progress reach it over one channel.

mod api;
mod cache_info;
mod check;
mod cli;
pub use cli::{Args, Dev, PORT, TOKEN_PORT};
mod config;
mod ctl;
mod downloader;
mod launch;
pub use launch::retry_without_breakaway;
mod logs;
mod media;
mod overlay;
mod procs;
mod rules;
mod spare;
mod token;
pub use token::TokenState;
mod watchdog;
mod ytdlp;

use check::self_check;
use cli::{parse_args, read_settings};
use config::Settings;
use ctl::Ctl;
use downloader::{adopt_cache, downloader, Job};
use logs::Logs;
use media::{Queue, Shared};
use token::token_watchdog;
use streamloop_common::time::{iso, iso_now, unix_ms};
use rules::ticks;
use serde_json::{json, Value};
use std::io::Write;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use watchdog::Detect;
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


/// Does `addr` (host:port) resolve and take a TCP connection? Blocks, so it runs off the control loop.
fn ingest_answers(addr: &str) -> bool {
    use std::net::ToSocketAddrs;
    let first = addr.to_socket_addrs().ok().and_then(|mut a| a.next());
    first.is_some_and(|a| std::net::TcpStream::connect_timeout(&a, INGEST_CONNECT_TIMEOUT).is_ok())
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
    use crate::cli::startup_args;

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
    fn placeholder_status_reports_the_exe_version_and_starting() {
        let status = placeholder_status();

        assert_eq!(status["version"], streamloop_common::version::VERSION);
        assert_eq!(status["state"], "starting");
        assert_eq!(status["encoder"]["alive"], false);
    }

}
