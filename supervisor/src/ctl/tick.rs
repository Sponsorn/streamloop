//! The tick: every 100 ms the loop checks the encoder and the live feeder, feeds the target, and does its periodic writes.

use crate::rules::{self, Source};
use crate::{Msg, Purpose};
use serde_json::json;
use std::time::{Duration, Instant};
use streamloop_common::time::{iso_now, unix_ms};
use super::{Ctl, Target};

const STALL: Duration = Duration::from_secs(10);
const FILLER_BELOW_S: f64 = 2.0;

impl Ctl {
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


    pub(crate) fn periodic(&mut self) {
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
}
