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

/// A named mutex this process made. While it is held, a second `take` of the name, from any process of the same
/// Windows session, gets `None`; the name is free again once it is dropped or the process ends.
pub struct NamedMutex(sys::Handle);

impl NamedMutex {
    /// `None` when the mutex exists already, or when Windows refuses the call, which happens when one of that name
    /// exists that this process may not open.
    pub fn take(name: &str) -> Option<NamedMutex> {
        sys::new_mutex(name).map(NamedMutex)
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
    use windows_sys::Win32::System::Threading::CreateMutexW;

    /// A kernel handle as an address, so the mutex can be held on any thread.
    pub struct Handle(usize);

    pub fn new_mutex(name: &str) -> Option<Handle> {
        let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: the name is NUL-terminated and outlives the call; the error is read right after it.
        unsafe {
            let mutex = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if mutex.is_null() {
                return None;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(mutex);
                return None;
            }
            Some(Handle(mutex as usize))
        }
    }

    pub fn close(handle: &Handle) {
        // SAFETY: the handle is this process's own and is closed once, by its owner's drop.
        unsafe { CloseHandle(handle.0 as HANDLE) };
    }
}

#[cfg(not(windows))]
mod sys {
    pub struct Handle;

    pub fn new_mutex(_name: &str) -> Option<Handle> {
        Some(Handle)
    }

    pub fn close(_handle: &Handle) {}
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
