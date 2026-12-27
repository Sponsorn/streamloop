//! The PO-token server the supervisor runs or adopts, and what /status reports of it.

use crate::logs::Logs;
use crate::{procs, rules, ytdlp};
use serde_json::json;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use streamloop_common::paths::Layout as Paths;

pub struct TokenState {
    pub(crate) state: &'static str,
    pub(crate) restarts: u32,
    pub(crate) kill: bool,
    pub(crate) stop: bool,
    /// Which server answers: its `implementation`, or `bgutil VERSION`; set on adopt and on the first ping after a spawn.
    pub(crate) server: Option<String>,
}

/// Asks for the token server's identity while it is unknown. `ask` runs only while `server` is `None`:
/// a missing answer is asked again on the next answering ping, and a known one stays until a spawn clears it.
fn fill_identity(server: &mut Option<String>, ask: impl FnOnce() -> Option<String>) {
    if server.is_none() {
        *server = ask();
    }
}

/// Why the token server did not start, and what a block by Windows means for the stream.
fn spawn_error(e: &std::io::Error) -> String {
    let error = procs::start_error(e);
    if procs::blocked_by_windows(e) { format!("{error} Videos may not download until it can start.") } else { error }
}

/// Adopt a running PO-token server, or own one; replace it when it dies or hangs.
pub(crate) fn token_watchdog(state: Arc<Mutex<TokenState>>, paths: Paths, port: u16, logs: Logs) {
    let mut owned: Option<Child> = None;
    let spawn = |logs: &Logs| {
        let Some(cmd) = ytdlp::token_server_command(&paths, port) else {
            logs.event("critical", "token-server-spawn-failed", json!({"error": "The token server is missing. Restart StreamLoop to download it again."}));
            return None;
        };
        match ytdlp::spawn_token_server(&cmd, logs) {
            Ok(c) => {
                logs.event("info", "token-server-spawn", json!({"pid": c.id(), "exe": cmd.0.to_string_lossy()}));
                Some(c)
            }
            Err(e) => {
                logs.event("critical", "token-server-spawn-failed", json!({"error": spawn_error(&e)}));
                None
            }
        }
    };
    // A `None` identity is asked again by the loop on the next answering ping, adopted or owned.
    if ytdlp::ping(port) {
        let server = ytdlp::server_identity(port);
        let mut s = state.lock().unwrap();
        s.state = "adopted";
        s.server = server.clone();
        logs.event("info", "token-server-adopt", json!({"port": port, "server": server}));
    } else {
        owned = spawn(&logs);
        let mut s = state.lock().unwrap();
        s.state = if owned.is_some() { "owned" } else { "down" };
        s.server = None;
    }
    let mut next_ping = Instant::now() + Duration::from_secs(15);
    let mut failed_pings = 0;
    let mut backoff_level = 0;
    let mut restart_at: Option<Instant> = None;
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let (kill, stop) = {
            let mut s = state.lock().unwrap();
            (std::mem::take(&mut s.kill), s.stop)
        };
        if stop {
            if let Some(c) = owned.take() {
                procs::kill_tree(c.id());
            }
            return;
        }
        if kill {
            match owned.as_mut() {
                Some(c) => {
                    procs::kill_tree(c.id());
                }
                None => {
                    if let Some(pid) = procs::pid_on_port(port) {
                        procs::kill_tree(pid);
                    }
                }
            }
        }
        let exited = owned.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(Some(_))));
        if Instant::now() >= next_ping && restart_at.is_none() {
            if ytdlp::ping(port) {
                // Copy out so the HTTP call runs without the lock that the status API reads.
                let mut server = state.lock().unwrap().server.clone();
                fill_identity(&mut server, || ytdlp::server_identity(port));
                state.lock().unwrap().server = server;
                failed_pings = 0;
                backoff_level = 0;
                next_ping = Instant::now() + Duration::from_secs(15);
            } else {
                failed_pings += 1;
                // The second ping comes sooner, so a dead adopted server is replaced well within 35 s.
                next_ping = Instant::now() + Duration::from_secs(5);
            }
        }
        if restart_at.is_none() && (exited || failed_pings >= 2) {
            let wait = rules::token_backoff_s(backoff_level);
            logs.event("warn", "token-server-down", json!({"exited": exited, "failedPings": failed_pings, "restartInS": wait}));
            state.lock().unwrap().state = "down";
            if let Some(mut c) = owned.take() {
                procs::kill_tree(c.id());
                let _ = c.wait();
            }
            restart_at = Some(Instant::now() + Duration::from_secs(wait));
        }
        if restart_at.is_some_and(|t| Instant::now() >= t) {
            restart_at = None;
            backoff_level += 1;
            failed_pings = 0;
            owned = spawn(&logs);
            let mut s = state.lock().unwrap();
            s.restarts += 1;
            s.state = if owned.is_some() { "owned" } else { "down" };
            s.server = None;
            logs.event("warn", "token-server-restart", json!({"restarts": s.restarts}));
            next_ping = Instant::now() + Duration::from_secs(15);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn a_blocked_token_server_says_that_videos_may_not_download() {
        // Arrange
        let blocked = std::io::Error::from_raw_os_error(4551);
        let missing = std::io::Error::from_raw_os_error(2);
        // Act
        let (when_blocked, when_missing) = (spawn_error(&blocked), spawn_error(&missing));
        // Assert
        assert_eq!(when_blocked, "Windows blocked it. This is usually Smart App Control (Windows Security, App & browser control). Videos may not download until it can start.");
        assert_eq!(when_missing, missing.to_string());
    }

    #[test]
    fn identity_is_asked_again_after_a_missing_answer_until_it_answers() {
        let mut server = None;
        let mut asks = 0;
        fill_identity(&mut server, || { asks += 1; None });
        assert_eq!(server, None);
        fill_identity(&mut server, || { asks += 1; Some("streamloop-pot 2.0.0".to_string()) });
        assert_eq!(server.as_deref(), Some("streamloop-pot 2.0.0"));
        assert_eq!(asks, 2);
    }

    #[test]
    fn a_known_identity_is_not_asked_again() {
        let mut server = Some("bgutil 2.0.0".to_string());
        fill_identity(&mut server, || panic!("asked for an identity that is already known"));
        assert_eq!(server.as_deref(), Some("bgutil 2.0.0"));
    }

    #[test]
    fn a_restart_that_clears_the_identity_asks_again() {
        let mut server = Some("bgutil 2.0.0".to_string());
        fill_identity(&mut server, || panic!("asked for an identity that is already known"));
        // A spawn or restart clears the identity, as the watchdog does.
        server = None;
        let mut asked = false;
        fill_identity(&mut server, || { asked = true; Some("streamloop-pot 2.0.0".to_string()) });
        assert!(asked);
        assert_eq!(server.as_deref(), Some("streamloop-pot 2.0.0"));
    }
}
