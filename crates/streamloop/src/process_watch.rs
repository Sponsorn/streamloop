//! A process opened by PID, for a keeper that takes over a control process it did not start: it waits on it and
//! reads its exit code as it would its own child's.

use std::io;
use std::path::Path;
use std::time::Duration;

use crate::keeper::Running;

/// The process, opened with only the rights to wait on it and to read its image path and exit code.
pub struct Watched {
    handle: usize,
    pid: u32,
}

/// Opens `pid` only when its image is `expected_exe` (canonical paths, any case), so a reused PID is refused, not waited
/// on. Windows names a renamed exe's image by its new name, so a process running from `streamloop.exe.old` is refused.
#[cfg(windows)]
pub fn open_process(pid: u32, expected_exe: &Path) -> io::Result<Watched> {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
    // SAFETY: no pointers; a null handle is checked before use.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let watched = Watched { handle: handle as usize, pid };
    let image = watched.image()?;
    if !streamloop_control::autostart_store::same_path(&image, expected_exe) {
        let why = format!("process {pid} runs {}, not {}", image.display(), expected_exe.display());
        return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    }
    Ok(watched)
}

#[cfg(not(windows))]
pub fn open_process(pid: u32, expected_exe: &Path) -> io::Result<Watched> {
    let why = format!("process {pid} cannot be watched as {} here", expected_exe.display());
    Err(io::Error::new(io::ErrorKind::Unsupported, why))
}

#[cfg(windows)]
impl Watched {
    fn raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.handle as windows_sys::Win32::Foundation::HANDLE
    }

    fn image(&self) -> io::Result<std::path::PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        use windows_sys::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_WIN32};
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` UTF-16 units; the call writes at most that many and sets `len` to what it wrote.
        if unsafe { QueryFullProcessImageNameW(self.raw(), PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(std::ffi::OsString::from_wide(&buf[..len as usize]).into())
    }
}

impl Running for Watched {
    fn pid(&self) -> u32 {
        self.pid
    }

    #[cfg(windows)]
    fn wait(&mut self) -> Option<i32> {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
        let mut code = 0u32;
        // SAFETY: the handle stays open until this Watched is dropped, and `code` outlives the call.
        let read = unsafe { WaitForSingleObject(self.raw(), INFINITE) == WAIT_OBJECT_0 && GetExitCodeProcess(self.raw(), &mut code) != 0 };
        read.then_some(code as i32)
    }

    #[cfg(not(windows))]
    fn wait(&mut self) -> Option<i32> {
        None
    }

    #[cfg(windows)]
    fn wait_for(&mut self, timeout: Duration) -> Option<Option<i32>> {
        ended_within(self.raw(), timeout).then(|| self.wait())
    }

    #[cfg(not(windows))]
    fn wait_for(&mut self, _timeout: Duration) -> Option<Option<i32>> {
        Some(None)
    }
}

/// Waits up to `timeout` for the process behind `handle`; false only when it still runs then. A wait that fails counts
/// as an end, so the caller goes on to read the exit code, which fails the same way.
#[cfg(windows)]
pub fn ended_within(handle: windows_sys::Win32::Foundation::HANDLE, timeout: Duration) -> bool {
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};
    let ms = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1).min(INFINITE - 1);
    // SAFETY: the caller keeps the handle open for the call.
    unsafe { WaitForSingleObject(handle, ms) != WAIT_TIMEOUT }
}

#[cfg(windows)]
impl Drop for Watched {
    fn drop(&mut self) {
        // SAFETY: the handle is this Watched's own and is closed once, here.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.raw()) };
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Stdio;

    use super::*;

    fn system32() -> PathBuf {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32")
    }

    /// cmd.exe running `line`, with no window and no output.
    fn cmd(line: &str) -> std::process::Child {
        let mut c = streamloop_common::procs::command(system32().join("cmd.exe"));
        c.raw_arg(format!("/d /c \"{line}\"")).stdout(Stdio::null()).stderr(Stdio::null());
        c.spawn().unwrap()
    }

    #[test]
    fn adopt_refuses_a_pid_whose_image_is_not_this_installs_exe() {
        // Arrange: a PID that now belongs to another program
        let root = std::env::temp_dir().join(format!("sl-keeper-watch-{}", std::process::id()));
        let mut stranger = cmd("ping -n 30 127.0.0.1 >nul");

        // Act
        let opened = open_process(stranger.id(), &root.join("streamloop.exe"));
        streamloop_common::procs::kill_tree(stranger.id());
        let _ = stranger.wait();

        // Assert
        let refused = opened.err().expect("a stranger's PID is refused");
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{refused}");
        assert!(refused.to_string().to_lowercase().contains("cmd.exe"), "{refused}");
    }

    #[test]
    fn a_process_of_the_expected_exe_is_waited_on_and_its_exit_code_read() {
        // Arrange: the expected path in another case than Windows reports it
        let mut child = cmd("ping -n 2 127.0.0.1 >nul & exit 75");
        let expected = PathBuf::from(system32().join("CMD.EXE").to_string_lossy().to_uppercase());

        // Act
        let mut watched = open_process(child.id(), &expected).expect("cmd.exe is the expected exe");
        let code = watched.wait();

        // Assert
        assert_eq!(watched.pid(), child.id());
        assert_eq!(code, Some(75));
        let _ = child.wait();
    }

    #[test]
    fn a_watched_process_is_waited_on_for_at_most_the_timeout() {
        // Arrange: cmd.exe that exits 75 after about a second
        let child = cmd("ping -n 2 127.0.0.1 >nul & exit 75");
        let mut watched = open_process(child.id(), &system32().join("cmd.exe")).expect("cmd.exe is the expected exe");

        // Act
        let early = watched.wait_for(Duration::from_millis(50));
        let late = watched.wait_for(Duration::from_secs(30));

        // Assert
        assert_eq!((early, late), (None, Some(Some(75))));
    }

    #[test]
    fn a_pid_with_no_process_is_refused() {
        // Arrange: a PID that was taken and is free again, and an exe no process runs, so a reused PID is refused too
        let mut child = cmd("exit 0");
        let pid = child.id();
        child.wait().unwrap();
        drop(child);
        let nowhere = std::env::temp_dir().join(format!("sl-keeper-watch-none-{}", std::process::id())).join("streamloop.exe");

        // Act
        let opened = open_process(pid, &nowhere);

        // Assert
        assert!(opened.is_err());
    }

    #[test]
    fn a_process_whose_exe_was_renamed_to_old_while_it_runs_is_refused() {
        // Arrange: ping copied in as the install's exe, then renamed to `.old` as a landing renames it
        let dir = tempfile::Builder::new().prefix("sl-keeper-watch-renamed-").tempdir().unwrap();
        let exe = dir.path().join("streamloop.exe");
        std::fs::copy(system32().join("PING.EXE"), &exe).unwrap();
        let mut c = streamloop_common::procs::command(&exe);
        c.args(["-n", "30", "127.0.0.1"]).stdout(Stdio::null()).stderr(Stdio::null());
        let mut running = c.spawn().unwrap();
        let before = open_process(running.id(), &exe).map(|w| w.pid());
        std::fs::rename(&exe, dir.path().join("streamloop.exe.old")).unwrap();

        // Act
        let after = open_process(running.id(), &exe);
        let _ = running.kill();
        let _ = running.wait();

        // Assert
        assert_eq!(before.ok(), Some(running.id()), "the copy is accepted under its own name");
        let refused = after.err().expect("a process running from streamloop.exe.old is refused");
        assert!(refused.to_string().contains("streamloop.exe.old"), "{refused}");
    }
}
