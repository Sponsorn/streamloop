//! The encoder: its start and restarts, the ingest probe while it is down, its CPU, and the output watchdog.

use crate::cli::watchdog_cfg;
use crate::config;
use crate::logs::Logs;
use crate::media;
use crate::rules::{self, secs, Source, BASE};
use crate::watchdog::{self, Detect, Heal, Verdict};
use crate::{procs, Msg};
use crate::round2;
use serde_json::json;
use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use streamloop_common::time::{iso_now, unix_ms};
use super::{Ctl, CpuMark};

pub(crate) fn encoder_log_line(logs: &Logs, generation: u64, line: &str) {
    logs.process("encoder", generation, &format!("{} [gen {generation}] {line}\n", iso_now()));
}

/// `-progress` keys become EncProgress; every other line goes to encoder.log redacted (at `-v info`
/// that includes the output URL), and a detector line also goes on as Msg::Detect.
pub(crate) fn encoder_stderr_line(logs: &Logs, tx: &Sender<Msg>, generation: u64, line: &str, out_us: &mut Option<String>, speed: &mut String) {
    let t = line.trim();
    match t.split_once('=') {
        Some(("out_time_us", v)) => *out_us = Some(v.to_string()),
        Some(("speed", v)) => *speed = v.trim().to_string(),
        Some(("progress", _)) => {
            if let Some(us) = out_us.as_ref().and_then(|u| u.parse::<i64>().ok()) {
                // The 10 s CPU row (Ctl::sample_cpu) fills the last four columns; these leave them empty.
                logs.csv("encoder", &[unix_ms().to_string(), us.to_string(), speed.clone(), generation.to_string(), String::new(), String::new(), String::new(), String::new()]);
                let _ = tx.send(Msg::EncProgress { generation, media: us as f64 / 1e6, speed: speed.trim_end_matches('x').trim().parse().ok() });
            }
        }
        Some((k, _)) if k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {}
        _ if !t.is_empty() => {
            encoder_log_line(logs, generation, t);
            if let Some(d) = watchdog::parse_line(t) {
                let _ = tx.send(Msg::Detect { generation, d });
            }
        }
        _ => {}
    }
}

/// Does `addr` (host:port) resolve and take a TCP connection? Blocks, so it runs off the control loop.
fn ingest_answers(addr: &str) -> bool {
    use std::net::ToSocketAddrs;
    let first = addr.to_socket_addrs().ok().and_then(|mut a| a.next());
    first.is_some_and(|a| std::net::TcpStream::connect_timeout(&a, INGEST_CONNECT_TIMEOUT).is_ok())
}

/// While the encoder is down, how often the ingest is tried, and how long one try may take to connect.
const INGEST_PROBE_EVERY: Duration = Duration::from_secs(2);
const INGEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

impl Ctl {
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

    pub(crate) fn encoder_down(&mut self, why: &str) {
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
    pub(crate) fn ingest_work(&mut self) {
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
    pub(crate) fn on_ingest(&mut self, outage: u64, up: bool) {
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
    pub(crate) fn sample_cpu(&mut self) {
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

    /// The output watchdog: judge each open freeze or silence once it has lasted its duration,
    /// and heal. A switch or retry in progress is left alone; its new seam is judged on its own.
    pub(crate) fn watchdog_work(&mut self) {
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
}
