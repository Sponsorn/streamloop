//! The install's `InstallEnv` on Windows as it is, and what it reads there: whether an install runs, the quit with its
//! wait for the keeper and the app, and the free space of a drive.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use streamloop_common::config;
use streamloop_common::instance::{self, NamedMutex};
use streamloop_common::paths::{same_path, Layout};
use streamloop_common::procs;

use super::{full_path, InstallEnv, InstallError};
use crate::autostart::{AutostartStore, Registry};
use crate::quit::{self, QuitError};
use crate::registration::Targets;

const DEFAULT_PORT: u16 = 7654;
/// How long a running install gets to stop: its control process's quit, then its keeper's exit.
const STOP_WAIT: Duration = Duration::from_secs(60);
/// How long the app of a quit install gets to let go of its lock before the new one starts.
const APP_EXIT_WAIT: Duration = Duration::from_secs(10);
const KEEPER_CHECK_EVERY: Duration = Duration::from_secs(1);
const APP_CHECK_EVERY: Duration = Duration::from_millis(250);

/// Windows as it is; the registration and autostart test switches move what it writes for test runs.
pub struct RealEnv {
    targets: Targets,
    autostart: Registry,
}

impl RealEnv {
    pub fn new() -> io::Result<RealEnv> {
        Ok(RealEnv { targets: Targets::from_env()?, autostart: Registry::from_env() })
    }

    /// `new` for an install: only the Start menu's folder can be missing there, which fails the install as
    /// `NoStartMenu`, with the full reason in the install's log.
    pub fn for_install() -> Result<RealEnv, InstallError> {
        RealEnv::new().map_err(|e| {
            super::log_before_install(&format!("The Start menu folder could not be found ({e})."));
            InstallError::NoStartMenu
        })
    }
}

impl InstallEnv for RealEnv {
    fn free_bytes(&self, dir: &Path) -> io::Result<u64> {
        free_bytes(dir)
    }

    fn targets(&self) -> Targets {
        self.targets.clone()
    }

    fn autostart(&self) -> &dyn AutostartStore {
        &self.autostart
    }

    fn running(&self, root: &Path) -> bool {
        running(root)
    }

    fn quit(&self, root: &Path) -> Result<(), QuitError> {
        quit_and_wait(root)
    }

    fn app_runs(&self, root: &Path) -> bool {
        app_holds_lock(root)
    }

    fn start_installed(&self, root: &Path) -> io::Result<()> {
        detach(root, &["ui".as_ref()])
    }

    fn start_keeper(&self, root: &Path) -> io::Result<()> {
        detach(root, &["keeper".as_ref(), "--root".as_ref(), root.as_os_str()])
    }
}

/// Runs `ROOT\streamloop.exe detach ARGS`, which starts its target with no living parent and exits.
fn detach(root: &Path, args: &[&OsStr]) -> io::Result<()> {
    let status = procs::command(Layout::new(root).exe).arg("detach").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
    if status.success() { Ok(()) } else { Err(io::Error::other(format!("streamloop.exe detach {} exited with {status}", args[0].to_string_lossy()))) }
}

fn port_of(root: &Path) -> u16 {
    config::read_port(&Layout::new(root).config).unwrap_or(DEFAULT_PORT)
}

pub(super) fn app_holds_lock(root: &Path) -> bool {
    NamedMutex::exists(&instance::names(Some(root)).app)
}

fn keeper_holds(root: &Path) -> bool {
    NamedMutex::exists(&instance::names(Some(root)).keeper)
}

/// The install's port answers on `/api/status`, unless the process answering runs from another folder (another
/// install on the same port), or its keeper holds its mutex.
pub fn running(root: &Path) -> bool {
    let port = port_of(root);
    keeper_holds(root) || (status_answers(port) && !port_held_elsewhere(root, port))
}

pub(super) fn status_answers(port: u16) -> bool {
    let Ok(client) = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(2)).build() else { return false };
    client.get(format!("http://127.0.0.1:{port}/api/status")).send().is_ok_and(|r| r.status().is_success())
}

/// True only when the process listening on `port` is known to run from outside `root`.
fn port_held_elsewhere(root: &Path, port: u16) -> bool {
    let Some(image) = procs::pid_on_port(port).and_then(image_path) else { return false };
    image.parent().is_some_and(|dir| !same_path(dir, root))
}

/// Quits the install at `root` as the app's Quit does, with a minute for its keeper and 10 s for its app to let go.
pub fn quit_and_wait(root: &Path) -> Result<(), QuitError> {
    quit_install(root, STOP_WAIT, APP_EXIT_WAIT)
}

/// Quits the control process until the keeper lets go of its mutex (a keeper's restart is quit in turn), then gives
/// the app `app_wait` to let go of its lock. After the first quit was taken, any failure counts as slow, not refused.
pub(super) fn quit_install(root: &Path, stop_wait: Duration, app_wait: Duration) -> Result<(), QuitError> {
    let port = port_of(root);
    let names = instance::names(Some(root));
    let deadline = Instant::now() + stop_wait;
    let mut taken = false;
    loop {
        if port_held_elsewhere(root, port) {
            quit::signal_quit(root);
        } else {
            if let Err(e) = quit::quit_within(root, port, stop_wait) {
                return Err(failed_quit(e, taken));
            }
        }
        taken = true;
        if !NamedMutex::exists(&names.keeper) {
            break;
        }
        if Instant::now() >= deadline {
            return Err(quit::did_not_stop());
        }
        std::thread::sleep(KEEPER_CHECK_EVERY);
    }
    let app_deadline = Instant::now() + app_wait;
    while NamedMutex::exists(&names.app) && Instant::now() < app_deadline {
        std::thread::sleep(APP_CHECK_EVERY);
    }
    Ok(())
}

/// A quit that fails once an earlier one in the same wait was taken: the install did not stop in time, whatever the
/// later refusal says, such as the 409 of the control process its keeper started again.
pub(super) fn failed_quit(e: QuitError, taken: bool) -> QuitError {
    if taken { quit::did_not_stop() } else { e }
}

/// Free space for this user on the drive of `dir`, read at the nearest folder above it that exists.
#[cfg(windows)]
pub fn free_bytes(dir: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let full = full_path(dir);
    let existing = full.ancestors().find(|d| d.is_dir()).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no folder of {} exists", full.display())))?;
    let wide: Vec<u16> = existing.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut available = 0u64;
    // SAFETY: `wide` is a NUL-terminated path that outlives the call; the two totals it does not need are null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(not(windows))]
pub fn free_bytes(_dir: &Path) -> io::Result<u64> {
    let _ = full_path;
    Err(io::Error::new(io::ErrorKind::Unsupported, "free space is only read on Windows"))
}

/// The exe a process runs from; `None` when it cannot be opened.
#[cfg(windows)]
fn image_path(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: the handle is checked before use and closed after it; `buf` holds `len` UTF-16 units.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        (ok != 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..len as usize])))
    }
}

#[cfg(not(windows))]
fn image_path(_pid: u32) -> Option<PathBuf> {
    None
}
