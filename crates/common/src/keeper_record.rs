//! `data\keeper.json`: which keeper runs the install, the control process it runs, and how the control process last
//! exited. The app reads it to tell a deliberate end from a keeper that is gone.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct KeeperRecord {
    pub keeper_pid: u32,
    /// The keeper's own version, which runs from `streamloop.exe.old` until a landed update is confirmed.
    pub version: String,
    pub control_pid: Option<u32>,
    /// Whether the keeper waits on the control process now; false between an exit and the next start.
    pub holds_control: bool,
    pub stood_down_for_start_bat: bool,
    pub last_exit: Option<LastExit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastExit {
    /// `None` when the control process could not be started or its exit code could not be read.
    pub code: Option<i32>,
    /// UTC, ISO 8601.
    pub at: String,
    pub action: KeeperAction,
}

/// What the keeper did after the exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeeperAction {
    Restarted,
    RolledBack,
    Ended,
    /// Ended because another StreamLoop holds the port.
    PortTaken,
}

impl KeeperRecord {
    /// `None` when the file is missing or holds no record, as a write cut off by a power loss leaves it.
    pub fn read(path: &Path) -> Option<KeeperRecord> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
    }

    /// Through a temp file and a rename, so a reader never sees half a record.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        std::fs::write(&tmp, serde_json::to_string(self).map_err(io::Error::other)?)?;
        std::fs::rename(&tmp, path)
    }

    /// The control process ended on purpose (Quit, a shutdown, another StreamLoop on the port), or the keeper stood
    /// down for a running `START.bat`: nothing should start a keeper again by itself.
    pub fn deliberate_end(&self) -> bool {
        self.stood_down_for_start_bat
            || self.last_exit.as_ref().is_some_and(|e| matches!(e.action, KeeperAction::Ended | KeeperAction::PortTaken))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exited(action: KeeperAction) -> KeeperRecord {
        KeeperRecord {
            keeper_pid: 4100,
            version: "3.3.0".into(),
            control_pid: None,
            holds_control: false,
            stood_down_for_start_bat: false,
            last_exit: Some(LastExit { code: Some(1), at: "2026-12-08T10:00:00.000Z".into(), action }),
        }
    }

    #[test]
    fn a_record_survives_a_write_and_a_read_in_camel_case() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keeper.json");
        let record = KeeperRecord { control_pid: Some(4200), holds_control: true, ..exited(KeeperAction::RolledBack) };

        // Act
        record.write(&path).unwrap();
        let read = KeeperRecord::read(&path);

        // Assert
        assert_eq!(read, Some(record));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""keeperPid":4100"#) && text.contains(r#""controlPid":4200"#), "{text}");
        assert!(text.contains(r#""action":"rolled-back""#), "{text}");
        assert!(!dir.path().join("keeper.json.tmp").exists());
    }

    #[test]
    fn a_missing_or_cut_off_record_reads_as_none() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let cut_off = dir.path().join("keeper.json");
        std::fs::write(&cut_off, r#"{"keeperPid":4100,"version":"3.3"#).unwrap();

        // Act
        let missing = KeeperRecord::read(&dir.path().join("none.json"));
        let read = KeeperRecord::read(&cut_off);

        // Assert
        assert_eq!(missing, None);
        assert_eq!(read, None);
    }

    #[test]
    fn only_an_end_a_port_taken_and_a_stand_down_are_deliberate() {
        // Arrange
        let running = KeeperRecord { last_exit: None, holds_control: true, control_pid: Some(4200), ..exited(KeeperAction::Restarted) };
        let stood_down = KeeperRecord { stood_down_for_start_bat: true, last_exit: None, ..exited(KeeperAction::Restarted) };

        // Act
        let deliberate = [
            exited(KeeperAction::Ended),
            exited(KeeperAction::PortTaken),
            stood_down,
            exited(KeeperAction::Restarted),
            exited(KeeperAction::RolledBack),
            running,
        ]
        .map(|r| r.deliberate_end());

        // Assert
        assert_eq!(deliberate, [true, true, true, false, false, false]);
    }
}
