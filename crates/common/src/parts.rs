//! What the install holds of the manifest's parts: a SHA-256 per part file that is only recomputed when the
//! file changed, the manifest the install was last updated to, and a hashing writer for downloads.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::manifest::{Manifest, Part};
use crate::paths::Layout;

#[cfg(test)]
thread_local! {
    static HASHED_FILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    sha256: String,
    size: u64,
    /// Milliseconds since the Unix epoch.
    modified: u128,
}

/// `data\parts.json`: part path to the hash last computed for it, with the size and modified time it was
/// computed at. A file whose size and modified time match is not read again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PartCache {
    entries: BTreeMap<String, Entry>,
}

impl PartCache {
    /// A missing or unreadable file is an empty cache.
    pub fn load(path: &Path) -> PartCache {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(text.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
    }

    /// The part file's SHA-256 in lowercase hex, `None` when the file is missing.
    pub fn sha256_of(&mut self, root: &Path, rel: &str) -> io::Result<Option<String>> {
        let file = Layout::new(root).part(rel);
        let meta = match std::fs::metadata(&file) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.entries.remove(rel);
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let size = meta.len();
        let modified = meta.modified()?.duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        if let Some(entry) = self.entries.get(rel) {
            if entry.size == size && entry.modified == modified {
                return Ok(Some(entry.sha256.clone()));
            }
        }
        let mut hashing = Hashing::new(io::sink());
        io::copy(&mut std::fs::File::open(&file)?, &mut hashing)?;
        let (_, sha256, _) = hashing.finish();
        #[cfg(test)]
        HASHED_FILES.with(|n| n.set(n.get() + 1));
        self.entries.insert(rel.to_string(), Entry { sha256: sha256.clone(), size, modified });
        Ok(Some(sha256))
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        write_through_temp(path, text.as_bytes())
    }
}

/// The update parts that are missing or whose SHA-256 differs from the manifest's; install-only parts are
/// left alone.
pub fn parts_to_stage<'a>(m: &'a Manifest, root: &Path, cache: &mut PartCache) -> io::Result<Vec<&'a Part>> {
    let mut found = Vec::new();
    for part in m.update_parts() {
        match cache.sha256_of(root, &part.path)? {
            Some(have) if have.eq_ignore_ascii_case(&part.sha256) => {}
            _ => found.push(part),
        }
    }
    Ok(found)
}

/// Every part, install-only ones included, whose file is missing.
pub fn missing_parts<'a>(m: &'a Manifest, root: &Path) -> Vec<&'a Part> {
    let layout = Layout::new(root);
    m.parts.iter().filter(|part| !layout.part(&part.path).is_file()).collect()
}

/// Writes the verified manifest bytes to `data\manifest.json` through a temp file and a rename.
pub fn save_manifest(layout: &Layout, bytes: &[u8]) -> io::Result<()> {
    write_through_temp(&layout.saved_manifest, bytes)
}

