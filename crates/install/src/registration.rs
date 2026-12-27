//! The install's entry in Settings, Apps and its Start menu link. One install per Windows user is registered; an
//! entry that points at another install is never changed here.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use streamloop_common::paths::same_path;
use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{
    CoCreateInstance, CoIncrementMTAUsage, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{FOLDERID_Programs, IShellLinkW, SHGetKnownFolderPath, ShellLink, KF_FLAG_DEFAULT};

use crate::reg;

const REAL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\StreamLoop";
const LINK: &str = "StreamLoop.lnk";
const NAME: &str = "StreamLoop";

/// Where an install is registered: the Uninstall subkey of HKCU and the Start menu Programs folder.
#[derive(Clone, Debug)]
pub struct Targets {
    pub uninstall_key: String,
    pub start_menu_dir: PathBuf,
}

impl Targets {
    /// The real places, unless `STREAMLOOP_TEST_UNINSTALL_KEY` (an HKCU subkey) or `STREAMLOOP_TEST_START_MENU_DIR`
    /// names a stand-in. Only the environment is read, never `config.json`.
    pub fn from_env() -> io::Result<Targets> {
        let var = |name: &str| std::env::var(name).ok();
        Targets::from_vars(var("STREAMLOOP_TEST_UNINSTALL_KEY").as_deref(), var("STREAMLOOP_TEST_START_MENU_DIR").as_deref())
    }

    /// A value that is empty once its spaces and backslashes are trimmed counts as unset, so a stray `\` can never
    /// name the root of HKCU. Fails only when the real Start menu folder cannot be found.
    pub fn from_vars(uninstall_key: Option<&str>, start_menu_dir: Option<&str>) -> io::Result<Targets> {
        let (key, dir) = (set_key(uninstall_key), set_dir(start_menu_dir));
        Ok(Targets {
            uninstall_key: key.map(str::to_string).unwrap_or_else(|| REAL_KEY.to_string()),
            start_menu_dir: match dir {
                Some(dir) => PathBuf::from(dir),
                None => programs_folder()?,
            },
        })
    }
}

/// The switch's key without its spaces and backslashes; `None` when nothing is left.
fn set_key(value: Option<&str>) -> Option<&str> {
    value.map(|k| k.trim_matches(|c: char| c == '\\' || c.is_whitespace())).filter(|k| !k.is_empty())
}

fn set_dir(value: Option<&str>) -> Option<&str> {
    value.filter(|d| !d.trim().is_empty())
}

/// The warning for exactly one of the two test switches set, since the other then points at the user's real entry
/// or Start menu; `None` when both or neither is set. A blank value counts as unset, as in `from_vars`.
pub fn half_set_warning(uninstall_key: Option<&str>, start_menu_dir: Option<&str>) -> Option<&'static str> {
    match (set_key(uninstall_key).is_some(), set_dir(start_menu_dir).is_some()) {
        (true, false) => Some("STREAMLOOP_TEST_UNINSTALL_KEY is set without STREAMLOOP_TEST_START_MENU_DIR: the Start menu link goes to the user's own Start menu"),
        (false, true) => Some("STREAMLOOP_TEST_START_MENU_DIR is set without STREAMLOOP_TEST_UNINSTALL_KEY: the entry goes to the user's own Settings, Apps"),
        _ => None,
    }
}

/// The user's Start menu Programs folder.
fn programs_folder() -> io::Result<PathBuf> {
    // SAFETY: the call returns a COM-allocated, NUL-terminated string that is freed once it is copied.
    let known = unsafe {
        SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None).ok().map(|p| {
            let path = p.to_string();
            CoTaskMemFree(Some(p.0.cast()));
            path
        })
    };
    match known {
        Some(Ok(path)) => Ok(PathBuf::from(path)),
        _ => programs_fallback(std::env::var_os("APPDATA")),
    }
}

