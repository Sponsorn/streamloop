//! `streamloop.exe check`, which proves an install, its config and a token server without streaming.

use crate::cli::{read_settings, Args};
use crate::logs::Logs;
use crate::{procs, ytdlp};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use streamloop_common::paths::Layout as Paths;

/// Not 4417 (the live supervisor's) and not 4416 (its token server's), so a check never meets either.
const CHECK_TOKEN_PORT: u16 = 4418;

/// Every tool the supervisor calls, and a token server it can run (`streamloop-pot.exe`, else the TypeScript
/// fallback an install updated without the full ZIP still has). Returns that server's command on the check's port.
fn check_install(p: &Paths) -> Result<(PathBuf, Vec<String>), String> {
    for path in [&p.ffmpeg, &p.ytdlp, &p.deno, &p.plugins, &p.slate] {
        if !path.exists() {
            return Err(format!("{} is missing", path.display()));
        }
    }
    ytdlp::token_server_command(p, CHECK_TOKEN_PORT).ok_or_else(|| format!("{} is missing", p.token_server.display()))
}

/// `streamloop.exe check`: proves this binary runs, reads the config and can start the token server. It binds no
/// supervisor port and enters no job; it writes only the token server's daily log and `data\pot`.
pub(crate) fn self_check(args: &Args) -> Result<(), String> {
    let settings = read_settings(args)?;
    let p = &args.paths;
    let token_server = check_install(p)?;
    let out = procs::command(&p.ffmpeg).arg("-version").output().map_err(|e| format!("ffmpeg did not start: {e}"))?;
    if !out.status.success() {
        return Err(format!("ffmpeg -version exited with {}", out.status));
    }
    let logs = Logs::new(p.data.join("logs"), &settings.stream_key);
    let _ = std::fs::create_dir_all(&logs.dir);
    // Something else on the port would answer for a token server that never started.
    if ytdlp::ping(CHECK_TOKEN_PORT) {
        return Err(format!("port {CHECK_TOKEN_PORT} is already in use"));
    }
    let mut child = ytdlp::spawn_token_server(&token_server, &logs).map_err(|e| format!("the token server did not start: {e}"))?;
    let spawned = Instant::now();
    let (answered, exited) = {
        let child = std::cell::RefCell::new(&mut child);
        wait_for_token_server(
            || spawned.elapsed(),
            || child.borrow_mut().try_wait().ok().flatten().map(|s| s.to_string()),
            || ytdlp::ping(CHECK_TOKEN_PORT),
            std::thread::sleep,
        )
    };
    let _ = child.kill();
    let _ = child.wait();
    token_verdict(answered, exited)
}

/// A fresh token server gets as long as token_watchdog gives it before its first ping, so a slow
/// first start (antivirus scanning a just-installed streamloop-pot.exe, or the TypeScript fallback's node\ and
/// pot\) does not fail the check.
const CHECK_TOKEN_GRACE: Duration = Duration::from_secs(15);

/// Pings every second until the token server answers or exits, or the grace from its spawn is over.
/// Returns whether it answered and how it exited, if it did.
fn wait_for_token_server(
    since_spawn: impl Fn() -> Duration,
    mut exited: impl FnMut() -> Option<String>,
    mut ping: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
) -> (bool, Option<String>) {
    loop {
        if let Some(status) = exited() {
            return (false, Some(status));
        }
        if ping() {
            return (true, exited());
        }
        if since_spawn() >= CHECK_TOKEN_GRACE {
            return (false, exited());
        }
        sleep(Duration::from_secs(1));
    }
}

