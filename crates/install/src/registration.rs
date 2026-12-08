//! The install's entry in Settings, Apps and its Start menu link. One install per Windows user is registered; an
//! entry that points at another install is never changed here.

use std::io;
use std::path::{Path, PathBuf};

use streamloop_common::paths::same_path;
use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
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
    pub fn from_env() -> Targets {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        Targets::from_vars(var("STREAMLOOP_TEST_UNINSTALL_KEY").as_deref(), var("STREAMLOOP_TEST_START_MENU_DIR").as_deref())
    }

    pub fn from_vars(uninstall_key: Option<&str>, start_menu_dir: Option<&str>) -> Targets {
        Targets {
            uninstall_key: uninstall_key.map(|k| k.trim_matches('\\').to_string()).unwrap_or_else(|| REAL_KEY.to_string()),
            start_menu_dir: start_menu_dir.map(PathBuf::from).unwrap_or_else(programs_folder),
        }
    }
}

/// The user's Start menu Programs folder.
fn programs_folder() -> PathBuf {
    // SAFETY: the call returns a COM-allocated, NUL-terminated string that is freed once it is copied.
    let known = unsafe {
        SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None).ok().map(|p| {
            let path = p.to_string();
            CoTaskMemFree(Some(p.0.cast()));
            path
        })
    };
    match known {
        Some(Ok(path)) => PathBuf::from(path),
        _ => {
            let appdata = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
            appdata.join("Microsoft").join("Windows").join("Start Menu").join("Programs")
        }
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

/// `"ROOT\streamloop.exe" uninstall`.
pub fn uninstall_string(root: &Path) -> String {
    format!("\"{}\" uninstall", exe_of(root).display())
}

fn quiet_uninstall_string(root: &Path) -> String {
    format!("{} --quiet", uninstall_string(root))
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

/// Writes the entry and the link. The link goes first, so a failure leaves nothing registered and the next start
/// tries again.
pub fn register(t: &Targets, root: &Path, version: &str, size_kb: u64) -> io::Result<()> {
    let exe = exe_of(root);
    std::fs::create_dir_all(&t.start_menu_dir)?;
    write_link(&t.start_menu_dir.join(LINK), &exe, root)?;
    let key = t.uninstall_key.as_str();
    reg::set_string(key, "DisplayName", NAME)?;
    reg::set_string(key, "DisplayVersion", version)?;
    reg::set_string(key, "Publisher", NAME)?;
    reg::set_string(key, "DisplayIcon", &exe.display().to_string())?;
    reg::set_string(key, "InstallLocation", &root.display().to_string())?;
    reg::set_string(key, "UninstallString", &uninstall_string(root))?;
    reg::set_string(key, "QuietUninstallString", &quiet_uninstall_string(root))?;
    reg::set_dword(key, "NoModify", 1)?;
    reg::set_dword(key, "NoRepair", 1)?;
    set_size(key, size_kb)
}

fn set_size(key: &str, size_kb: u64) -> io::Result<()> {
    reg::set_dword(key, "EstimatedSize", u32::try_from(size_kb).unwrap_or(u32::MAX))
}

fn entry_root(t: &Targets) -> Option<PathBuf> {
    reg::get_string(&t.uninstall_key, "InstallLocation").ok().flatten().filter(|s| !s.is_empty()).map(PathBuf::from)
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
/// rewrites the version and size of an entry that points at it, and leaves another install's entry alone.
pub fn refresh(t: &Targets, root: &Path, version: &str, size_kb: u64) -> io::Result<Refresh> {
    match registered_root(t) {
        None => {
            register(t, root, version, size_kb)?;
            Ok(Refresh::Registered)
        }
        Some((entry, _)) if same_path(&entry, root) => {
            reg::set_string(&t.uninstall_key, "DisplayVersion", version)?;
            set_size(&t.uninstall_key, size_kb)?;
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
    use windows::core::{Interface, HSTRING};
    use windows::Win32::Foundation::S_FALSE;
    use windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, STGM_READ,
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
        let test = Targets::from_vars(Some(r"Software\StreamLoopTest-x\Uninstall\StreamLoop"), Some(r"C:\Temp\menu"));
        let real = Targets::from_vars(None, None);

        // Assert
        assert_eq!(test.uninstall_key, r"Software\StreamLoopTest-x\Uninstall\StreamLoop");
        assert_eq!(test.start_menu_dir, PathBuf::from(r"C:\Temp\menu"));
        assert_eq!(real.uninstall_key, r"Software\Microsoft\Windows\CurrentVersion\Uninstall\StreamLoop");
        assert!(real.start_menu_dir.ends_with(r"Start Menu\Programs"), "{}", real.start_menu_dir.display());
    }
}
