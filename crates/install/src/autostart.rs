//! Autostart as a per-user Run value: `StreamLoop` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`,
//! holding `"ROOT\streamloop.exe" ui --tray`. Task Manager's Startup tab records a disable under
//! `...\Explorer\StartupApproved\Run`, which `GET /api/autostart` honours and a write clears.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use streamloop_common::paths::Layout;

use crate::reg;

/// The value's name under Run and StartupApproved\Run.
const VALUE: &str = "StreamLoop";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// Where the Run value and its Task Manager flag live. Errors are the OS's, as `io::Error`.
pub trait AutostartStore: Send + Sync {
    /// StreamLoop under the Run key; `None` when it is not there.
    fn run_value(&self) -> io::Result<Option<String>>;
    /// Writes the value from the UTF-16 of `command` as it is.
    fn set_run_value(&self, command: &OsStr) -> io::Result<()>;
    /// A value that is not there counts as deleted.
    fn delete_run_value(&self) -> io::Result<()>;
    /// StreamLoop under StartupApproved\Run; `None` when it is not there.
    fn approved(&self) -> io::Result<Option<Vec<u8>>>;
    /// A value that is not there counts as deleted.
    fn clear_approved(&self) -> io::Result<()>;
    /// Writes Task Manager's flag back as it was, for an install that is undone.
    fn write_approved(&self, bytes: &[u8]) -> io::Result<()>;
}

/// `"ROOT\streamloop.exe" ui --tray`, from the exe's path as Windows holds it, so no name is changed on the way.
pub fn run_command(layout: &Layout) -> OsString {
    let mut command = OsString::from("\"");
    command.push(layout.exe.as_os_str());
    command.push("\" ui --tray");
    command
}

/// The exe path in a Run value: the quoted first token, or the first token when it is unquoted.
pub fn run_target(value: &str) -> Option<PathBuf> {
    let value = value.trim_start();
    let token = match value.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(""),
        None => value.split_whitespace().next().unwrap_or(""),
    };
    (!token.is_empty()).then(|| PathBuf::from(token))
}

/// Task Manager writes a first byte of 3 for a disabled entry and 2 for an enabled one; odd means disabled.
pub fn disabled(approved: Option<&[u8]>) -> bool {
    approved.and_then(|bytes| bytes.first()).is_some_and(|b| b & 1 == 1)
}

/// The registry. `real(None)` is the user's own Run key; a test key keeps a run off it.
pub struct Registry {
    run: String,
    approved: String,
}

impl Registry {
    /// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, or `HKCU\<test_key>\Run` with
    /// `HKCU\<test_key>\StartupApproved\Run` beside it when a test key is given.
    pub fn real(test_key: Option<&str>) -> Registry {
        match test_key {
            Some(key) => {
                let key = key.trim_matches('\\');
                Registry { run: format!(r"{key}\Run"), approved: format!(r"{key}\StartupApproved\Run") }
            }
            None => Registry { run: RUN_KEY.to_string(), approved: APPROVED_KEY.to_string() },
        }
    }

    /// `real` with `STREAMLOOP_TEST_AUTOSTART_KEY` when it is set; a value that is empty once its spaces and
    /// backslashes are trimmed counts as unset.
    pub fn from_env() -> Registry {
        let test_key = std::env::var("STREAMLOOP_TEST_AUTOSTART_KEY").ok().filter(|k| !k.trim_matches(|c: char| c == '\\' || c.is_whitespace()).is_empty());
        Registry::real(test_key.as_deref())
    }
}

impl AutostartStore for Registry {
    fn run_value(&self) -> io::Result<Option<String>> {
        reg::get_string(&self.run, VALUE)
    }

    fn set_run_value(&self, command: &OsStr) -> io::Result<()> {
        reg::set_os_string(&self.run, VALUE, command)
    }

    fn delete_run_value(&self) -> io::Result<()> {
        reg::delete(&self.run, VALUE)
    }

    fn approved(&self) -> io::Result<Option<Vec<u8>>> {
        reg::get(&self.approved, VALUE, reg::BINARY)
    }

    fn clear_approved(&self) -> io::Result<()> {
        reg::delete(&self.approved, VALUE)
    }

    fn write_approved(&self, bytes: &[u8]) -> io::Result<()> {
        reg::set(&self.approved, VALUE, reg::BINARY, bytes)
    }
}

/// A store that keeps its values in memory, for tests.
#[derive(Default)]
pub struct FakeAutostart {
    state: Mutex<FakeState>,
}

#[derive(Default)]
struct FakeState {
    run: Option<String>,
    approved: Option<Vec<u8>>,
    fail_set: bool,
    fail_clear: bool,
}

impl FakeAutostart {
    pub fn new() -> FakeAutostart {
        FakeAutostart::default()
    }

    pub fn with_run(command: impl AsRef<OsStr>) -> FakeAutostart {
        let fake = FakeAutostart::new();
        fake.state().run = Some(command.as_ref().to_string_lossy().into_owned());
        fake
    }

    /// Task Manager's flag for the entry.
    pub fn set_approved(&self, bytes: &[u8]) {
        self.state().approved = Some(bytes.to_vec());
    }

    /// Makes every `set_run_value` fail, as a locked-down registry would.
    pub fn fail_writes(&self) {
        self.state().fail_set = true;
    }

    /// Makes every `clear_approved` fail, so a write gets half way.
    pub fn fail_clears(&self) {
        self.state().fail_clear = true;
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl AutostartStore for FakeAutostart {
    fn run_value(&self) -> io::Result<Option<String>> {
        Ok(self.state().run.clone())
    }

    fn set_run_value(&self, command: &OsStr) -> io::Result<()> {
        let mut state = self.state();
        if state.fail_set {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the registry refused the write"));
        }
        state.run = Some(command.to_string_lossy().into_owned());
        Ok(())
    }

    fn delete_run_value(&self) -> io::Result<()> {
        self.state().run = None;
        Ok(())
    }

    fn approved(&self) -> io::Result<Option<Vec<u8>>> {
        Ok(self.state().approved.clone())
    }

    fn clear_approved(&self) -> io::Result<()> {
        let mut state = self.state();
        if state.fail_clear {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the registry refused the delete"));
        }
        state.approved = None;
        Ok(())
    }

    fn write_approved(&self, bytes: &[u8]) -> io::Result<()> {
        self.state().approved = Some(bytes.to_vec());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStringExt;
    use std::path::Path;

    use super::*;
    use crate::testing::TestTargets;

    #[test]
    fn the_run_value_keeps_a_folder_name_with_an_unpaired_surrogate_as_windows_holds_it() {
        // Arrange: a name Windows allows but Unicode does not, in a run key below the test key
        let name = OsString::from_wide(&[u16::from(b'S'), 0xD800, u16::from(b'L')]);
        let layout = Layout::new(&Path::new(r"C:\Users\Åsa Öberg").join(&name));
        let mut expected = OsString::from("\"");
        expected.push(layout.exe.as_os_str());
        expected.push("\" ui --tray");
        let sandbox = TestTargets::new();
        let key = sandbox.subkey("Autostart");
        let store = Registry::real(Some(&key));

        // Act
        let command = run_command(&layout);
        store.set_run_value(&command).unwrap();

        // Assert
        assert_eq!(command, expected);
        assert_eq!(reg::get_os_string(&format!(r"{key}\Run"), VALUE).unwrap(), Some(expected));
    }
}