/// A ping only counts while the token server we started is still running.
fn token_verdict(answered: bool, exited: Option<String>) -> Result<(), String> {
    match (exited, answered) {
        (Some(status), _) => Err(format!("the token server exited ({status})")),
        (None, true) => Ok(()),
        (None, false) => Err("the token server did not answer".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::startup_args;
    use serde_json::json;

    #[test]
    fn check_names_the_first_missing_install_file() {
        let (_dir, args) = startup_args("check-missing", &json!({"playlists": [{"id": "P"}], "supervisor": {"encoder": "libx264"}}));

        let r = self_check(&args);

        let e = r.unwrap_err();
        assert!(e.contains("ffmpeg.exe") && e.ends_with("is missing"), "{e}");
    }

    #[test]
    fn check_refuses_a_config_the_supervisor_would_refuse() {
        let (_dir, args) = startup_args("check-refused", &json!({"playlists": [{"id": "P"}], "supervisor": {"encoder": "no-such-encoder"}}));
        let reason = read_settings(&args).err().unwrap();

        let r = self_check(&args);

        assert_eq!(r.unwrap_err(), reason);
    }

    /// An install root in a fresh temp folder with the tools the check requires, plus `extra`.
    fn check_root(name: &str, extra: &[&str]) -> Paths {
        let root = std::env::temp_dir().join(format!("sl-check-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tools = ["ffmpeg/ffmpeg.exe", "yt-dlp/yt-dlp.exe", "yt-dlp/deno.exe", "yt-dlp/plugins/bgutil-ytdlp-pot-provider.zip", "supervisor/slate.mp4"];
        for f in tools.iter().chain(extra) {
            let p = f.split('/').fold(root.clone(), |p, part| p.join(part));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        Paths::new(&root)
    }

    #[test]
    fn check_runs_the_rust_token_server_on_its_own_port_without_node() {
        // Arrange
        let p = check_root("rust", &["supervisor/streamloop-pot.exe"]);
        // Act
        let (exe, args) = check_install(&p).unwrap();
        // Assert
        let _ = std::fs::remove_dir_all(&p.root);
        assert_eq!(exe, p.token_server);
        assert!(args.windows(2).any(|w| *w == ["--port", "4418"]), "{args:?}");
    }

    #[test]
    fn check_falls_back_to_the_typescript_token_server_without_the_exe() {
        // Arrange
        let p = check_root("ts", &["node/node.exe", "pot/build/main.js"]);
        // Act
        let (exe, args) = check_install(&p).unwrap();
        // Assert
        let _ = std::fs::remove_dir_all(&p.root);
        assert_eq!(exe, p.root.join("node").join("node.exe"));
        assert!(args.windows(2).any(|w| *w == ["-p", "4418"]), "{args:?}");
    }

    #[test]
    fn check_names_the_token_server_exe_when_no_token_server_is_installed() {
        // Arrange: node\ alone runs nothing
        let p = check_root("none", &["node/node.exe"]);
        // Act
        let r = check_install(&p);
        // Assert
        let _ = std::fs::remove_dir_all(&p.root);
        assert_eq!(r.unwrap_err(), format!("{} is missing", p.token_server.display()));
    }

    #[test]
    fn check_still_requires_every_tool_beside_a_token_server() {
        // Arrange
        let p = check_root("tools", &["supervisor/streamloop-pot.exe"]);
        std::fs::remove_file(&p.deno).unwrap();
        // Act
        let r = check_install(&p);
        // Assert
        let _ = std::fs::remove_dir_all(&p.root);
        assert_eq!(r.unwrap_err(), format!("{} is missing", p.deno.display()));
    }

    #[test]
    fn check_fails_when_the_token_server_exited_even_if_something_answered() {
        let r = token_verdict(true, Some("exit code: 1".into()));

        assert_eq!(r.unwrap_err(), "the token server exited (exit code: 1)");
    }

    #[test]
    fn check_names_a_token_server_that_exited_before_answering() {
        assert!(token_verdict(false, Some("exit code: 1".into())).unwrap_err().contains("exited"));
    }

    #[test]
    fn check_passes_only_on_an_answer_from_a_running_token_server() {
        assert!(token_verdict(true, None).is_ok());
        assert_eq!(token_verdict(false, None).unwrap_err(), "the token server did not answer");
    }

    /// A clock that moves only when the wait sleeps, and the pings it was asked for, by second.
    fn token_wait(answer_at_s: Option<u64>, exit_at_s: Option<u64>) -> ((bool, Option<String>), Vec<u64>) {
        let now = std::cell::Cell::new(Duration::ZERO);
        let pings = std::cell::RefCell::new(Vec::new());
        let r = wait_for_token_server(
            || now.get(),
            || exit_at_s.filter(|&s| now.get().as_secs() >= s).map(|_| "exit code: 1".to_string()),
            || {
                pings.borrow_mut().push(now.get().as_secs());
                answer_at_s.is_some_and(|s| now.get().as_secs() >= s)
            },
            |d| now.set(now.get() + d),
        );
        (r, pings.into_inner())
    }

    #[test]
    fn check_waits_for_a_slow_token_server_as_the_watchdog_does() {
        let ((answered, exited), pings) = token_wait(Some(12), None);

        assert!(answered && exited.is_none());
        assert_eq!(pings.last(), Some(&12));
    }

    #[test]
    fn check_pings_every_second_for_15_s_from_the_spawn_before_it_gives_up() {
        let ((answered, exited), pings) = token_wait(None, None);

        assert!(!answered && exited.is_none());
        assert_eq!(pings, (0..=15).collect::<Vec<u64>>());
    }

    #[test]
    fn check_stops_waiting_when_the_token_server_exits() {
        let ((answered, exited), pings) = token_wait(None, Some(5));

        assert!(!answered);
        assert_eq!(exited.as_deref(), Some("exit code: 1"));
        assert_eq!(pings, (0..5).collect::<Vec<u64>>());
    }
}
