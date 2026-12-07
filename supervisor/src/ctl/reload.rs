//! POST /reload: the settings a reload applies at once, the stream key it checks, and the lists it brings the ring in line with.

use crate::cli::read_settings;
use crate::config::{self, Settings};
use crate::rules::{self, ticks};
use serde_json::{json, Value};
use std::time::Instant;
use super::Ctl;

#[derive(Debug, PartialEq)]
pub(crate) struct KeyReload {
    /// Shown in /status as streamKeyProblem until a reload brings a working key.
    pub(crate) problem: Option<String>,
    /// (level, kind) to log, once per streak of unusable keys.
    pub(crate) event: Option<(&'static str, &'static str)>,
    pub(crate) start_encoder: bool,
}

/// `waiting`: no encoder runs because of the key; `had_problem`: the last key was unusable too.
pub(crate) fn key_after_reload(waiting: bool, had_problem: bool, ready: Result<(), (&'static str, String)>) -> KeyReload {
    match ready {
        Ok(()) => KeyReload { problem: None, event: None, start_encoder: waiting },
        Err((kind, reason)) => KeyReload { problem: Some(reason), event: (!waiting && !had_problem).then_some(("warn", kind)), start_encoder: false },
    }
}

impl Ctl {
    /// Live fields apply now; ingest, key and encoder wait for a restart, except in needs-stream-key,
    /// where a working key starts the encoder. With no `playlist` named the stream stays on the list on air.
    pub(crate) fn reload(&mut self, playlist: Option<String>, index: Option<usize>, id: Option<String>) -> Result<Value, String> {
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
}
