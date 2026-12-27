//! The one place a child process is built. Nothing else calls `Command::new` (`repo_guards.rs`).
//! Also the process-tree and port lookups the supervisor and the control process share.

use std::process::{Command, Stdio};

/// Children start outside the install folder (2.x spawn-cwd rule).
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(program);
    c.current_dir(std::env::temp_dir()).stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// Whether Windows' application control refused to run the program. The codes are the policy violation
/// Smart App Control gives and its reputation verdicts.
pub fn blocked_by_windows(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(4551 | 4556..=4559 | 4580..=4582))
}

/// Why a program did not start, as the timeline, Discord and the update banner show it. Windows words a
/// block in the PC's own language and never names Smart App Control.
pub fn start_error(e: &std::io::Error) -> String {
    if blocked_by_windows(e) {
        return "Windows blocked it. This is usually Smart App Control (Windows Security, App & browser control).".into();
    }
    e.to_string()
}

/// Keeps `handle` out of every child this process starts from now on.
#[cfg(windows)]
pub fn keep_from_children(handle: std::os::windows::io::RawHandle) {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    // SAFETY: only the handle's inherit flag changes; a null or invalid handle makes the call fail, and
    // that leaves nothing to keep.
    unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
}

/// Keeps this process's stdin, stdout and stderr out of its children. A child that outlives it, such as
/// the supervisor `launch` starts, would otherwise hold its console or the file its output went to.
/// A child given `Stdio::inherit` still gets them, through a copy made for that child.
#[cfg(windows)]
pub fn keep_std_handles_from_children() {
    use std::os::windows::io::AsRawHandle;
    keep_from_children(std::io::stdin().as_raw_handle());
    keep_from_children(std::io::stdout().as_raw_handle());
    keep_from_children(std::io::stderr().as_raw_handle());
}

#[cfg(not(windows))]
pub fn keep_std_handles_from_children() {}

/// (pid, parent pid) of every process, from one snapshot; empty when the snapshot fails.
#[cfg(windows)]
fn processes() -> Vec<(u32, u32)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    let mut pairs = Vec::new();
    // SAFETY: the snapshot handle is checked and closed, and the entry is zeroed with its size set as the API requires.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return pairs;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut entry) != 0;
        while more {
            pairs.push((entry.th32ProcessID, entry.th32ParentProcessID));
            more = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
    }
    pairs
}

/// `root` and its descendants among `pairs` (pid, parent pid), each with the handle and start time `open` gives. Windows
/// reuses pids, so a process older than its parent, or newer than the snapshot at `taken`, is another program.
#[cfg(any(windows, test))]
fn family<H>(root: u32, pairs: &[(u32, u32)], taken: u64, mut open: impl FnMut(u32) -> Option<(H, u64)>) -> Vec<(u32, H, u64)> {
    let mut out: Vec<(u32, H, u64)> = open(root).map(|(h, started)| (root, h, started)).into_iter().collect();
    let mut i = 0;
    while i < out.len() {
        let (parent, _, parent_started) = out[i];
        for &(pid, _) in pairs.iter().filter(|(c, p)| *p == parent && *c != parent) {
            if out.iter().any(|(seen, ..)| *seen == pid) {
                continue;
            }
            if let Some((h, started)) = open(pid).filter(|(_, started)| (parent_started..=taken).contains(started)) {
                out.push((pid, h, started));
            }
        }
        i += 1;
    }
    out
}

/// `root` and its descendants, opened with `access`. The handles keep their pids from being reused.
#[cfg(windows)]
fn open_family(root: u32, access: u32) -> Vec<(u32, std::os::windows::io::OwnedHandle)> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    const ZERO: FILETIME = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let ticks = |t: FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
    let pairs = processes();
    let mut taken = ZERO;
    // SAFETY: the call only writes `taken`.
    unsafe { GetSystemTimePreciseAsFileTime(&mut taken) };
    let open = |pid| {
        // SAFETY: the handle is checked before `OwnedHandle` takes it, and lives through the call that reads its times.
        unsafe {
            let h = OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let h = OwnedHandle::from_raw_handle(h);
            let (mut started, mut exited, mut kernel, mut user) = (ZERO, ZERO, ZERO, ZERO);
            let ok = GetProcessTimes(h.as_raw_handle(), &mut started, &mut exited, &mut kernel, &mut user);
            (ok != 0).then(|| (h, ticks(started)))
        }
    };
    family(root, &pairs, ticks(taken), open).into_iter().map(|(pid, h, _)| (pid, h)).collect()
}

