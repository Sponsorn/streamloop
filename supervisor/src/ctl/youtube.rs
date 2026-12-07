//! YouTube calls: one slot at a time through the breaker, the resolves and their answers, and the spare URL for the video on air.

use crate::rules::{self, Source};
use crate::spare::{delay_spare, retry_spare, spare_wanted, store_spare, Spare};
use crate::ytdlp::Resolved;
use crate::{Msg, Purpose};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use streamloop_common::time::{iso, iso_now, unix_ms};
use super::Ctl;

/// After a cookie failure, yt-dlp waits this long; a reload with a new value ends it sooner.
const COOKIE_RETRY: Duration = Duration::from_secs(60);

impl Ctl {
    /// A retry plays from a new URL: the spare if usable, else a fresh resolve.
    pub(crate) fn renew_url(&mut self, index: usize) {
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

    pub(crate) fn margin_s(&self) -> u64 {
        self.args.dev.refresh_margin.unwrap_or(1800)
    }

    /// One slot for a call to YouTube: the global resolve spacing, then the breaker.
    /// Some(true) = this call is the breaker's probe.
    pub(crate) fn youtube_slot(&mut self) -> Option<bool> {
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
    pub(crate) fn request_resolve(&mut self, index: usize, purpose: Purpose) -> bool {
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
    pub(crate) fn breaker_result(&mut self, ok: bool, bot: bool, counts: bool, probe: bool, reason: &str) {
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
    pub(crate) fn cookie_browser(&self) -> String {
        self.settings.cookies_from_browser.split([':', '+']).next().unwrap_or("").to_string()
    }

    pub(crate) fn breaker_retry_iso(&self) -> Option<String> {
        self.breaker.open.then(|| iso(unix_ms() + ((self.breaker.retry_at - self.now_s()).max(0.0) * 1000.0) as u64))
    }

    pub(crate) fn fresh_url(&self, i: usize) -> bool {
        self.resolved.get(&i).is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(600))
    }

    /// Fresh and past `available_at`: googlevideo 403s a URL used in the first seconds after
    /// the resolve (yt-dlp itself sleeps for it before downloading).
    pub(crate) fn url_ready(&self, i: usize) -> bool {
        let now = unix_ms() as u64 / 1000;
        self.fresh_url(i) && self.resolved.get(&i).is_some_and(|(r, _)| r.available_at.is_none_or(|t| now > t))
    }

    /// Keep a spare URL for the video on air from its URL, through the same gate as every resolve.
    pub(crate) fn spare_work(&mut self, now: Instant) {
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

    pub(crate) fn on_resolved(&mut self, index: usize, id: &str, purpose: Purpose, result: Result<Resolved, String>) {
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
}
