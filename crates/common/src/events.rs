//! Where the supervisor's events log sits, shared by the supervisor that writes it and the control process that tails it.

use std::path::{Path, PathBuf};

/// Named apart from the control process's own `events-DATE.jsonl` so both fit in one folder.
pub const SUPERVISOR_EVENTS: &str = "supervisor-events";

/// The events file of `date` (YYYY-MM-DD): `supervisor-events-DATE.jsonl`.
pub fn events_file(logs_dir: &Path, date: &str) -> PathBuf {
    logs_dir.join(format!("{SUPERVISOR_EVENTS}-{date}.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sl-common-events-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_events_file_is_the_supervisor_events_file_even_when_only_the_old_name_exists() {
        // Arrange
        let dir = scratch("old-name");
        std::fs::write(dir.join("events-2026-11-08.jsonl"), "").unwrap();
        // Act
        let f = events_file(&dir, "2026-11-08");
        // Assert
        assert_eq!(f, dir.join("supervisor-events-2026-11-08.jsonl"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
