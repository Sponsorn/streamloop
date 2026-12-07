//! Feeders and seams: what goes on air next, and the retry-then-skip ladder when a video fails.

use crate::media::{self, Input, Live};
use crate::rules::{self, secs, Ladder, Seam, Source, BASE, FRAME};
use crate::spare::expire_of;
use crate::watchdog;
use crate::{overlay, procs, Msg};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use streamloop_common::time::{iso_now, unix_ms};
use super::{Ctl, Feeder, FeederMeta, Target};

impl Ctl {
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

    pub(crate) fn start_feeder(&mut self, index: usize, source: Source, pos: f64, reason: &'static str, filler: bool) {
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
    pub(crate) fn cut_live(&mut self) -> Option<(usize, f64, Source)> {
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
    pub(crate) fn cut_filler(&mut self, keep: i64) {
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

    pub(crate) fn set_target(&mut self, index: usize, pos: f64, reason: &'static str, gated: bool) {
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
    pub(crate) fn fail(&mut self, index: usize, fed: f64, why: &str, detail: Value) {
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

    pub(crate) fn on_feeder_exit(&mut self, seq: u64, code: Option<i32>, frames: u64) {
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
}
