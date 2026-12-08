//! The named objects there is one of per install: the app's lock and its show signal, the keeper's lock and the
//! quit signal. Each name carries a hash of the install's root, so two installs never share one.

use std::path::Path;

use sha2::{Digest, Sha256};

/// `Local\StreamLoop-app-H`, `-show-H`, `-keeper-H` and `-quit-H`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceNames {
    pub app: String,
    pub show: String,
    pub keeper: String,
    pub quit: String,
}

/// H is the first 16 hex digits of SHA-256 of the root's full path, lowercased; "nil" without a root.
pub fn names(root: Option<&Path>) -> InstanceNames {
    let h: String = match root {
        Some(root) => {
            let digest = Sha256::digest(root.to_string_lossy().to_lowercase().as_bytes());
            digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
        }
        None => "nil".to_string(),
    };
    let name = |what: &str| format!(r"Local\StreamLoop-{what}-{h}");
    InstanceNames { app: name("app"), show: name("show"), keeper: name("keeper"), quit: name("quit") }
}

/// The mutex of the install window: one per Windows session, whatever folder it installs into.
pub const INSTALLER_MUTEX: &str = r"Local\StreamLoop-installer";

/// What an install window holds for as long as it runs; `None` inside when Windows refused the mutex, which
/// counts as free so the window still opens.
pub struct InstallerLock(#[allow(dead_code)] Option<NamedMutex>);

/// The install window's lock under `name` (`INSTALLER_MUTEX`), or `None` when another install window holds it.
pub fn claim_installer(name: &str) -> Option<InstallerLock> {
    match NamedMutex::create(name) {
        Created::Ours(mutex) => Some(InstallerLock(Some(mutex))),
        Created::Refused => Some(InstallerLock(None)),
        Created::AlreadyExists => None,
    }
}

/// A named mutex this process made. While it is held, a second `take` of the name, from any process of the same
/// Windows session, gets `None`; the name is free again once it is dropped or the process ends.
pub struct NamedMutex(sys::Handle);

/// What `NamedMutex::create` found.
pub enum Created {
    Ours(NamedMutex),
    AlreadyExists,
    /// Windows refused the call, which happens when a mutex of that name exists that this process may not open.
    Refused,
}

impl NamedMutex {
    /// `None` when the mutex exists already, or when Windows refuses the call.
    pub fn take(name: &str) -> Option<NamedMutex> {
        match NamedMutex::create(name) {
            Created::Ours(mutex) => Some(mutex),
            Created::AlreadyExists | Created::Refused => None,
        }
    }

    pub fn create(name: &str) -> Created {
        sys::new_mutex(name)
    }

    /// Whether a process holds a mutex of that name now, found by opening it for a wait; the open handle is closed
    /// at once. False for a name nobody holds, and where Windows refuses the open.
    pub fn exists(name: &str) -> bool {
        sys::exists(name)
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        sys::close(&self.0);
    }
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::{CreateMutexW, OpenMutexW};

    use super::{Created, NamedMutex};

    /// A kernel handle as an address, so the mutex can be held on any thread.
    pub struct Handle(usize);

    fn wide(name: &str) -> Vec<u16> {
        name.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn new_mutex(name: &str) -> Created {
        let name = wide(name);
        // SAFETY: the name is NUL-terminated and outlives the call; the error is read right after it.
        unsafe {
            let mutex = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if mutex.is_null() {
                return Created::Refused;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(mutex);
                return Created::AlreadyExists;
            }
            Created::Ours(NamedMutex(Handle(mutex as usize)))
        }
    }

    pub fn exists(name: &str) -> bool {
        let name = wide(name);
        // SAFETY: the name is NUL-terminated and outlives the call; a handle that opened is closed here.
        unsafe {
            let mutex = OpenMutexW(SYNCHRONIZE, 0, name.as_ptr());
            if mutex.is_null() {
                return false;
            }
            CloseHandle(mutex);
            true
        }
    }

    pub fn close(handle: &Handle) {
        // SAFETY: the handle is this process's own and is closed once, by its owner's drop.
        unsafe { CloseHandle(handle.0 as HANDLE) };
    }
}

#[cfg(not(windows))]
mod sys {
    use super::{Created, NamedMutex};

    pub struct Handle;

    pub fn new_mutex(_name: &str) -> Created {
        Created::Ours(NamedMutex(Handle))
    }

    pub fn exists(_name: &str) -> bool {
        false
    }

    pub fn close(_handle: &Handle) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_install_window_does_not_get_the_lock_until_the_first_lets_go() {
        // Arrange
        let name = format!(r"Local\StreamLoop-installer-test-{}", std::process::id());
        let first = claim_installer(&name);

        // Act
        let second = claim_installer(&name);
        drop(first);
        let third = claim_installer(&name);

        // Assert
        assert!(second.is_none());
        assert!(third.is_some());
        assert_eq!(INSTALLER_MUTEX, r"Local\StreamLoop-installer");
    }

    #[test]
    fn every_name_carries_one_hash_of_the_root_whatever_its_case() {
        // Arrange
        let one = Path::new(r"C:\A\sl4 Ö (x)");
        let same = Path::new(r"c:\a\SL4 ö (X)");
        let other = Path::new(r"C:\B\sl4");

        // Act
        let (a, b, c) = (names(Some(one)), names(Some(same)), names(Some(other)));

        // Assert
        assert_eq!(a, b);
        assert_ne!(a.keeper, c.keeper);
        let hash = a.app.strip_prefix(r"Local\StreamLoop-app-").expect("the app's mutex name");
        assert_eq!(hash.len(), 16);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{hash}");
        assert_eq!(a.show, format!(r"Local\StreamLoop-show-{hash}"));
        assert_eq!(a.keeper, format!(r"Local\StreamLoop-keeper-{hash}"));
        assert_eq!(a.quit, format!(r"Local\StreamLoop-quit-{hash}"));
    }

    #[test]
    fn names_without_a_root_end_in_nil() {
        // Act
        let n = names(None);

        // Assert
        assert_eq!(
            n,
            InstanceNames {
                app: r"Local\StreamLoop-app-nil".into(),
                show: r"Local\StreamLoop-show-nil".into(),
                keeper: r"Local\StreamLoop-keeper-nil".into(),
                quit: r"Local\StreamLoop-quit-nil".into(),
            }
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_named_mutex_is_taken_once_until_its_holder_lets_go() {
        // Arrange
        let name = format!(r"Local\StreamLoop-test-mutex-{}", std::process::id());
        let first = NamedMutex::take(&name);

        // Act
        let second = NamedMutex::take(&name);
        let first_held = first.is_some();
        drop(first);
        let after = NamedMutex::take(&name);

        // Assert
        assert!(first_held);
        assert!(second.is_none());
        assert!(after.is_some());
    }

    #[cfg(windows)]
    #[test]
    fn a_mutex_exists_for_a_look_while_its_holder_holds_it() {
        // Arrange
        let name = format!(r"Local\StreamLoop-test-exists-{}", std::process::id());
        let before = NamedMutex::exists(&name);
        let held = NamedMutex::take(&name);

        // Act
        let while_held = NamedMutex::exists(&name);
        let taken_again = NamedMutex::take(&name);
        drop(held);
        let after = NamedMutex::exists(&name);

        // Assert
        assert!(!before);
        assert!(while_held);
        assert!(taken_again.is_none(), "the mutex is still held, so a second take finds it");
        assert!(!after);
    }
}