/// The manifest saved last, `None` when there is none or it does not parse. It was verified before it was
/// saved, so this does not verify again.
pub fn saved_manifest(layout: &Layout) -> Option<Manifest> {
    let bytes = std::fs::read(&layout.saved_manifest).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_through_temp(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// A writer that hashes and counts what passes through it to the writer it wraps.
pub struct Hashing<W: Write> {
    inner: W,
    hasher: Sha256,
    len: u64,
}

impl<W: Write> Hashing<W> {
    pub fn new(inner: W) -> Hashing<W> {
        Hashing { inner, hasher: Sha256::new(), len: 0 }
    }

    /// The wrapped writer, the SHA-256 in lowercase hex and the byte count.
    pub fn finish(self) -> (W, String, u64) {
        let digest = self.hasher.finalize();
        let hex = digest.iter().map(|b| format!("{b:02x}")).collect();
        (self.inner, hex, self.len)
    }
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::ExeEntry;

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn part(path: &str, sha256: &str, update: bool) -> Part {
        Part { path: path.into(), version: "1".into(), url: "https://example.invalid/p".into(), sha256: sha256.into(), size: 3, update }
    }

    fn manifest(parts: Vec<Part>) -> Manifest {
        Manifest { version: "3.3.1".into(), exe: ExeEntry { name: "streamloop.exe".into(), sha256: String::new(), size: 0 }, parts }
    }

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let file = Layout::new(root).part(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }

    fn hashed() -> usize {
        HASHED_FILES.with(|n| n.get())
    }

    #[test]
    fn parts_to_stage_takes_a_changed_part_and_a_missing_one_and_skips_install_only() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "same.bin", b"abc");
        write(dir.path(), "changed.bin", b"xyz");
        write(dir.path(), "install-only.bin", b"xyz");
        let m = manifest(vec![
            part("same.bin", ABC, true),
            part("changed.bin", ABC, true),
            part("missing.bin", ABC, true),
            part("install-only.bin", ABC, false),
            part("install-only-missing.bin", ABC, false),
        ]);

        // Act
        let staged = parts_to_stage(&m, dir.path(), &mut PartCache::default()).unwrap();

        // Assert
        let paths: Vec<&str> = staged.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths, ["changed.bin", "missing.bin"]);
    }

    #[test]
    fn an_unchanged_file_is_not_hashed_again() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a/b.bin", b"abc");
        let mut cache = PartCache::default();
        let before = hashed();
        let first = cache.sha256_of(dir.path(), "a/b.bin").unwrap();

        // Act
        let second = cache.sha256_of(dir.path(), "a/b.bin").unwrap();
        let cache_file = dir.path().join("parts.json");
        cache.save(&cache_file).unwrap();
        let third = PartCache::load(&cache_file).sha256_of(dir.path(), "a/b.bin").unwrap();

        // Assert
        assert_eq!((first.as_deref(), second.as_deref(), third.as_deref()), (Some(ABC), Some(ABC), Some(ABC)));
        assert_eq!(hashed() - before, 1);
    }

    #[test]
    fn a_file_whose_size_changed_is_hashed_again() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.bin", b"abc");
        let mut cache = PartCache::default();
        cache.sha256_of(dir.path(), "a.bin").unwrap();
        write(dir.path(), "a.bin", b"abcd");
        let before = hashed();

        // Act
        let again = cache.sha256_of(dir.path(), "a.bin").unwrap();

        // Assert
        assert_ne!(again.as_deref(), Some(ABC));
        assert_eq!(hashed() - before, 1);
    }

    #[test]
    fn a_missing_file_has_no_hash_and_a_cache_that_does_not_parse_is_empty() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("parts.json");
        std::fs::write(&broken, b"{\"a\": ").unwrap();

        // Act
        let mut cache = PartCache::load(&broken);

        // Assert
        assert_eq!(cache, PartCache::default());
        assert_eq!(cache.sha256_of(dir.path(), "nope.bin").unwrap(), None);
    }

    #[test]
    fn missing_parts_includes_install_only_parts() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "here.bin", b"abc");
        let m = manifest(vec![part("here.bin", ABC, true), part("gone.bin", ABC, true), part("gone-install-only.bin", ABC, false)]);

        // Act
        let missing = missing_parts(&m, dir.path());

        // Assert
        let paths: Vec<&str> = missing.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths, ["gone.bin", "gone-install-only.bin"]);
    }

    #[test]
    fn a_saved_manifest_is_read_back_and_no_temp_file_is_left() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path());
        let m = manifest(vec![part("a.bin", ABC, true)]);
        let bytes = serde_json::to_vec(&m).unwrap();

        // Act
        save_manifest(&layout, &bytes).unwrap();

        // Assert
        assert_eq!(saved_manifest(&layout), Some(m));
        assert!(!layout.data.join("manifest.json.tmp").exists());
    }

    #[test]
    fn no_saved_manifest_reads_as_none() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();

        // Act
        let read = saved_manifest(&Layout::new(dir.path()));

        // Assert
        assert_eq!(read, None);
    }

    #[test]
    fn hashing_reports_the_sha256_and_length_of_what_passed() {
        // Arrange
        let mut hashing = Hashing::new(Vec::new());

        // Act
        hashing.write_all(b"a").unwrap();
        hashing.write_all(b"bc").unwrap();
        let (written, sha256, len) = hashing.finish();

        // Assert
        assert_eq!((written.as_slice(), sha256.as_str(), len), (&b"abc"[..], ABC, 3));
    }
}
