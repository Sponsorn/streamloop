//! The downloader thread, which runs the control loop's size lookups and downloads one at a time, and
//! the cache folder as a start finds it.

use crate::logs::Logs;
use crate::ytdlp::{self, Ytdlp};
use crate::{cache_info, rules, Msg, Purpose};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

pub(crate) enum Job {
    Size(usize, String),
    /// index, id, cancel, player client list for this try, whether it asks for 720p or more
    Download(usize, String, Arc<AtomicBool>, String, bool),
}

/// Keeps finished downloads (`<id>.mp4`; yt-dlp only renames a whole file to that) and removes the
/// rest: `.part`, `.fNNN.` formats, `.temp.`, `.ytdl`, empty files. Returns id to bytes kept.
pub(crate) fn adopt_cache(cache: &std::path::Path) -> HashMap<String, u64> {
    let _ = std::fs::create_dir_all(cache);
    let mut kept = HashMap::new();
    for e in std::fs::read_dir(cache).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let id = name.strip_suffix(".mp4").filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        match (id, e.metadata()) {
            (Some(id), Ok(m)) if m.is_file() && m.len() > 0 => {
                kept.insert(id.to_string(), m.len());
            }
            _ => {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    kept
}

pub(crate) fn downloader(jobs: Receiver<Job>, yt: Arc<Ytdlp>, logs: Logs, tx: Sender<Msg>, cache: PathBuf, ffmpeg: PathBuf) {
    for job in jobs {
        match job {
            Job::Size(index, id) => {
                let result = yt.resolve(&id, &logs);
                let _ = tx.send(Msg::Resolved { index, id, purpose: Purpose::Size, result });
            }
            Job::Download(index, id, cancel, client, hd) => {
                let started = Instant::now();
                let file = cache.join(format!("{id}.mp4"));
                let mut track = ytdlp::DownloadTrack::default();
                let mut sent = (-1.0, 0);
                let out = yt.download(&client, &id, &file, hd, &logs, &cancel, |_| {}, |line| {
                    if !track.line(line) {
                        return;
                    }
                    let p = track.progress.unwrap_or_default();
                    if rules::progress_due(sent, p.percent, track.part) {
                        sent = (p.percent, track.part);
                        let _ = tx.send(Msg::DlProgress { index, percent: p.percent, speed_bps: p.speed_bps, eta_s: p.eta_s, part: track.part, parts: track.parts });
                    }
                });
                let ok = out.ok && !out.cancelled && file.exists();
                // yt-dlp leaves .part and per-format files behind; only the merged file stays.
                for e in std::fs::read_dir(&cache).into_iter().flatten().flatten() {
                    let p = e.path();
                    if e.file_name().to_string_lossy().starts_with(&id) && (p != file || !ok) {
                        let _ = std::fs::remove_file(&p);
                    }
                }
                let bytes = if ok { std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0) } else { 0 };
                let info = if ok { cache_info::probe(&ffmpeg, &file) } else { None };
                let reason = if ok || out.cancelled { String::new() } else { ytdlp::describe_error(&out.stderr, None) };
                let used_token = out.stdout.contains("[pot");
                let _ = tx.send(Msg::Downloaded { index, id, ok, cancelled: out.cancelled, bytes, ms: started.elapsed().as_millis(), reason, client, used_token, format: track.format, info });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finished_downloads_are_kept_at_start_and_partials_removed() {
        let tmp = tempfile::Builder::new().prefix("sl-adopt-").tempdir().unwrap();
        let dir = tmp.path();
        for (name, bytes) in [("dQw4w9WgXcQ.mp4", 7), ("a-b_c.mp4", 3), ("x1.mp4.part", 5), ("x1.f137.mp4", 5), ("x1.f140.m4a", 5), ("x1.temp.mp4", 5), ("x1.mp4.ytdl", 5), ("x1.f137.mp4.part-Frag3", 5), ("empty.mp4", 0)] {
            std::fs::write(dir.join(name), vec![0u8; bytes]).unwrap();
        }

        let kept = adopt_cache(&dir);

        assert_eq!(kept, HashMap::from([("dQw4w9WgXcQ".to_string(), 7), ("a-b_c".to_string(), 3)]));
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["a-b_c.mp4", "dQw4w9WgXcQ.mp4"]);
        assert!(adopt_cache(&dir.join("missing")).is_empty() && dir.join("missing").is_dir(), "the cache folder is made when absent");
    }
}
