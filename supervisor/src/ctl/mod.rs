//! The control loop: one `Ctl` owns the supervisor's state, and every thread reaches it through `Msg`.

use crate::api;
use crate::cache_info;
use crate::cli::{read_settings, watchdog_cfg, Args};
use crate::config::{self, Settings};
use crate::downloader::Job;
use crate::logs::Logs;
use crate::media::{self, Input, Live, Shared};
use crate::rules::{self, secs, ticks, Ladder, Seam, Source, Span, BASE, FRAME};
use crate::spare::{delay_spare, expire_of, retry_spare, spare_wanted, store_spare, Spare};
use crate::token::TokenState;
use crate::watchdog::{self, Detect, Heal, Verdict};
use crate::ytdlp::{self, Entry, Resolved, Ytdlp};
use crate::{overlay, procs, Msg, Purpose};
use crate::{iso_at, round2, status_head, key_after_reload, playlist_action, playlist_failure, encoder_stderr_line, ingest_answers, saved_playlist, saved_playlist_json, PlaylistAction};
use crate::{COOKIE_RETRY, DELETIONS_KEPT, DOWNLOAD_FAILS_CRITICAL, FILLER_BELOW_S, INGEST_PROBE_EVERY, LIST_RETRY, STALL};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use streamloop_common::time::{iso, iso_now, unix_ms};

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


    pub(crate) fn start_encoder(&mut self) {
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

    pub(crate) fn tick(&mut self) {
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


    pub(crate) fn handle(&mut self, msg: Msg) {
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
    pub(crate) fn start_list(&self) -> Option<String> {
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
    pub(crate) fn probe_kept(&self) {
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
    pub(crate) fn publish_status(&self) {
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

    pub(crate) fn save_run(&self) {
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

#[cfg(test)]
mod tests;