/// The Programs folder from `%APPDATA%`, which must be an absolute path: a relative one would put the link under
/// the working folder.
fn programs_fallback(appdata: Option<OsString>) -> io::Result<PathBuf> {
    match appdata.map(PathBuf::from).filter(|p| p.is_absolute()) {
        Some(appdata) => Ok(appdata.join("Microsoft").join("Windows").join("Start Menu").join("Programs")),
        None => Err(io::Error::new(io::ErrorKind::NotFound, "the Start menu folder could not be found")),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refresh {
    /// There was no entry, or one whose install is gone: this root is registered now.
    Registered,
    /// The entry points at this root: its version and size were rewritten.
    Updated,
    /// The entry points at another install and stays as it was.
    OtherInstall,
}

fn exe_of(root: &Path) -> PathBuf {
    root.join("streamloop.exe")
}

/// `"ROOT\streamloop.exe" uninstall`, as the text a person or a log reads; the registry gets the lossless form.
pub fn uninstall_string(root: &Path) -> String {
    uninstall_command(root, "").to_string_lossy().into_owned()
}

fn uninstall_command(root: &Path, extra: &str) -> OsString {
    let mut text = OsString::from("\"");
    text.push(exe_of(root));
    text.push("\" uninstall");
    text.push(extra);
    text
}

/// Size of everything under `root` except `data\`, in whole KB rounded up.
pub fn install_size_kb(root: &Path) -> u64 {
    fn walk(dir: &Path, top: bool) -> u64 {
        let mut bytes = 0;
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                if !(top && entry.file_name().eq_ignore_ascii_case("data")) {
                    bytes += walk(&entry.path(), false);
                }
            } else {
                bytes += meta.len();
            }
        }
        bytes
    }
    walk(root, true).div_ceil(1024)
}

/// Writes the link and then the entry, so a failure leaves no entry and the next start tries again; a link already
/// written stays and is overwritten then.
pub fn register(t: &Targets, root: &Path, version: &str, size_kb: u64) -> io::Result<()> {
    register_link(t, root)?;
    register_entry(t, root, version, size_kb)
}

/// The first half of `register`: `StreamLoop.lnk` in the Start menu folder, which is made when missing.
pub fn register_link(t: &Targets, root: &Path) -> io::Result<()> {
    std::fs::create_dir_all(&t.start_menu_dir)?;
    write_link(&t.start_menu_dir.join(LINK), &exe_of(root), root)
}

/// The second half of `register`: every value of the entry in Settings, Apps.
pub fn register_entry(t: &Targets, root: &Path, version: &str, size_kb: u64) -> io::Result<()> {
    write_values(t, root, version, size_kb)
}

/// Every value of the entry, one at a time, so a process that exits midway leaves it partial; `refresh` completes it.
fn write_values(t: &Targets, root: &Path, version: &str, size_kb: u64) -> io::Result<()> {
    let exe = exe_of(root);
    let key = t.uninstall_key.as_str();
    reg::set_string(key, "DisplayName", NAME)?;
    reg::set_string(key, "DisplayVersion", version)?;
    reg::set_string(key, "Publisher", NAME)?;
    reg::set_os_string(key, "DisplayIcon", exe.as_os_str())?;
    reg::set_os_string(key, "InstallLocation", root.as_os_str())?;
    reg::set_os_string(key, "UninstallString", &uninstall_command(root, ""))?;
    reg::set_os_string(key, "QuietUninstallString", &uninstall_command(root, " --quiet"))?;
    reg::set_dword(key, "NoModify", 1)?;
    reg::set_dword(key, "NoRepair", 1)?;
    set_size(key, size_kb)
}

fn set_size(key: &str, size_kb: u64) -> io::Result<()> {
    reg::set_dword(key, "EstimatedSize", u32::try_from(size_kb).unwrap_or(u32::MAX))
}

fn entry_root(t: &Targets) -> Option<PathBuf> {
    reg::get_os_string(&t.uninstall_key, "InstallLocation").ok().flatten().filter(|s| !s.is_empty()).map(PathBuf::from)
}

/// The root and `DisplayVersion` of the entry, when it exists and its `streamloop.exe` does.
pub fn registered_root(t: &Targets) -> Option<(PathBuf, String)> {
    let root = entry_root(t)?;
    if !exe_of(&root).is_file() {
        return None;
    }
    let version = reg::get_string(&t.uninstall_key, "DisplayVersion").ok().flatten().unwrap_or_default();
    Some((root, version))
}

/// What the control process does at every start outside dev mode: registers this root when no live entry exists,
/// rewrites every value (not the link) of an entry that points at it, and leaves another install's entry alone.
pub fn refresh(t: &Targets, root: &Path, version: &str, size_kb: u64) -> io::Result<Refresh> {
    match registered_root(t) {
        None => {
            register(t, root, version, size_kb)?;
            Ok(Refresh::Registered)
        }
        Some((entry, _)) if same_path(&entry, root) => {
            write_values(t, root, version, size_kb)?;
            Ok(Refresh::Updated)
        }
        Some(_) => Ok(Refresh::OtherInstall),
    }
}