/// `root` and its descendants; an `ffmpeg` on PATH can be a shim whose child is the real one. Empty when `root` is
/// gone.
#[cfg(windows)]
pub fn tree(root: u32) -> Vec<u32> {
    open_family(root, 0).into_iter().map(|(pid, _)| pid).collect()
}

/// Ends a process and every process under it.
#[cfg(windows)]
pub fn kill_tree(pid: u32) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{TerminateProcess, PROCESS_TERMINATE};
    for (_, process) in open_family(pid, PROCESS_TERMINATE) {
        // SAFETY: `process` owns the handle for the whole call.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
    }
}

#[cfg(not(windows))]
pub fn kill_tree(pid: u32) {
    let _ = command("kill").args(["-9", &pid.to_string()]).status();
}

/// The pid listening on 127.0.0.1:`port` or on every address, from the TCP table.
#[cfg(windows)]
pub fn pid_on_port(port: u16) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER};
    const AF_INET: u32 = 2;
    const NO_ERROR: u32 = 0;
    const ROW_WORDS: usize = std::mem::size_of::<MIB_TCPROW_OWNER_PID>() / 4;
    let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
    let mut size = 0u32;
    // The first call reports the size; the table can grow before the next, which then reports it again.
    for _ in 0..4 {
        let mut buf = vec![0u32; (size as usize).div_ceil(4).max(1)];
        // SAFETY: `buf` holds at least `size` bytes, aligned for the table's u32 fields; the call writes
        // no more than `size` bytes and sets `size` to what it needs when that is too small.
        let rc = unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0) };
        if rc != NO_ERROR {
            continue;
        }
        let count = (buf[0] as usize).min((buf.len() - 1) / ROW_WORDS);
        // SAFETY: on success the buffer holds the entry count followed by that many rows; `count` is
        // capped to the rows that fit in `buf`.
        let rows = unsafe { std::slice::from_raw_parts(buf.as_ptr().add(1).cast::<MIB_TCPROW_OWNER_PID>(), count) };
        return rows
            .iter()
            .find(|r| u16::from_be((r.dwLocalPort & 0xffff) as u16) == port && (r.dwLocalAddr == loopback || r.dwLocalAddr == 0))
            .map(|r| r.dwOwningPid);
    }
    None
}

