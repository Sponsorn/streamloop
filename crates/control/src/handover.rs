//! The move of a running install from `START.bat` to the keeper. A control process under `START.bat` starts
//! `streamloop.exe detach keeper --after PID` with its own PID and exits 0, so `START.bat` ends and the keeper starts
//! the control process again once this one is gone; the supervisor streams on throughout. A control process under the
//! keeper removes the `START.bat` and `README.txt` the move leaves.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use streamloop_common::paths::Layout;

use crate::landing::LandingGate;
use crate::runner::{RunErrorKind, RunSpec, Runner};

/// Between a hand-over that failed and the next try. Until one works the control process stays under `START.bat`,
/// staging and landing nothing.
pub const RETRY_EVERY: Duration = Duration::from_secs(10 * 60);
/// `detach` exits as soon as it has started the keeper.
const DETACH_TIMEOUT: Duration = Duration::from_secs(30);
/// What `detach` puts before its own error lines.
const DETACH_PREFIX: &str = "streamloop detach:";

/// `START.bat`'s crash rollback puts back only the exe, so a control process under it hands over to the keeper, but
/// not while it confirms an update: a rollback then has to stay possible, by this process or by `START.bat`.
pub fn should_hand_over(under_start_bat: bool, confirming: bool) -> bool {
    under_start_bat && !confirming
}

/// Starts the keeper that takes over from `START.bat`.
pub struct HandOver {
    pub runner: Arc<dyn Runner>,
    pub layout: Layout,
    /// This process: the keeper waits for it to end before it starts the control process again.
    pub pid: u32,
    /// Shared with the app's Quit: a Quit begun first stops the hand-over, and one asked during a try is refused.
    pub gate: LandingGate,
}

impl HandOver {
    /// `ROOT\streamloop.exe detach keeper --root ROOT --after PID`. `Ok` once it has exited 0, which it does only
    /// when the keeper started; else what went wrong.
    pub async fn start_keeper(&self) -> Result<(), String> {
        let exe = self.layout.exe.to_string_lossy();
        // The keeper starts in the temp folder, where a relative root would name another folder.
        let root = std::path::absolute(&self.layout.root).unwrap_or_else(|_| self.layout.root.clone());
        let root = root.to_string_lossy();
        let pid = self.pid.to_string();
        let spec = RunSpec::new(&exe, &["detach", "keeper", "--root", &root, "--after", &pid], DETACH_TIMEOUT);
        match self.runner.run(spec).await {
            Ok(out) if out.code == Some(0) => Ok(()),
            Ok(out) => {
                let stderr = out.stderr_text();
                let said = stderr.trim().lines().last().map(|l| l.trim().trim_start_matches(DETACH_PREFIX).trim()).filter(|l| !l.is_empty());
                Err(match (said, out.code) {
                    (Some(said), _) => said.to_string(),
                    (None, Some(code)) => format!("it exited with code {code}"),
                    (None, None) => "it ended without an exit code".to_string(),
                })
            }
            Err(e) if e.kind == RunErrorKind::Timeout => Err(format!("it did not finish within {} s", DETACH_TIMEOUT.as_secs())),
            Err(e) => Err(e.message),
        }
    }

    /// Tries until the keeper has started, `RETRY_EVERY` apart, for as long as `go_on` holds and no Quit has begun.
    /// True once it has; the gate then refuses a Quit until the process exits.
    pub async fn run(&self, go_on: &(dyn Fn() -> bool + Send + Sync)) -> bool {
        loop {
            if !go_on() || !self.gate.begin_handover() {
                return false;
            }
            match self.start_keeper().await {
                Ok(()) => return true,
                Err(why) => {
                    self.gate.end_handover();
                    let why = why.trim_end_matches('.');
                    tracing::warn!("Could not move off START.bat: {why}. StreamLoop keeps running and tries again in 10 minutes.");
                }
            }
            tokio::time::sleep(RETRY_EVERY).await;
        }
    }
}

/// Removes `START.bat` and `README.txt` unless a `cmd.exe` runs that `START.bat`, which keeps them until a later start.
/// One that cannot be removed stays, with a warning, and the next start tries again.
pub fn remove_start_bat(layout: &Layout, start_bat_running: &dyn Fn(&Path) -> bool) {
    if !layout.start_bat.exists() && !layout.readme.exists() {
        return;
    }
    if start_bat_running(&layout.root) {
        tracing::info!("START.bat is still open, so it stays until a later start");
        return;
    }
    for file in [&layout.start_bat, &layout.readme] {
        match std::fs::remove_file(file) {
            Ok(()) => tracing::info!("Removed {}, which StreamLoop no longer uses", file.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("Could not remove {}: {e}. StreamLoop tries again at the next start.", file.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::FakeRunner;

    #[tokio::test]
    async fn no_detach_runs_once_a_quit_has_begun() {
        // Arrange
        let gate = LandingGate::default();
        assert!(gate.begin_quit());
        let runner = Arc::new(FakeRunner::new());
        let hand_over = HandOver { runner: runner.clone(), layout: Layout::new(Path::new(r"C:\SL")), pid: 4242, gate };

        // Act
        let started = hand_over.run(&|| true).await;

        // Assert
        assert!(!started);
        assert!(runner.calls().is_empty());
    }
}
