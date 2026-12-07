//! What reaches the loop from outside: the messages it handles, the controls and debug faults, and the shutdown.

use crate::cache_info;
use crate::media;
use crate::rules::{self, secs, ticks, Source, BASE};
use crate::watchdog::Detect;
use crate::ytdlp;
use crate::{procs, Msg, Purpose};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use streamloop_common::time::{iso_now, unix_ms};
use super::Ctl;

/// Videos in a row whose download failed for good before it is a critical event (once per streak).
const DOWNLOAD_FAILS_CRITICAL: u32 = 3;

impl Ctl {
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

    /// `reason` is the caller's note for `restart-encoder`; the other commands ignore it.
    pub(crate) fn control(&mut self, cmd: &str, index: Option<i64>, reason: Option<String>) -> Result<Value, String> {
        self.control_at(cmd, index, reason, 0.0)
    }

    /// `control` with the target video starting at `pos` instead of its beginning.
    pub(crate) fn control_at(&mut self, cmd: &str, index: Option<i64>, reason: Option<String>, pos: f64) -> Result<Value, String> {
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

    pub(crate) fn shutdown(&mut self) {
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