#[cfg(not(windows))]
pub fn pid_on_port(_port: u16) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn a_program_windows_blocked_is_reported_in_plain_words() {
        for code in [4551, 4556, 4557, 4558, 4559, 4580, 4581, 4582] {
            // Arrange
            let blocked = std::io::Error::from_raw_os_error(code);
            // Act
            let text = start_error(&blocked);
            // Assert
            assert_eq!(text, "Windows blocked it. This is usually Smart App Control (Windows Security, App & browser control).", "code {code}");
        }
    }

    #[test]
    fn any_other_start_error_keeps_the_text_windows_gives() {
        for code in [2, 5, 4550] {
            // Arrange
            let other = std::io::Error::from_raw_os_error(code);
            // Act
            let text = start_error(&other);
            // Assert
            assert_eq!(text, other.to_string());
        }
    }

    #[test]
    fn child_starts_in_the_temp_folder() {
        // Arrange
        let c = command("whatever");
        // Act
        let cwd = c.get_current_dir().map(|p| p.to_path_buf());
        // Assert
        assert_eq!(cwd, Some(std::env::temp_dir()));
    }

    #[cfg(windows)]
    #[test]
    fn finds_the_pid_listening_on_a_local_port() {
        // Arrange
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Act
        let pid = pid_on_port(port);
        // Assert
        assert_eq!(pid, Some(std::process::id()));
    }

    #[cfg(windows)]
    #[test]
    fn finds_no_pid_on_a_port_nothing_listens_on() {
        // Arrange
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        // Act
        let pid = pid_on_port(port);
        // Assert
        assert_eq!(pid, None);
    }

    /// The pids `family` finds under 10 in a snapshot taken at 100, from (pid, parent pid, start time).
    fn family_of_10(processes: &[(u32, u32, u64)]) -> Vec<u32> {
        let pairs: Vec<(u32, u32)> = processes.iter().map(|(pid, parent, _)| (*pid, *parent)).collect();
        let open = |pid| processes.iter().find(|(p, ..)| *p == pid).map(|(.., started)| ((), *started));
        family(10, &pairs, 100, open).into_iter().map(|(pid, ..)| pid).collect()
    }

    #[test]
    fn a_family_is_the_process_with_its_children_and_theirs() {
        assert_eq!(family_of_10(&[(1, 0, 1), (10, 1, 50), (11, 10, 50), (12, 11, 60), (13, 1, 60)]), [10, 11, 12]);
    }

    #[test]
    fn a_program_whose_gone_parent_had_the_same_pid_is_no_family() {
        // Arrange: 20 and its child 21 ran before 10 got the pid of 20's gone parent, and 30 before 11 got its parent's
        let processes = [(20, 10, 5), (21, 20, 6), (30, 11, 55), (10, 1, 50), (11, 10, 60)];

        // Act
        let family = family_of_10(&processes);

        // Assert
        assert_eq!(family, [10, 11]);
    }

    #[test]
    fn a_program_that_took_a_childs_pid_after_the_snapshot_is_no_family() {
        assert_eq!(family_of_10(&[(10, 1, 50), (11, 10, 101)]), [10]);
    }

    #[test]
    fn a_process_that_cannot_be_opened_has_no_family() {
        assert_eq!(family(10, &[(11, 10)], 100, |_| None::<((), u64)>).len(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn kill_tree_ends_a_process_and_its_children() {
        use std::time::Duration;
        // Arrange: cmd.exe running ping, which is cmd's child
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let ping = system.join("PING.EXE").to_string_lossy().into_owned();
        let mut cmd = command(system.join("cmd.exe"));
        cmd.args(["/c", ping.as_str(), "-n", "30", "127.0.0.1"]).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let mut started = Vec::new();
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            let now = tree(child.id());
            if now.len() > 1 && now == started {
                break;
            }
            started = now;
        }
        assert!(started.len() > 1, "cmd started no child");
        // Act
        kill_tree(child.id());
        // Assert
        assert!(!child.wait().unwrap().success());
        let gone = (0..40).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            let all = processes();
            started.iter().all(|pid| !all.iter().any(|(p, _)| p == pid))
        });
        assert!(gone, "{started:?} still run");
    }

    #[cfg(windows)]
    #[test]
    fn kill_tree_ends_the_child_of_a_process_that_has_exited() {
        use std::time::Duration;
        // Arrange: cmd.exe that starts a ping and exits; `child` still holds cmd's pid
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let ping = system.join("PING.EXE").to_string_lossy().into_owned();
        let mut cmd = command(system.join("cmd.exe"));
        cmd.args(["/c", "start", "/b", ping.as_str(), "-n", "30", "127.0.0.1"]).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        child.wait().unwrap();
        let started = tree(child.id());

        // Act
        kill_tree(child.id());

        // Assert
        assert!(started.len() > 1, "cmd left no child");
        let gone = (0..40).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            !processes().iter().any(|(p, _)| started[1..].contains(p))
        });
        assert!(gone, "{started:?} still run");
    }

    #[cfg(windows)]
    #[test]
    fn a_child_does_not_hold_a_file_kept_from_children() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
        const FILE_SHARE_READ: u32 = 1;
        // Arrange: a log opened as cmd's `>>` opens it, shared for reading only, through an inheritable handle
        let dir = std::env::temp_dir().join(format!("sl-common-procs-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("console.log");
        let file = std::fs::OpenOptions::new().create(true).append(true).share_mode(FILE_SHARE_READ).open(&log).unwrap();
        // SAFETY: `file` owns the handle for the whole call; only its inherit flag changes.
        unsafe { SetHandleInformation(file.as_raw_handle(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let mut cmd = command(system.join("PING.EXE"));
        cmd.args(["-n", "5", "127.0.0.1"]).stdout(Stdio::null()).stderr(Stdio::null());
        // Act
        keep_from_children(file.as_raw_handle());
        let mut child = cmd.spawn().unwrap();
        drop(file);
        let reopened = std::fs::OpenOptions::new().append(true).open(&log);
        let _ = child.kill();
        let _ = child.wait();
        // Assert
        assert!(reopened.is_ok(), "the child still holds the log: {:?}", reopened.err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
