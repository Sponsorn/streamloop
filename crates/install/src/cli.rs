//! `streamloop.exe install [--dir DIR] [--no-autostart]`: the install without a window. Its progress goes to the
//! console it was started from; it exits 0 once installed and 1 when not.

use std::ffi::OsStr;
use std::io::Write;
use std::path::PathBuf;

use streamloop_common::version::VERSION;

use crate::install::{install, log_before_install, Installed, InstallRequest, Progress, RealEnv, Step, MB};
use crate::registration;
use crate::source;

pub const USAGE: &str = "Usage: streamloop.exe install [--dir DIR] [--no-autostart]";
const EXIT_FAILED: i32 = 1;
const EXIT_USAGE: i32 = 64;

#[derive(Debug, PartialEq, Eq)]
pub struct InstallArgs {
    pub dir: Option<PathBuf>,
    pub autostart: bool,
}

pub fn parse_install(args: &[String]) -> Result<InstallArgs, String> {
    let mut parsed = InstallArgs { dir: None, autostart: true };
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--dir" => parsed.dir = Some(PathBuf::from(rest.next().filter(|d| !d.is_empty()).ok_or_else(|| USAGE.to_string())?)),
            "--no-autostart" => parsed.autostart = false,
            _ => return Err(USAGE.into()),
        }
    }
    Ok(parsed)
}

/// `%LOCALAPPDATA%\Programs\StreamLoop`, per user; `None` when `LOCALAPPDATA` is not a full path.
pub fn default_dir(local_app_data: Option<&OsStr>) -> Option<PathBuf> {
    let base = PathBuf::from(local_app_data?);
    base.is_absolute().then(|| base.join("Programs").join("StreamLoop"))
}

/// What the console shows while the parts download; it changes once per whole MB.
pub fn progress_line(p: Progress) -> String {
    format!("Installing StreamLoop... Downloading {} of {} MB.", p.received / MB, p.total.div_ceil(MB))
}

/// The console's line for each step of the install.
pub fn step_line(step: Step) -> String {
    match step {
        Step::Downloading(p) => progress_line(p),
        Step::Stopping => "StreamLoop stops while it installs and starts again after.".into(),
    }
}

/// The console's last line once installed.
pub fn installed_line(installed: &Installed) -> String {
    let root = installed.root.display();
    if installed.started { format!("StreamLoop is installed in {root}.") } else { format!("StreamLoop is installed in {root}, but it did not start. Start it from the Start menu.") }
}

/// A console that went away loses the line; the install goes on.
fn say(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

fn tell(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

pub fn install_main(args: Vec<String>) -> i32 {
    // The app it starts outlives it, so a caller reading this output to the end would otherwise wait for the app.
    streamloop_common::procs::keep_std_handles_from_children();
    let parsed = match parse_install(&args) {
        Ok(parsed) => parsed,
        Err(usage) => {
            tell(&usage);
            return EXIT_USAGE;
        }
    };
    let Some(dir) = parsed.dir.or_else(|| default_dir(std::env::var_os("LOCALAPPDATA").as_deref())) else {
        tell("StreamLoop could not find the folder to install in. Name one with --dir.");
        return EXIT_FAILED;
    };
    let Ok(self_exe) = std::env::current_exe() else {
        tell("StreamLoop could not be installed: it cannot tell where its own file is.");
        return EXIT_FAILED;
    };
    let var = |name: &str| std::env::var(name).ok();
    if let Some(warning) = registration::half_set_warning(var("STREAMLOOP_TEST_UNINSTALL_KEY").as_deref(), var("STREAMLOOP_TEST_START_MENU_DIR").as_deref()) {
        tell(warning);
    }
    let env = match RealEnv::new() {
        Ok(env) => env,
        Err(e) => {
            log_before_install(&format!("The Start menu folder could not be found ({e})."));
            tell("StreamLoop could not be installed: the Start menu folder could not be found.");
            return EXIT_FAILED;
        }
    };
    let source = source::from_env();
    let request = InstallRequest { dir, autostart: parsed.autostart, version: VERSION.to_string(), self_exe };
    let mut last = String::new();
    let mut on_step = |step: Step| {
        let line = step_line(step);
        if line != last {
            say(&line);
            last = line;
        }
    };
    match install(&request, source.as_ref(), &env, &mut on_step) {
        Ok(installed) => {
            say(&installed_line(&installed));
            0
        }
        Err(e) => {
            tell(&e.user_text());
            EXIT_FAILED
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn the_default_folder_is_under_localappdata_programs() {
        // Arrange
        let local = OsStr::new(r"C:\Users\Åsa Öberg\AppData\Local");

        // Act
        let dir = default_dir(Some(local));

        // Assert
        assert_eq!(dir, Some(PathBuf::from(r"C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop")));
        assert_eq!(default_dir(None), None);
        assert_eq!(default_dir(Some(OsStr::new(r"AppData\Local"))), None, "a relative folder would land under the working folder");
    }

    #[test]
    fn install_takes_a_folder_and_whether_to_start_with_windows() {
        // Act
        let none = parse_install(&args(&[]));
        let both = parse_install(&args(&["--no-autostart", "--dir", r"D:\Stream Loop"]));

        // Assert
        assert_eq!(none, Ok(InstallArgs { dir: None, autostart: true }));
        assert_eq!(both, Ok(InstallArgs { dir: Some(PathBuf::from(r"D:\Stream Loop")), autostart: false }));
    }

    #[test]
    fn anything_else_is_the_usage_line() {
        for bad in [&["--dir"][..], &["--dir", ""], &["--root", "D"], &["--quiet"]] {
            // Act
            let parsed = parse_install(&args(bad));

            // Assert
            assert_eq!(parsed, Err(USAGE.to_string()), "{bad:?}");
        }
    }

    #[test]
    fn the_progress_line_counts_whole_mb_received_of_the_total_rounded_up() {
        // Act
        let start = progress_line(Progress { received: 0, total: 150 * MB + 1 });
        let part_way = progress_line(Progress { received: 42 * MB + MB / 2, total: 150 * MB + 1 });

        // Assert
        assert_eq!(start, "Installing StreamLoop... Downloading 0 of 151 MB.");
        assert_eq!(part_way, "Installing StreamLoop... Downloading 42 of 151 MB.");
    }

    #[test]
    fn the_console_says_when_the_running_streamloop_stops() {
        // Act
        let line = step_line(Step::Stopping);

        // Assert
        assert_eq!(line, "StreamLoop stops while it installs and starts again after.");
    }

    #[test]
    fn an_install_that_did_not_start_says_to_start_it_from_the_start_menu() {
        // Arrange
        let root = PathBuf::from(r"C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop");

        // Act
        let started = installed_line(&Installed { root: root.clone(), started: true });
        let not_started = installed_line(&Installed { root, started: false });

        // Assert
        assert_eq!(started, r"StreamLoop is installed in C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop.");
        assert_eq!(not_started, r"StreamLoop is installed in C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop, but it did not start. Start it from the Start menu.");
    }
}
