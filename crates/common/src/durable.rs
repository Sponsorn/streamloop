//! Writing a small record that a start reads to decide what to undo: `_update\landed`, `data\update-rolled-back`,
//! `data\keeper.json` and the saved manifest. A reader drops a record it cannot read, so a power cut must leave
//! either the old file or the whole new one, never an empty or torn one.

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

/// Writes `bytes` to `path` through `<path>.tmp`, flushed to the disk before the rename, so the name never points
/// at bytes that are still only in the cache. A failure leaves `path` as it was.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, &|file| file.sync_all())
}

fn write_with(path: &Path, bytes: &[u8], flush: &dyn Fn(&File) -> io::Result<()>) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let written = File::create(&tmp).and_then(|mut file| {
        file.write_all(bytes)?;
        flush(&file)
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn a_record_is_flushed_whole_before_it_takes_its_name() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("landed");
        let seen = RefCell::new(None);

        // Act
        write_with(&path, b"{\"to\":\"3.3.1\"}", &|file| {
            *seen.borrow_mut() = Some((path.exists(), file.metadata()?.len()));
            Ok(())
        })
        .unwrap();

        // Assert
        assert_eq!(*seen.borrow(), Some((false, 14)), "flushed while only the temp file held the bytes, all of them");
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"to\":\"3.3.1\"}");
        assert!(!dir.path().join("landed.tmp").exists());
    }

    #[test]
    fn a_flush_that_fails_leaves_the_record_as_it_was() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keeper.json");
        std::fs::write(&path, b"the old record").unwrap();

        // Act
        let result = write_with(&path, b"the new record", &|_| Err(io::Error::other("the disk went away")));

        // Assert
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"the old record");
    }

    #[test]
    fn write_puts_the_bytes_under_the_name_and_leaves_no_temp_file() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update-rolled-back");
        std::fs::write(&path, b"an earlier record").unwrap();

        // Act
        write(&path, b"the record").unwrap();

        // Assert
        assert_eq!(std::fs::read(&path).unwrap(), b"the record");
        assert!(!dir.path().join("update-rolled-back.tmp").exists());
    }
}
