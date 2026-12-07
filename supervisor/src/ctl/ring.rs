//! Playlists and the ring: how the configured lists load and lay out as one ring, and what a start resumes from.

use crate::rules::{self, Source, Span};
use crate::ytdlp::Entry;
use crate::Msg;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use super::{Ctl, Video, Stray};

#[derive(Debug, PartialEq)]
pub(crate) enum PlaylistAction {
    /// The first list: load it and resume from state.json.
    Load,
    /// Replace the playing list and jump to the video the reload asked for (0 by default).
    Switch,
    /// Superseded by a later reload, or the list already playing.
    Drop,
}

/// `loaded` is the id the playing list came from, `wanted` the id the settings ask for.
pub(crate) fn playlist_action(first: bool, loaded: &str, fetched: &str, wanted: &str) -> PlaylistAction {
    if fetched != wanted {
        PlaylistAction::Drop
    } else if first {
        PlaylistAction::Load
    } else if fetched == loaded {
        PlaylistAction::Drop
    } else {
        PlaylistAction::Switch
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct PlaylistFailure {
    /// Fetch again through the breaker: only the first list, a switch keeps the old one.
    pub(crate) refetch: bool,
    /// Event level, once per failure streak of the first list.
    pub(crate) event: Option<&'static str>,
}

pub(crate) fn playlist_failure(first: bool, streak: bool) -> PlaylistFailure {
    match (first, streak) {
        (true, false) => PlaylistFailure { refetch: true, event: Some("critical") },
        (true, true) => PlaylistFailure { refetch: true, event: None },
        (false, _) => PlaylistFailure { refetch: false, event: Some("warn") },
    }
}

/// A list that would not load is asked for again after this long.
const LIST_RETRY: Duration = Duration::from_secs(600);


/// playlist.json: the list with the id it came from, so a fallback never plays another playlist.
pub(crate) fn saved_playlist_json(id: &str, entries: &[Entry]) -> String {
    let list: Vec<Value> = entries.iter().map(|e| json!({"id": e.id, "title": e.title, "duration": e.duration})).collect();
    serde_json::to_string_pretty(&json!({"playlistId": id, "entries": list})).unwrap()
}

/// The saved list of playlist `id`, if playlist.json holds that one (an older file without an id never matches).
pub(crate) fn saved_playlist(text: &str, id: &str) -> Option<Vec<Entry>> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v["playlistId"].as_str() != Some(id) {
        return None;
    }
    let entries: Vec<Entry> = v["entries"]
        .as_array()?
        .iter()
        .filter_map(|e| Some(Entry { id: e["id"].as_str().filter(|i| !i.is_empty())?.into(), title: e["title"].as_str().unwrap_or("").into(), duration: e["duration"].as_f64() }))
        .collect();
    (!entries.is_empty()).then_some(entries)
}

impl Ctl {
    /// The list holding ring position `i`. With no list loaded, one empty list.
    pub(crate) fn list_of(&self, i: usize) -> Span {
        rules::list_of(&self.spans, i).cloned().unwrap_or_else(|| Span { id: self.playlist.clone(), start: 0, len: self.n() })
    }

    pub(crate) fn list_named(&self, id: &str) -> Span {
        self.spans.iter().find(|s| s.id == id).cloned().unwrap_or_else(|| Span { id: id.to_string(), start: 0, len: self.n() })
    }

    /// A video's number within its list, the way the dashboard and the logs count.
    pub(crate) fn number(&self, i: usize) -> usize {
        i - self.list_of(i).start
    }

    pub(crate) fn position_in(&self, s: &Span, id: &str) -> Option<usize> {
        (s.start..s.start + s.len).find(|&i| self.videos[i].entry.id == id)
    }

    /// A video of list `s`: the id's position when the list has it (Node's number can count videos
    /// this list leaves out), else the number clamped to the list.
    pub(crate) fn ring_index(&self, s: &Span, number: usize, id: Option<&str>) -> usize {
        id.and_then(|id| self.position_in(s, id)).unwrap_or(s.start + number.min(s.len.saturating_sub(1)))
    }

    /// The video on air as (id, number in its list, position), to go on from after the ring changes.
    pub(crate) fn on_air_at(&self) -> (String, usize, f64) {
        let (i, pos, _) = self.view();
        (self.id(i), self.number(i), pos)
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

    pub(crate) fn on_playlist(&mut self, id: String, result: Result<Vec<Entry>, String>) {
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
    pub(crate) fn wanted_order(&self, adding: Option<&str>) -> Vec<String> {
        let ids = &self.settings.playlist_ids;
        let pivot = self.spans.first().map(|s| s.id.as_str()).filter(|id| ids.iter().any(|c| c == id)).or(adding).unwrap_or("");
        let has = |id: &String| adding == Some(id.as_str()) || self.spans.iter().any(|s| s.id == *id);
        let mut order: Vec<String> = rules::ring_order(ids, pivot).into_iter().filter(has).collect();
        if let Some(a) = adding.filter(|a| !order.iter().any(|id| id == a)) {
            order.push(a.to_string());
        }
        order
    }

    pub(crate) fn ring_ids(&self) -> Vec<String> {
        self.spans.iter().map(|s| s.id.clone()).collect()
    }

    /// Lay `videos` out in the wanted order, with `add` as its list's videos. Returns the old videos.
    pub(crate) fn set_ring(&mut self, add: Option<(String, Vec<Entry>)>) -> Vec<Video> {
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
    pub(crate) fn after_ring_change(&mut self, old: Vec<Video>, first: bool, at: Option<(String, usize, f64)>) {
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
    pub(crate) fn fetch_missing_list(&mut self) {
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
    pub(crate) fn on_extra_list(&mut self, id: String, result: Result<Vec<Entry>, String>) {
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
    pub(crate) fn note_list_change(&mut self, index: usize, source: &Source) {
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

    pub(crate) fn position(&self, id: &str) -> Option<usize> {
        self.videos.iter().position(|v| v.entry.id == id)
    }

    /// Takes the pending switch's start in the list it went to.
    fn switch_start(&mut self) -> Option<usize> {
        let (number, id) = self.switch_to.take()?;
        Some(self.ring_index(&self.list_named(&self.playlist), number, id.as_deref()))
    }

    pub(crate) fn state_file(&self) -> PathBuf {
        self.args.paths.data.join("state.json")
    }
}
