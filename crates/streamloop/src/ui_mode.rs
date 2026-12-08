//! `streamloop.exe ui`: the window. Argument parsing, the working folder and the panic log live here; the window is `streamloop_ui`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::cmp::Ordering;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use streamloop_common::paths::{install_root, same_path, Layout};
use streamloop_common::version::{compare_versions, strip_v, VERSION};
use streamloop_common::procs;
use streamloop_install::registration::{registered_root, Targets};
use streamloop_ui::install_window::{open_exe, RealInstaller, OPENED_BY_INSTALLER};
use streamloop_ui::{ui_log, InstallerOptions, UiOptions};

const USAGE: &str = "Usage: streamloop.exe ui [--root DIR] [--port N] [--tray] [--follow V]";
const EXIT_USAGE: i32 = 64;

#[derive(Debug, PartialEq)]
pub struct UiArgs {
    pub root: Option<PathBuf>,
    pub port: Option<u16>,
    pub tray: bool,
    pub follow: Option<String>,
}

/// `--root DIR`, `--port N` (N above 0), `--tray` and `--follow V`, in any order; anything else is the usage line.
pub fn parse_ui_args(args: &[String]) -> Result<UiArgs, String> {
    let mut parsed = UiArgs { root: None, port: None, tray: false, follow: None };
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let mut value = || rest.next().ok_or_else(|| USAGE.to_string());
        match flag.as_str() {
            "--root" => parsed.root = Some(PathBuf::from(value()?)),
            "--port" => parsed.port = Some(value()?.parse().ok().filter(|&p| p != 0).ok_or_else(|| USAGE.to_string())?),
            "--tray" => parsed.tray = true,
            "--follow" => parsed.follow = Some(value()?.clone()),
            _ => return Err(USAGE.into()),
        }
    }
    Ok(parsed)
}

/// Runs the window: 0 when it closes, 64 for bad arguments.
pub fn ui_main(args: Vec<String>) -> i32 {
    let exe_dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    let parsed = parse_ui_args(&args);
    let flag = parsed.as_ref().ok().and_then(|a| a.root.clone());
    let root = exe_dir.as_deref().and_then(|dir| {
        let env_root = std::env::var_os("STREAMLOOP_ROOT").filter(|v| !v.is_empty()).map(PathBuf::from);
        install_root(flag.as_deref(), dir, env_root.as_deref()).ok()
    });
    // Before the working folder moves: the lock names, the START.bat check and `detach` all take this path.
    let root = root.map(|r| full_path(r.dir));
    let log_dir = match (&root, &exe_dir) {
        (Some(root), _) => Some(Layout::new(root).app_logs),
        (None, Some(dir)) => Some(dir.clone()),
        (None, None) => None,
    };
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(usage) => {
            if let Some(dir) = &log_dir {
                ui_log::append(dir, &usage);
            }
            return EXIT_USAGE;
        }
    };
    if let Some(dir) = exe_dir {
        // A browser opened for a link starts here, so it never holds a folder inside the install.
        let _ = std::env::set_current_dir(&dir);
    }
    if let Some(dir) = log_dir.clone() {
        log_panics(dir);
    }
    if root.is_none() {
        return outside_an_install(&parsed, log_dir.as_deref());
    }
    streamloop_ui::run(UiOptions {
        root,
        port: parsed.port,
        tray: parsed.tray,
        follow: parsed.follow,
        log_dir,
    });
    0
}

/// What a start outside an install finds.
#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    /// An install of this version or a newer one is registered: start it.
    OpenInstalled(PathBuf),
    /// An older one is registered, with its version (empty when nothing could tell it).
    InstallOver { installed: String, root: PathBuf },
    Fresh,
}

