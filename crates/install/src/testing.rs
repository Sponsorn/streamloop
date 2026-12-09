//! Registration targets for tests: a random subkey of HKCU and a folder of its own, removed again on drop, so a
//! test never writes to the user's Settings, Apps entry or Start menu.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::reg;
use crate::registration::Targets;

pub struct TestTargets {
    pub targets: Targets,
    key_root: String,
    dir: PathBuf,
}

impl TestTargets {
    pub fn new() -> TestTargets {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
        let tag = format!("{}-{nanos:x}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let key_root = format!(r"Software\StreamLoopTest-install-{tag}");
        let dir = std::env::temp_dir().join(format!("sl-start-menu-{tag}"));
        let targets = Targets { uninstall_key: format!(r"{key_root}\Uninstall\StreamLoop"), start_menu_dir: dir.clone() };
        TestTargets { targets, key_root, dir }
    }

    /// The folder standing in for the Start menu's Programs folder.
    pub fn start_menu_dir(&self) -> &Path {
        &self.dir
    }

    /// `name` below the test key, which goes with it on drop; for a test's own values, such as autostart's.
    pub fn subkey(&self, name: &str) -> String {
        format!(r"{}\{name}", self.key_root)
    }
}

/// `EstimatedSize` of the entry under `t`, in KB.
pub fn estimated_size(t: &Targets) -> Option<u32> {
    reg::get_dword(&t.uninstall_key, "EstimatedSize").ok().flatten()
}

impl Default for TestTargets {
    fn default() -> Self {
        TestTargets::new()
    }
}

impl Drop for TestTargets {
    fn drop(&mut self) {
        let _ = reg::delete_tree(&self.key_root);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
