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
use streamloop_common::time::iso_now;
use rules::ticks;
use serde_json::{json, Value};
use std::io::Write;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use watchdog::Detect;
use ytdlp::{Entry, Resolved, Ytdlp};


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