/// `registered` is the root and the version the caller found for it. A version that compares equal but is written
/// differently (`3.3.0-rc.1` against `3.3.0-rc.2`) is not the same build, so it counts as older.
pub fn entry(own_version: &str, registered: Option<(PathBuf, String)>) -> Entry {
    match registered {
        None => Entry::Fresh,
        Some((root, installed)) if is_as_new(&installed, own_version) => Entry::OpenInstalled(root),
        Some((root, installed)) => Entry::InstallOver { installed, root },
    }
}

fn is_as_new(installed: &str, own: &str) -> bool {
    match compare_versions(installed, own) {
        Ordering::Greater => true,
        Ordering::Equal => strip_v(installed) == strip_v(own),
        Ordering::Less => false,
    }
}

/// `entry`, except that it never starts an install that cannot start itself: this very exe, a folder with no
/// `app\` beside its exe (it would find no root, read the same registration and start itself again), or any
/// start that an earlier start of this exe made (`opened_by_installer`). Those get the window, which offers to
/// install into the registered folder.
pub fn guarded_entry(
    own_version: &str,
    registered: Option<(PathBuf, String)>,
    self_exe: &Path,
    opened_by_installer: bool,
    has_app_dir: &dyn Fn(&Path) -> bool,
) -> Entry {
    let installed = registered.as_ref().map(|(_, version)| version.clone());
    match (entry(own_version, registered), installed) {
        (Entry::OpenInstalled(root), Some(installed))
            if opened_by_installer || same_path(&Layout::new(&root).exe, self_exe) || !has_app_dir(&root) =>
        {
            Entry::InstallOver { installed, root }
        }
        (other, _) => other,
    }
}

