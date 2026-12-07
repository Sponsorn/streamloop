//! Downloads and the cache: the look-ahead, what the downloader takes next, what the cache deletes and why, and the GET /cache report.

use crate::cache_info;
use crate::downloader::Job;
use crate::rules::{self, secs, Source};
use crate::ytdlp;
use crate::Msg;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use streamloop_common::time::{iso, iso_now, unix_ms};
use super::{Ctl, Video, Deletion};

/// The wall-clock time of a monotonic instant, as an ISO string.
fn iso_at(t: Instant) -> String {
    let now = Instant::now();
    let ms = if t >= now { unix_ms() + (t - now).as_millis() as u64 } else { unix_ms().saturating_sub((now - t).as_millis() as u64) };
    iso(ms)
}

const DELETIONS_KEPT: usize = 20;

impl Ctl {
    /// A video whose download or size lookup failed is tried again later, sooner as its turn comes; until then it
    /// plays from its URL if it airs. Returns the wait in seconds.
    pub(crate) fn retry_download_later(&mut self, index: usize) -> u64 {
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

    pub(crate) fn window(&self) -> Vec<usize> {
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

    pub(crate) fn cache_work(&mut self) {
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
    pub(crate) fn scan_cache(&mut self) {
        if self.last_scan.elapsed() >= Duration::from_secs(1) {
            self.last_scan = Instant::now();
            self.cache_bytes = std::fs::read_dir(&self.cache).map(|d| d.filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len()).sum()).unwrap_or(0);
            self.max_cache = self.max_cache.max(self.cache_bytes);
            let report = self.cache_report();
            *self.cache_snapshot.lock().unwrap() = report;
        }
    }

    /// GET /cache: the cache against its budget, the next download, every video from the one on air
    /// through the look-ahead and the last deletions, read from the rules `cache_work` follows.
    pub(crate) fn cache_report(&self) -> Value {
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
    pub(crate) fn note_deletion(&mut self, id: &str, title: &str, bytes: u64, end: String, reason: &'static str) {
        self.logs.csv("deletes", &[iso_now(), id.to_string(), bytes.to_string(), format!("{:.6}", secs(self.view_timeline())), end, reason.to_string()]);
        self.deletions.push_front(Deletion { at: iso_now(), id: id.to_string(), title: title.to_string(), bytes, reason });
        self.deletions.truncate(DELETIONS_KEPT);
    }

    /// Writes the records of the files still on disk or adopted, and drops the rest.
    pub(crate) fn save_records(&mut self) {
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
}