/// Removes the entry and the link when the entry points at `root`; another install's, or none, stays as it is.
pub fn unregister(t: &Targets, root: &Path) -> io::Result<()> {
    match entry_root(t) {
        Some(entry) if same_path(&entry, root) => {}
        _ => return Ok(()),
    }
    match std::fs::remove_file(t.start_menu_dir.join(LINK)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    reg::delete_tree(&t.uninstall_key)
}

/// Keeps COM started for the caller: balanced with `CoUninitialize` only when this call started it, and left alone
/// when the thread started COM in another mode (the calls here work in either).
struct Com(bool);

impl Com {
    fn start() -> io::Result<Com> {
        hold_com()?;
        // SAFETY: plain COM initialisation of the calling thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            Ok(Com(false))
        } else {
            hr.ok().map_err(io::Error::other)?;
            Ok(Com(true))
        }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful `CoInitializeEx` of `Com::start`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Keeps COM running until the process exits: Windows' shell code aborts the process (0xc0000409) when `SetPath` on
/// one thread meets the last `CoUninitialize` on another.
fn hold_com() -> io::Result<()> {
    static HELD: OnceLock<windows::core::Result<()>> = OnceLock::new();
    // SAFETY: needs no COM on this thread; the cookie is dropped, so the hold is never released.
    HELD.get_or_init(|| unsafe { CoIncrementMTAUsage() }.map(|_| ())).clone().map_err(io::Error::other)
}

fn write_link(link: &Path, exe: &Path, root: &Path) -> io::Result<()> {
    let _com = Com::start()?;
    let fail = io::Error::other;
    // SAFETY: COM is started on this thread, and every string handed over lives through its call.
    unsafe {
        let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(fail)?;
        shell.SetPath(&HSTRING::from(exe.as_os_str())).map_err(fail)?;
        shell.SetWorkingDirectory(&HSTRING::from(root.as_os_str())).map_err(fail)?;
        shell.SetIconLocation(&HSTRING::from(exe.as_os_str()), 0).map_err(fail)?;
        shell.SetDescription(&HSTRING::from(NAME)).map_err(fail)?;
        shell.cast::<IPersistFile>().map_err(fail)?.Save(&HSTRING::from(link.as_os_str()), true).map_err(fail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reg;
    use crate::testing::TestTargets;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::core::{Interface, HSTRING};
    use windows::Win32::Foundation::S_FALSE;
    use windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoGetApartmentType, CoInitializeEx, CoUninitialize, IPersistFile, APTTYPE, APTTYPEQUALIFIER, APTTYPE_MTA, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    struct Link {
        target: String,
        working_dir: String,
        icon: String,
        arguments: String,
    }

    fn read_link(path: &Path) -> Link {
        fn text(fill: impl FnOnce(&mut [u16])) -> String {
            let mut buf = [0u16; 1024];
            fill(&mut buf);
            String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())])
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            shell.cast::<IPersistFile>().unwrap().Load(&HSTRING::from(path.as_os_str()), STGM_READ).unwrap();
            let mut find = WIN32_FIND_DATAW::default();
            let target = text(|b| shell.GetPath(b, &mut find, 0).unwrap());
            let working_dir = text(|b| shell.GetWorkingDirectory(b).unwrap());
            let arguments = text(|b| shell.GetArguments(b).unwrap());
            let mut index = 0;
            let icon = text(|b| shell.GetIconLocation(b, &mut index).unwrap());
            CoUninitialize();
            Link { target, working_dir, icon, arguments }
        }
    }

    /// A root with a `streamloop.exe`, under `name` in a temp folder.
    fn root(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let root = dir.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("streamloop.exe"), b"exe").unwrap();
        root
    }

    fn value(t: &Targets, name: &str) -> Option<String> {
        reg::get_string(&t.uninstall_key, name).unwrap()
    }

    fn link_path(t: &Targets) -> PathBuf {
        t.start_menu_dir.join("StreamLoop.lnk")
    }

    #[test]
    fn register_writes_every_value_and_the_link() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let t = &tt.targets;
        let root = root(&dir, "StreamLoop");
        let exe = root.join("streamloop.exe");

        // Act
        register(t, &root, "3.3.0", 1234).unwrap();

        // Assert
        assert_eq!(value(t, "DisplayName").as_deref(), Some("StreamLoop"));
        assert_eq!(value(t, "DisplayVersion").as_deref(), Some("3.3.0"));
        assert_eq!(value(t, "Publisher").as_deref(), Some("StreamLoop"));
        assert_eq!(value(t, "DisplayIcon"), Some(exe.display().to_string()));
        assert_eq!(value(t, "InstallLocation"), Some(root.display().to_string()));
        assert_eq!(value(t, "UninstallString"), Some(format!("\"{}\" uninstall", exe.display())));
        assert_eq!(value(t, "QuietUninstallString"), Some(format!("\"{}\" uninstall --quiet", exe.display())));
        assert_eq!(reg::get_dword(&t.uninstall_key, "NoModify").unwrap(), Some(1));
        assert_eq!(reg::get_dword(&t.uninstall_key, "NoRepair").unwrap(), Some(1));
        assert_eq!(reg::get_dword(&t.uninstall_key, "EstimatedSize").unwrap(), Some(1234));
        let link = read_link(&link_path(t));
        assert!(streamloop_common::paths::same_path(Path::new(&link.target), &exe), "link target {}", link.target);
        assert!(streamloop_common::paths::same_path(Path::new(&link.working_dir), &root), "link folder {}", link.working_dir);
        assert!(streamloop_common::paths::same_path(Path::new(&link.icon), &exe), "link icon {}", link.icon);
        assert_eq!(link.arguments, "");
    }

    #[test]
    fn the_uninstall_string_quotes_a_root_with_spaces_and_non_ascii() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let t = &tt.targets;
        let root = root(&dir, r"Åsa Öberg\AppData\Local\Programs\StreamLoop");

        // Act
        register(t, &root, "3.3.0", 1).unwrap();
        let text = uninstall_string(&root);

        // Assert
        assert_eq!(text, format!("\"{}\\streamloop.exe\" uninstall", root.display()));
        assert!(text.starts_with('"') && text.contains("Åsa Öberg"));
        assert_eq!(value(t, "UninstallString").as_deref(), Some(text.as_str()));
        assert_eq!(value(t, "InstallLocation"), Some(root.display().to_string()));
        assert_eq!(registered_root(t).map(|(r, _)| r), Some(root.clone()));
        let link = read_link(&link_path(t));
        assert!(streamloop_common::paths::same_path(Path::new(&link.target), &root.join("streamloop.exe")), "link target {}", link.target);
    }

    #[test]
    fn register_works_on_a_thread_that_already_started_com_another_way() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let root = root(&dir, "StreamLoop");
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap() };

        // Act
        let result = register(&tt.targets, &root, "3.3.0", 1);
        let still_started = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        unsafe {
            CoUninitialize();
            CoUninitialize();
        }

        // Assert
        result.unwrap();
        assert!(link_path(&tt.targets).is_file());
        assert_eq!(still_started, S_FALSE, "COM stayed started for the caller");
    }

    #[test]
    fn com_stays_started_in_the_process_once_a_link_was_written() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let root = root(&dir, "StreamLoop");

        // Act
        register(&tt.targets, &root, "3.3.0", 1).unwrap();
        let apartment = std::thread::spawn(|| {
            let (mut kind, mut qualifier) = (APTTYPE::default(), APTTYPEQUALIFIER::default());
            unsafe { CoGetApartmentType(&mut kind, &mut qualifier) }.map(|()| kind)
        });

        // Assert: a thread that started no COM of its own still has the process's
        assert_eq!(apartment.join().unwrap(), Ok(APTTYPE_MTA));
    }

    #[test]
    fn refresh_registers_when_there_is_no_entry() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let t = &tt.targets;
        let root = root(&dir, "StreamLoop");

        // Act
        let outcome = refresh(t, &root, "3.3.0", 10).unwrap();

        // Assert
        assert_eq!(outcome, Refresh::Registered);
        assert_eq!(registered_root(t), Some((root, "3.3.0".to_string())));
        assert!(link_path(t).is_file());
    }

    #[test]
    fn refresh_updates_the_version_and_size_of_its_own_entry() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let t = &tt.targets;
        let root = root(&dir, "StreamLoop");
        register(t, &root, "3.3.0", 10).unwrap();
        std::fs::remove_file(link_path(t)).unwrap();

        // Act
        let outcome = refresh(t, &root, "3.3.1", 20).unwrap();

        // Assert
        assert_eq!(outcome, Refresh::Updated);
        assert_eq!(value(t, "DisplayVersion").as_deref(), Some("3.3.1"));
        assert_eq!(reg::get_dword(&t.uninstall_key, "EstimatedSize").unwrap(), Some(20));
        assert_eq!(value(t, "InstallLocation"), Some(root.display().to_string()));
        assert!(!link_path(t).exists(), "an update leaves a removed link alone");
    }

    #[test]
    fn refresh_completes_an_entry_of_its_own_that_a_cut_off_registration_left() {
        // Arrange: the process registering exited after InstallLocation, before the uninstall strings and the rest
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let t = &tt.targets;
        let root = root(&dir, "StreamLoop");
        let exe = root.join("streamloop.exe");
        reg::set_string(&t.uninstall_key, "DisplayName", "StreamLoop").unwrap();
        reg::set_os_string(&t.uninstall_key, "InstallLocation", root.as_os_str()).unwrap();

        // Act
        let outcome = refresh(t, &root, "3.3.1", 20).unwrap();

        // Assert
        assert_eq!(outcome, Refresh::Updated);
        assert_eq!(value(t, "DisplayName").as_deref(), Some("StreamLoop"));
        assert_eq!(value(t, "DisplayVersion").as_deref(), Some("3.3.1"));
        assert_eq!(value(t, "Publisher").as_deref(), Some("StreamLoop"));
        assert_eq!(value(t, "DisplayIcon"), Some(exe.display().to_string()));
        assert_eq!(value(t, "InstallLocation"), Some(root.display().to_string()));
        assert_eq!(value(t, "UninstallString"), Some(format!("\"{}\" uninstall", exe.display())));
        assert_eq!(value(t, "QuietUninstallString"), Some(format!("\"{}\" uninstall --quiet", exe.display())));
        assert_eq!(reg::get_dword(&t.uninstall_key, "NoModify").unwrap(), Some(1));
        assert_eq!(reg::get_dword(&t.uninstall_key, "NoRepair").unwrap(), Some(1));
        assert_eq!(reg::get_dword(&t.uninstall_key, "EstimatedSize").unwrap(), Some(20));
        assert!(!link_path(t).exists(), "the link is register's alone");
    }

    #[test]
    fn refresh_leaves_another_installs_entry_alone() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let t = &tt.targets;
        let (first, second) = (root(&dir, "First"), root(&dir, "Second"));
        register(t, &first, "3.3.0", 10).unwrap();

        // Act
        let outcome = refresh(t, &second, "3.3.1", 20).unwrap();

        // Assert
        assert_eq!(outcome, Refresh::OtherInstall);
        assert_eq!(registered_root(t), Some((first.clone(), "3.3.0".to_string())));
        assert_eq!(reg::get_dword(&t.uninstall_key, "EstimatedSize").unwrap(), Some(10));
        let link = read_link(&link_path(t));
        assert!(streamloop_common::paths::same_path(Path::new(&link.target), &first.join("streamloop.exe")));
    }

    #[test]
    fn refresh_replaces_an_entry_whose_install_is_gone() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let t = &tt.targets;
        let (old, new) = (root(&dir, "Old"), root(&dir, "New"));
        register(t, &old, "3.3.0", 10).unwrap();
        std::fs::remove_dir_all(&old).unwrap();

        // Act
        let outcome = refresh(t, &new, "3.3.1", 20).unwrap();

        // Assert
        assert_eq!(outcome, Refresh::Registered);
        assert_eq!(registered_root(t), Some((new, "3.3.1".to_string())));
    }

    #[test]
    fn unregister_removes_only_its_own_entry_and_link() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let t = &tt.targets;
        let (mine, other) = (root(&dir, "Mine"), root(&dir, "Other"));
        register(t, &mine, "3.3.0", 10).unwrap();

        // Act
        unregister(t, &other).unwrap();
        let after_other = (registered_root(t).is_some(), link_path(t).is_file());
        unregister(t, &mine).unwrap();

        // Assert
        assert_eq!(after_other, (true, true));
        assert!(reg::get_string(&t.uninstall_key, "DisplayName").unwrap().is_none());
        assert!(!link_path(t).exists());
        unregister(t, &mine).unwrap();
    }

    #[test]
    fn install_size_counts_everything_but_data_rounded_up_to_whole_kb() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ffmpeg")).unwrap();
        std::fs::create_dir_all(dir.path().join("data").join("cache")).unwrap();
        std::fs::write(dir.path().join("streamloop.exe"), vec![0; 1000]).unwrap();
        std::fs::write(dir.path().join("ffmpeg").join("ffmpeg.exe"), vec![0; 1100]).unwrap();
        std::fs::write(dir.path().join("data").join("cache").join("video.mp4"), vec![0; 50_000_000]).unwrap();

        // Act
        let kb = install_size_kb(dir.path());

        // Assert
        assert_eq!(kb, 3);
    }

    #[test]
    fn the_targets_follow_the_test_switches_and_default_to_the_real_places() {
        // Arrange, act
        let test = Targets::from_vars(Some(r"Software\StreamLoopTest-x\Uninstall\StreamLoop"), Some(r"C:\Temp\menu")).unwrap();
        let real = Targets::from_vars(None, None).unwrap();

        // Assert
        assert_eq!(test.uninstall_key, r"Software\StreamLoopTest-x\Uninstall\StreamLoop");
        assert_eq!(test.start_menu_dir, PathBuf::from(r"C:\Temp\menu"));
        assert_eq!(real.uninstall_key, r"Software\Microsoft\Windows\CurrentVersion\Uninstall\StreamLoop");
        assert!(real.start_menu_dir.ends_with(r"Start Menu\Programs"), "{}", real.start_menu_dir.display());
    }

    #[test]
    fn a_switch_that_is_empty_after_trimming_counts_as_unset() {
        // Arrange, act
        let blank = Targets::from_vars(Some(r"\"), Some("  ")).unwrap();
        let spaced = Targets::from_vars(Some(" \\ \\ "), Some("")).unwrap();

        // Assert
        for t in [blank, spaced] {
            assert_eq!(t.uninstall_key, r"Software\Microsoft\Windows\CurrentVersion\Uninstall\StreamLoop");
            assert!(t.start_menu_dir.ends_with(r"Start Menu\Programs"), "{}", t.start_menu_dir.display());
        }
    }

    #[test]
    fn there_is_no_start_menu_folder_when_the_shell_and_appdata_name_none() {
        // Arrange, act
        let none = programs_fallback(None);
        let relative = programs_fallback(Some("AppData".into()));
        let absolute = programs_fallback(Some(r"C:\Users\Emma\AppData\Roaming".into()));

        // Assert
        assert!(none.is_err());
        assert!(relative.is_err());
        assert_eq!(absolute.unwrap(), PathBuf::from(r"C:\Users\Emma\AppData\Roaming\Microsoft\Windows\Start Menu\Programs"));
    }

    #[test]
    fn only_one_of_the_two_switches_set_is_warned_about() {
        // Arrange, act, assert
        assert!(half_set_warning(Some("k"), None).unwrap().contains("STREAMLOOP_TEST_START_MENU_DIR"));
        assert!(half_set_warning(None, Some("d")).unwrap().contains("STREAMLOOP_TEST_UNINSTALL_KEY"));
        assert_eq!(half_set_warning(Some("k"), Some("d")), None);
        assert_eq!(half_set_warning(None, None), None);
    }

    #[test]
    fn a_blank_switch_counts_as_unset_for_the_warning_too() {
        // Arrange, act, assert
        assert!(half_set_warning(Some(r"\"), Some(r"C:\menu")).unwrap().contains("STREAMLOOP_TEST_START_MENU_DIR is set without"));
        assert!(half_set_warning(Some(r"Software\k"), Some("  ")).unwrap().contains("STREAMLOOP_TEST_UNINSTALL_KEY is set without"));
        assert_eq!(half_set_warning(Some(" \\ "), Some("")), None);
    }

    #[test]
    fn a_root_with_an_unpaired_surrogate_is_written_unchanged() {
        // Arrange
        let (tt, dir) = (TestTargets::new(), tempfile::tempdir().unwrap());
        let t = &tt.targets;
        let mut name: Vec<u16> = "Odd ".encode_utf16().collect();
        name.push(0xD800);
        let root = dir.path().join(std::ffi::OsString::from_wide(&name));

        // Act
        register(t, &root, "3.3.0", 1).unwrap();

        // Assert
        assert_eq!(reg::get_os_string(&t.uninstall_key, "InstallLocation").unwrap(), Some(root.clone().into_os_string()));
        let uninstall = reg::get_os_string(&t.uninstall_key, "UninstallString").unwrap().unwrap();
        assert!(uninstall.encode_wide().any(|u| u == 0xD800));
        assert_eq!(registered_root(t), None, "no exe there, so no live entry");
        unregister(t, &root).unwrap();
        assert!(reg::get_string(&t.uninstall_key, "DisplayName").unwrap().is_none());
    }
}