/// The first line of what `streamloop.exe --version` printed.
pub fn first_line(output: &[u8]) -> Option<String> {
    let line = String::from_utf8_lossy(output).lines().next()?.trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// The installed exe's own version, else the registry's `DisplayVersion`; empty when neither is known.
pub fn installed_version(root: &Path, display_version: &str, ask_exe: &dyn Fn(&Path) -> Option<String>) -> String {
    ask_exe(root).unwrap_or_else(|| display_version.to_string())
}

const VERSION_WAIT: Duration = Duration::from_secs(10);

/// Runs `ROOT\streamloop.exe --version`; none when it cannot start, fails or takes over 10 s.
fn ask_exe_version(root: &Path) -> Option<String> {
    let mut child = procs::command(Layout::new(root).exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + VERSION_WAIT;
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let mut output = Vec::new();
    child.stdout.take()?.read_to_end(&mut output).ok()?;
    status.success().then(|| first_line(&output)).flatten()
}

/// An autostart or an update's follow start must never open an installer.
pub fn opens_no_window_without_a_root(args: &UiArgs) -> bool {
    args.tray || args.follow.is_some()
}

/// `streamloop.exe` outside an install: opens the registered install when it is as new as this exe, else the
/// install window.
fn outside_an_install(args: &UiArgs, log_dir: Option<&Path>) -> i32 {
    if opens_no_window_without_a_root(args) {
        if let Some(dir) = log_dir {
            ui_log::append(dir, &ui_log::stamped("Started outside an install with --tray or --follow, so no window was opened."));
        }
        return 0;
    }
    let registered = Targets::from_env()
        .ok()
        .and_then(|targets| registered_root(&targets))
        .map(|(root, display)| {
            let version = installed_version(&root, &display, &ask_exe_version);
            (root, version)
        });
    let Ok(self_exe) = std::env::current_exe() else { return 1 };
    let opened_by_installer = std::env::var_os(OPENED_BY_INSTALLER).is_some();
    let over = match guarded_entry(VERSION, registered, &self_exe, opened_by_installer, &|root| Layout::new(root).app_dir.is_dir()) {
        Entry::OpenInstalled(root) => {
            if !open_exe(&root) {
                if let Some(dir) = log_dir {
                    ui_log::append(dir, &ui_log::stamped(&format!("The installed StreamLoop in {} could not be started.", root.display())));
                }
                return 1;
            }
            return 0;
        }
        Entry::InstallOver { installed, root } => Some((installed, root)),
        Entry::Fresh => None,
    };
    streamloop_ui::run_installer(InstallerOptions {
        own_version: VERSION.to_string(),
        self_exe,
        default_dir: streamloop_install::cli::default_dir(std::env::var_os("LOCALAPPDATA").as_deref()),
        over,
        installer: Arc::new(RealInstaller),
    });
    0
}

/// `dir` from the current folder, with no trailing separator, so `C:\SL\` and `C:\SL` name one install.
pub(crate) fn full_path(dir: PathBuf) -> PathBuf {
    std::path::absolute(&dir).unwrap_or(dir).components().collect()
}

fn log_panics(dir: PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ui_log::append(&dir, &ui_log::stamped(&info.to_string()));
        default_hook(info);
    }));
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn takes_no_arguments() {
        // Arrange
        let none = args(&[]);

        // Act
        let parsed = parse_ui_args(&none).unwrap();

        // Assert
        assert_eq!(parsed, UiArgs { root: None, port: None, tray: false, follow: None });
    }

    #[test]
    fn takes_root_port_tray_and_follow_in_any_order() {
        // Arrange
        let one = args(&["--root", "C:\\SL", "--port", "8123", "--tray", "--follow", "3.2.0"]);
        let other = args(&["--follow", "3.2.0", "--tray", "--port", "8123", "--root", "C:\\SL"]);

        // Act
        let (a, b) = (parse_ui_args(&one).unwrap(), parse_ui_args(&other).unwrap());

        // Assert
        let expected = UiArgs {
            root: Some(PathBuf::from("C:\\SL")),
            port: Some(8123),
            tray: true,
            follow: Some("3.2.0".into()),
        };
        assert_eq!(a, expected);
        assert_eq!(b, expected);
    }

    #[test]
    fn refuses_port_zero_and_unknown_flags() {
        for bad in [
            &["--port", "0"][..],
            &["--port", "abc"],
            &["--port", "70000"],
            &["--verbose"],
            &["8123"],
        ] {
            // Act
            let parsed = parse_ui_args(&args(bad));

            // Assert
            assert!(parsed.is_err(), "{bad:?}");
        }
    }

    #[test]
    fn refuses_a_flag_without_its_value() {
        for bad in [&["--root"][..], &["--port"], &["--follow"], &["--tray", "--port"]] {
            // Act
            let parsed = parse_ui_args(&args(bad));

            // Assert
            assert!(parsed.is_err(), "{bad:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_root_is_made_full_without_a_trailing_separator() {
        // Arrange
        let cwd = std::env::current_dir().unwrap();

        // Act
        let relative = full_path(PathBuf::from(r"dev\root"));
        let trailing = full_path(PathBuf::from(r"C:\SL\"));

        // Assert
        assert_eq!(relative, cwd.join("dev").join("root"));
        assert_eq!(trailing.as_os_str(), r"C:\SL");
    }

    const OLD: &str = r"C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop";

    fn registered(version: &str) -> Option<(PathBuf, String)> {
        Some((PathBuf::from(OLD), version.to_string()))
    }

    #[test]
    fn entry_opens_the_installed_app_when_it_is_the_same_version_or_newer() {
        for installed in ["3.3.0", "3.3.1", "3.4.0", "4.0.0"] {
            // Act
            let entry = entry("3.3.0", registered(installed));

            // Assert
            assert_eq!(entry, Entry::OpenInstalled(PathBuf::from(r"C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop")), "{installed}");
        }
    }

    #[test]
    fn entry_offers_to_install_over_an_older_install() {
        for installed in ["3.2.2", "3.3.0-rc.1", "3.3.0-dev", "3.1.0"] {
            // Act
            let entry = entry("3.3.0", registered(installed));

            // Assert
            assert_eq!(
                entry,
                Entry::InstallOver { installed: installed.into(), root: PathBuf::from(r"C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop") },
                "{installed}"
            );
        }
    }

    #[test]
    fn entry_offers_rc2_over_rc1() {
        // Act
        let entry = entry("3.3.0-rc.2", registered("3.3.0-rc.1"));

        // Assert
        assert!(matches!(entry, Entry::InstallOver { ref installed, .. } if installed == "3.3.0-rc.1"), "{entry:?}");
        assert!(matches!(super::entry("3.3.0-rc.1", registered("v3.3.0-rc.1")), Entry::OpenInstalled(_)), "the same rc is the same build");
    }

    fn guarded(self_exe: &str, marked: bool, has_app: bool) -> Entry {
        guarded_entry("3.3.0", registered("3.3.0"), Path::new(self_exe), marked, &|_| has_app)
    }

    #[test]
    fn a_registered_install_that_is_this_very_exe_is_offered_the_window_not_opened() {
        // Arrange
        let own = format!(r"{OLD}\streamloop.exe");

        // Act
        let entry = guarded(&own, false, true);

        // Assert
        assert!(matches!(entry, Entry::InstallOver { .. }), "{entry:?}");
    }

    #[test]
    fn a_registered_install_without_an_app_folder_is_offered_the_window_not_opened() {
        // Act
        let entry = guarded(r"C:\Users\Åsa Öberg\Downloads\streamloop.exe", false, false);

        // Assert
        assert!(matches!(entry, Entry::InstallOver { ref root, .. } if root == Path::new(OLD)), "{entry:?}");
    }

    #[test]
    fn a_start_marked_as_opened_by_the_installer_never_opens_an_install_again() {
        // Act
        let (marked, unmarked) = (guarded(r"C:\Downloads\streamloop.exe", true, true), guarded(r"C:\Downloads\streamloop.exe", false, true));

        // Assert
        assert!(matches!(marked, Entry::InstallOver { .. }), "{marked:?}");
        assert_eq!(unmarked, Entry::OpenInstalled(PathBuf::from(OLD)));
    }

    #[test]
    fn entry_is_fresh_without_a_registered_install() {
        // Act
        let entry = entry("3.3.0", None);

        // Assert
        assert_eq!(entry, Entry::Fresh);
    }

    #[test]
    fn an_install_whose_version_is_unknown_counts_as_older() {
        // Act
        let entry = entry("3.3.0", registered(""));

        // Assert
        assert!(matches!(entry, Entry::InstallOver { installed, .. } if installed.is_empty()));
    }

    #[test]
    fn the_installed_exe_says_its_version_and_the_registry_is_the_fallback() {
        // Arrange
        let root = PathBuf::from(r"C:\SL");
        let says = |_: &Path| Some("3.3.1".to_string());
        let silent = |_: &Path| None;

        // Act
        let from_exe = installed_version(&root, "3.0.0", &says);
        let from_registry = installed_version(&root, "3.0.0", &silent);
        let unknown = installed_version(&root, "", &silent);

        // Assert
        assert_eq!((from_exe.as_str(), from_registry.as_str(), unknown.as_str()), ("3.3.1", "3.0.0", ""));
    }

    #[test]
    fn a_version_line_is_the_first_line_of_the_output() {
        assert_eq!(first_line(b"3.3.0\r\nmore\r\n"), Some("3.3.0".to_string()));
        assert_eq!(first_line(b"  \r\n"), None);
        assert_eq!(first_line(b""), None);
    }

    #[test]
    fn a_tray_or_follow_start_without_a_root_opens_no_window() {
        // Arrange
        let plain = parse_ui_args(&args(&[])).unwrap();
        let tray = parse_ui_args(&args(&["--tray"])).unwrap();
        let follow = parse_ui_args(&args(&["--follow", "3.3.0"])).unwrap();

        // Act
        let quiet = (opens_no_window_without_a_root(&plain), opens_no_window_without_a_root(&tray), opens_no_window_without_a_root(&follow));

        // Assert
        assert_eq!(quiet, (false, true, true));
    }
}
