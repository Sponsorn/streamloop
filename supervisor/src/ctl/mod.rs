//! The control loop: one `Ctl` owns the supervisor's state, and every thread reaches it through `Msg`.

use crate::api;
use crate::cache_info;
use crate::cli::Args;
use crate::config::{self, Settings};
use crate::downloader::Job;
use crate::logs::Logs;
use crate::media::{self, Shared};
use crate::rules::{self, secs, ticks, Seam, Source, Span, BASE};
use crate::spare::Spare;
use crate::token::TokenState;
use crate::ytdlp::{self, Entry, Resolved, Ytdlp};
use crate::Msg;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use streamloop_common::time::unix_ms;

mod cache;
mod control;
mod encoder;
mod feeders;
mod reload;
mod ring;
mod status;
mod tick;
mod youtube;

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

pub(crate) struct Video {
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

pub(crate) struct Ctl {
    snapshot: api::Snapshot,
    /// What GET /cache answers, refreshed with the cache scan.
    pub(crate) cache_snapshot: api::Snapshot,
    pub(crate) args: Args,
    /// What runs: a reload changes the live fields; ingest, key and encoder wait for a restart.
    pub(crate) settings: Settings,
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
    pub(crate) logs: Logs,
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
    pub(crate) kept: HashMap<String, u64>,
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

impl Ctl {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(args: Args, settings: Settings, logs: Logs, tx: Sender<Msg>, shared: Arc<Shared>, yt: Arc<Ytdlp>, cache: PathBuf, jobs_tx: Sender<Job>, token: Arc<Mutex<TokenState>>, snapshot: api::Snapshot) -> Ctl {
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


    fn now_s(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }






}

#[cfg(test)]
mod tests;
