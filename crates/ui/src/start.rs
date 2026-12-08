//! The app's start: whether it starts `START.bat`, and what Connecting says until StreamLoop answers.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use streamloop_common::{paths::Layout, procs, start_bat};

pub const STARTING: &str = "Starting StreamLoop...";
pub const RETRYING: &str = "Can't reach StreamLoop. Retrying...";
/// How long after the app started `START.bat` with no answer Connecting adds the hint.
pub const HINT_AFTER: Duration = Duration::from_secs(30);

pub fn should_start_bat(root: Option<&Path>, answered: bool, bat_running: bool, bat_exists: bool) -> bool {
    root.is_some() && !answered && !bat_running && bat_exists
}

/// Starts `START.bat` hidden when nothing answered and no `START.bat` of this install runs, one waiting
/// out its 10 s after a crash included; true when it started.
pub fn start_if_needed(root: Option<&Path>, answered: bool) -> bool {
    let Some(dir) = root.filter(|_| !answered) else {
        return false;
    };
    let exists = dir.join("START.bat").is_file();
    should_start_bat(root, answered, start_bat::running(dir), exists) && start_start_bat(dir)
}

/// `ROOT\streamloop.exe detach start-bat --root ROOT`, its output on NUL.
pub fn start_bat_command(root: &Path) -> Command {
    let mut c = procs::command(Layout::new(root).exe);
    c.args(["detach", "start-bat", "--root"])
        .arg(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

/// Runs `detach start-bat`, which exits once `START.bat` runs; a thread of its own reaps it.
fn start_start_bat(root: &Path) -> bool {
    match start_bat_command(root).spawn() {
        Ok(mut detach) => {
            std::thread::spawn(move || detach.wait());
            true
        }
        Err(_) => false,
    }
}

/// This app started `START.bat` in `root` at `at_ms`, wall-clock milliseconds since the epoch.
#[derive(Clone, Debug, PartialEq)]
pub struct StartedBat {
    pub root: PathBuf,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Connecting {
    /// This app started `START.bat` and nothing has answered yet.
    Starting { hint: Option<String> },
    Retrying,
}

impl Connecting {
    pub fn title(&self) -> &'static str {
        match self {
            Connecting::Starting { .. } => STARTING,
            Connecting::Retrying => RETRYING,
        }
    }

    pub fn hint(&self) -> Option<&str> {
        match self {
            Connecting::Starting { hint } => hint.as_deref(),
            Connecting::Retrying => None,
        }
    }
}

/// Connecting's hint, which the tray icon's tooltip shows too.
pub fn did_not_start(root: &Path) -> String {
    format!(
        "StreamLoop did not start. Double-click START.bat in {} to see why.",
        root.display()
    )
}

/// `since_start` counts from the app's start of `START.bat`.
pub fn connecting(started_bat: bool, since_start: Duration, root: Option<&Path>) -> Connecting {
    if !started_bat {
        return Connecting::Retrying;
    }
    let hint = root
        .filter(|_| since_start >= HINT_AFTER)
        .map(did_not_start);
    Connecting::Starting { hint }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_start_bat_only_when_nothing_answers_and_none_runs() {
        // Arrange
        let root = Some(Path::new(r"C:\SL"));
        let mut cases = vec![];
        for answered in [false, true] {
            for bat_running in [false, true] {
                for bat_exists in [false, true] {
                    cases.push((answered, bat_running, bat_exists));
                }
            }
        }

        // Act
        let starts: Vec<_> = cases
            .iter()
            .filter(|&&(answered, running, exists)| should_start_bat(root, answered, running, exists))
            .collect();

        // Assert
        assert_eq!(starts, [&(false, false, true)]);
    }

    #[test]
    fn never_starts_start_bat_without_a_root() {
        for answered in [false, true] {
            for bat_running in [false, true] {
                for bat_exists in [false, true] {
                    // Act
                    let start = should_start_bat(None, answered, bat_running, bat_exists);

                    // Assert
                    assert!(!start, "{answered} {bat_running} {bat_exists}");
                }
            }
        }
    }

    #[test]
    fn starts_start_bat_through_the_installs_own_exe() {
        // Arrange
        let root = Path::new(r"C:\Temp\sl4 Ö (x)");

        // Act
        let c = start_bat_command(root);

        // Assert
        assert_eq!(c.get_program(), r"C:\Temp\sl4 Ö (x)\streamloop.exe");
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["detach", "start-bat", "--root", r"C:\Temp\sl4 Ö (x)"]);
        assert_eq!(c.get_current_dir(), Some(std::env::temp_dir().as_path()));
    }

    #[test]
    fn connecting_adds_the_hint_after_30_s() {
        // Arrange
        let root = Path::new(r"C:\Temp\sl4 Ö (x)");

        // Act
        let at_29 = connecting(true, Duration::from_secs(29), Some(root));
        let at_30 = connecting(true, Duration::from_secs(30), Some(root));

        // Assert
        assert_eq!(at_29, Connecting::Starting { hint: None });
        assert_eq!(
            at_30,
            Connecting::Starting {
                hint: Some(r"StreamLoop did not start. Double-click START.bat in C:\Temp\sl4 Ö (x) to see why.".into())
            }
        );
    }

    #[test]
    fn connecting_retries_when_this_app_did_not_start_start_bat() {
        // Act
        let state = connecting(false, Duration::from_secs(60), Some(Path::new(r"C:\SL")));

        // Assert
        assert_eq!(state, Connecting::Retrying);
    }
}
