//! What /status answers and run.json records, built from the loop's state.

use crate::config;
use crate::rules::{secs, BASE};
use serde_json::{json, Value};
use streamloop_common::time::{iso, unix_ms};
use super::{round2, Ctl};

/// The top of /status: state, why (for the states that wait on something), and the key problem.
pub(crate) fn status_head(stopping: bool, waiting_for_key: bool, key_problem: Option<&str>, playlist_problem: Option<&str>, ever_played: bool, recovering: bool) -> Value {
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

impl Ctl {
    /// Build outside the lock, then swap, so the API thread never waits on status building.
    pub(crate) fn publish_status(&self) {
        let v = self.status();
        *self.snapshot.lock().unwrap() = v;
    }

    pub(crate) fn status(&self) -> Value {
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
}
