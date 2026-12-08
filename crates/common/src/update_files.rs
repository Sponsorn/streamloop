//! The file swap of an update and its undo: the staged parts and then the exe move in by renames, the previous
//! files stay as `.old` until the update is confirmed, and a rollback puts them back. The control process and the
//! keeper both run it.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::paths::Layout;

const RENAME_RETRIES: u32 = 3;
const RENAME_PAUSE: Duration = Duration::from_millis(200);

/// `_update\landed`, and `data\update-rolled-back` after a rollback, where `to` names the version that failed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandedRecord {
    pub from: String,
    pub to: String,
    /// Whether the encoder was live when the landing began.
    pub on_air: bool,
    /// Stopped from the dashboard or waiting for Start before the landing: nothing is launched, and
    /// the check confirms the update instead of a supervisor answer.
    #[serde(default)]
    pub held: bool,
    /// A rollback that could not put the old exe back, reported once; later starts keep this exe.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rollback_failed: bool,
    /// A landing that could not undo all its renames, or a put-back that failed: files of both versions are in
    /// place, each start tries the put-back again, and nothing is staged or landed until one works.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undo_failed: bool,
    /// The parts this landing replaced, by path below the root with `/` between names. A 3.2.x reader ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<String>,
}

impl LandedRecord {
    /// `None` when the file is missing or holds no record.
    pub fn read(path: &Path) -> Option<LandedRecord> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
    }

    /// Through a temp file and a rename: a start drops a record it cannot read, and with it what it says to undo.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        std::fs::write(&tmp, serde_json::to_string(self).map_err(io::Error::other)?)?;
        std::fs::rename(&tmp, path)
    }
}

/// True while `_update\landed` holds a record marked `undo_failed`.
pub fn undo_pending(layout: &Layout) -> bool {
    LandedRecord::read(&layout.landed).is_some_and(|r| r.undo_failed)
}

/// Why a swap failed. `undone` is false when an undo rename failed too, which leaves files of both versions in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapError {
    pub reason: String,
    pub undone: bool,
}

/// `_update\staged.json`: what the updater staged, written once every file of it is in place. Landing takes the
/// staged files from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedRecord {
    pub version: String,
    /// The parts staged beside the exe, by path below the root with `/` between names.
    pub parts: Vec<String>,
    /// What was downloaded: the exe and the parts, in bytes.
    pub bytes: u64,
}

impl StagedRecord {
    /// `None` when the file is missing or holds no record.
    pub fn read(path: &Path) -> Option<StagedRecord> {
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
}

/// The file operations of a swap, so tests can answer instead of the disk.
pub trait Fs: Send + Sync {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn exists(&self, p: &Path) -> bool;
    fn remove(&self, p: &Path) -> io::Result<()>;
}

pub struct RealFs;

impl Fs for RealFs {
    /// An antivirus scan or an indexer can hold a file for a moment: three more tries, 200 ms apart.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut retry = 0;
        loop {
            match std::fs::rename(from, to) {
                Err(e) if retry < RENAME_RETRIES && held_open(&e) => {
                    retry += 1;
                    std::thread::sleep(RENAME_PAUSE);
                }
                other => return other,
            }
        }
    }

    fn exists(&self, p: &Path) -> bool {
        p.exists()
    }

    fn remove(&self, p: &Path) -> io::Result<()> {
        std::fs::remove_file(p)
    }
}

/// Access denied, a sharing violation or a lock violation.
fn held_open(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// The renames made so far, so a failure can undo them newest first.
struct Journal<'a> {
    fs: &'a dyn Fs,
    layout: &'a Layout,
    made: Vec<(PathBuf, PathBuf)>,
}

impl<'a> Journal<'a> {
    fn new(fs: &'a dyn Fs, layout: &'a Layout) -> Self {
        Journal { fs, layout, made: Vec::new() }
    }

    fn shown(&self, p: &Path) -> String {
        p.strip_prefix(&self.layout.root).unwrap_or(p).display().to_string()
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        self.fs.rename(from, to)?;
        self.made.push((from.to_path_buf(), to.to_path_buf()));
        Ok(())
    }

    /// Undoes every rename made, newest first, and names each one that could not be undone.
    fn fail(&mut self, reason: String) -> SwapError {
        let mut left = String::new();
        while let Some((from, to)) = self.made.pop() {
            if let Err(e) = self.fs.rename(&to, &from) {
                left.push_str(&format!(" {} could not be renamed back either ({e}).", self.shown(&to)));
            }
        }
        SwapError { undone: left.is_empty(), reason: reason + &left }
    }

    fn could_not_rename(&mut self, from: &Path, to: &Path, e: &io::Error) -> SwapError {
        let reason = format!("{} could not be renamed to {} ({e}).", self.shown(from), self.shown(to));
        self.fail(reason)
    }
}

/// What a landing replaces, with whether the file must be there: each part, then the exe. A part that is new
/// in a release has no live file yet.
fn items(layout: &Layout, parts: &[String]) -> Vec<(PathBuf, bool)> {
    parts.iter().map(|rel| (layout.part(rel), false)).chain(std::iter::once((layout.exe.clone(), true))).collect()
}

/// For each part, the live file to `.old` and the staged one in; then the exe the same way, last. A failure
/// undoes every rename already made, so the old files run, and returns the reason.
pub fn swap_in(fs: &dyn Fs, layout: &Layout, parts: &[String]) -> Result<(), SwapError> {
    let mut journal = Journal::new(fs, layout);
    let staged = parts.iter().map(|rel| layout.staged_part(rel)).chain(std::iter::once(layout.staged_exe.clone()));
    for ((live, always), staged) in items(layout, parts).into_iter().zip(staged) {
        if always || fs.exists(&live) {
            let old = Layout::old_of(&live);
            if let Err(e) = journal.rename(&live, &old) {
                return Err(journal.could_not_rename(&live, &old, &e));
            }
        }
        if let Err(e) = journal.rename(&staged, &live) {
            let reason = format!("The new {} could not be moved into place ({e}).", journal.shown(&live));
            return Err(journal.fail(reason));
        }
    }
    Ok(())
}

/// The renames a `move_in` made, kept so a step after it that fails can put every old file back.
#[derive(Debug, Default)]
pub struct Moved {
    made: Vec<(PathBuf, PathBuf)>,
    kept: Vec<PathBuf>,
}

impl Moved {
    /// Where the move kept each file it replaced: its `.old`, or an `.old-N` when a stale `.old` was in the way.
    pub fn old_files(&self) -> Vec<PathBuf> {
        self.kept.clone()
    }

    /// Undoes every rename, newest first: each new file goes back where it came from and each `.old` back to its
    /// live name. Names each rename that could not be undone.
    pub fn undo(self, fs: &dyn Fs, layout: &Layout) -> Result<(), String> {
        let mut journal = Journal { fs, layout, made: self.made };
        let undone = journal.fail(String::new());
        if undone.undone { Ok(()) } else { Err(undone.reason.trim_start().to_string()) }
    }
}

/// Moves each `(new, live)` pair into place, in order, keeping a live file that is there (see `keep_name`). A failure
/// undoes every rename already made; the kept files are the caller's to remove once the move is kept.
pub fn move_in(fs: &dyn Fs, layout: &Layout, moves: &[(PathBuf, PathBuf)]) -> Result<Moved, SwapError> {
    let mut journal = Journal::new(fs, layout);
    let mut kept = Vec::new();
    for (new, live) in moves {
        if fs.exists(live) {
            let old = keep_name(fs, live);
            if let Err(e) = journal.rename(live, &old) {
                return Err(journal.could_not_rename(live, &old, &e));
            }
            kept.push(old);
        }
        if let Err(e) = journal.rename(new, live) {
            let reason = format!("The new {} could not be moved into place ({e}).", journal.shown(live));
            return Err(journal.fail(reason));
        }
    }
    Ok(Moved { made: journal.made, kept })
}

/// Where `live` is kept: its `.old`, once a stale one is removed or, when Windows will not delete it (an exe that
/// still runs), renamed aside to the first free `.old-N`. When that rename fails too, `live` is kept as the `.old-N`.
fn keep_name(fs: &dyn Fs, live: &Path) -> PathBuf {
    let old = Layout::old_of(live);
    if !fs.exists(&old) || fs.remove(&old).is_ok() {
        return old;
    }
    let aside = (1..).map(|n| Layout::aside_of(live, n)).find(|p| !fs.exists(p)).unwrap_or_else(|| Layout::aside_of(live, 0));
    if fs.rename(&old, &aside).is_ok() { old } else { aside }
}

/// For each part in the record, then the exe: the new file to `.bad` and `.old` back to live. A part that
/// had no old file gets only the `.bad`. A failure undoes every rename already made.
pub fn swap_back(fs: &dyn Fs, layout: &Layout, record: &LandedRecord) -> Result<(), String> {
    let mut journal = Journal::new(fs, layout);
    for (live, always) in items(layout, &record.parts) {
        if !always && !fs.exists(&live) {
            continue;
        }
        let bad = Layout::bad_of(&live);
        if let Err(e) = journal.rename(&live, &bad) {
            return Err(journal.could_not_rename(&live, &bad, &e).reason);
        }
        let old = Layout::old_of(&live);
        if always || fs.exists(&old) {
            if let Err(e) = journal.rename(&old, &live) {
                return Err(journal.could_not_rename(&old, &live, &e).reason);
            }
        }
    }
    Ok(())
}

/// For a landing cut off before it swapped the exe: puts back each part it had swapped. A moved-in part (staged file
/// gone, `.old` there) goes to `.bad` and its `.old` back; a part new in the release stays. Every part is tried.
pub fn put_back_cut_off_parts(fs: &dyn Fs, layout: &Layout, parts: &[String]) -> Result<(), String> {
    let shown = |p: &Path| p.strip_prefix(&layout.root).unwrap_or(p).display().to_string();
    let rename = |from: &Path, to: &Path| fs.rename(from, to).map_err(|e| format!("{} could not be renamed to {} ({e}).", shown(from), shown(to)));
    let mut failed = Vec::new();
    for rel in parts.iter().rev() {
        let (live, staged) = (layout.part(rel), layout.staged_part(rel));
        let old = Layout::old_of(&live);
        let moved_in = !fs.exists(&staged) && fs.exists(&live) && fs.exists(&old);
        let put_back = if moved_in { rename(&live, &Layout::bad_of(&live)) } else { Ok(()) };
        // A rename onto a live file would replace it, so the old one goes back only where nothing is.
        let put_back = put_back.and_then(|()| if !fs.exists(&live) && fs.exists(&old) { rename(&old, &live) } else { Ok(()) });
        if let Err(reason) = put_back {
            failed.push(reason);
        }
    }
    if failed.is_empty() { Ok(()) } else { Err(failed.join(" ")) }
}

/// After a rollback: moves `_update\landed` to `data\update-rolled-back`, so that version waits for Update Now, or
/// writes it there when the move fails; then removes `_update\` once the record has left. Returns what went wrong.
pub fn keep_rolled_back(fs: &dyn Fs, layout: &Layout, record: &LandedRecord) -> Vec<String> {
    let mut problems = Vec::new();
    if let Err(e) = std::fs::create_dir_all(&layout.data) {
        problems.push(format!("Could not create data ({e})."));
    }
    if let Err(e) = fs.rename(&layout.landed, &layout.rolled_back) {
        problems.push(format!("Could not move _update\\landed ({e}); writing data\\update-rolled-back instead."));
        if let Err(e) = record.write(&layout.rolled_back).and_then(|()| fs.remove(&layout.landed)) {
            problems.push(format!("Could not record the rollback ({e})."));
        }
    }
    if !fs.exists(&layout.landed) {
        if let Err(e) = std::fs::remove_dir_all(&layout.update_dir) {
            if e.kind() != io::ErrorKind::NotFound {
                problems.push(format!("Could not remove _update ({e})."));
            }
        }
    }
    problems
}

/// A file that is not there counts as removed.
fn removed(fs: &dyn Fs, p: &Path) -> bool {
    match fs.remove(p) {
        Ok(()) => true,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Removes the `.old` of the exe and of each part in the record; returns the ones that are still there.
pub fn remove_old_files(fs: &dyn Fs, layout: &Layout, record: &LandedRecord) -> Vec<PathBuf> {
    items(layout, &record.parts).into_iter().map(|(live, _)| Layout::old_of(&live)).filter(|old| !removed(fs, old)).collect()
}

/// Removes the exe's `.bad` and the `.bad` of each named part; one that cannot go stays.
pub fn remove_bad_files(fs: &dyn Fs, layout: &Layout, part_paths: &[String]) {
    for (live, _) in items(layout, part_paths) {
        removed(fs, &Layout::bad_of(&live));
    }
}

/// An update cut off between its two renames leaves only `streamloop.exe.old`: puts it back.
/// True when it did.
pub fn restore_cut_off_exe(fs: &dyn Fs, layout: &Layout) -> bool {
    !fs.exists(&layout.exe) && fs.exists(&layout.exe_old) && fs.rename(&layout.exe_old, &layout.exe).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    /// Files with their contents, a log of every rename attempted, and the attempts that fail (1-based).
    struct FakeFs {
        files: Mutex<HashMap<PathBuf, String>>,
        calls: Mutex<Vec<(PathBuf, PathBuf)>>,
        fail_calls: Vec<usize>,
        /// Files Windows will not delete or replace, as a running exe; `true` when it will not rename them either.
        held: Mutex<HashMap<PathBuf, bool>>,
    }

    impl FakeFs {
        fn new(files: &[(PathBuf, &str)], fail_call: Option<usize>) -> Self {
            Self::failing(files, &fail_call.into_iter().collect::<Vec<_>>())
        }

        fn failing(files: &[(PathBuf, &str)], fail_calls: &[usize]) -> Self {
            FakeFs { files: Mutex::new(files.iter().map(|(p, c)| (p.clone(), c.to_string())).collect()), calls: Mutex::new(Vec::new()), fail_calls: fail_calls.to_vec(), held: Mutex::default() }
        }

        fn content(&self, p: &Path) -> Option<String> {
            self.files.lock().unwrap().get(p).cloned()
        }

        fn names(&self) -> HashSet<PathBuf> {
            self.files.lock().unwrap().keys().cloned().collect()
        }

        fn renames(&self) -> Vec<(PathBuf, PathBuf)> {
            self.calls.lock().unwrap().clone()
        }

        /// The same files, with the rename attempts counted afresh and the given one failing.
        /// Holds `p` as a running exe is held: it can be renamed, not deleted or replaced. `pinned` refuses renames too.
        fn hold(&self, p: &Path, pinned: bool) {
            self.held.lock().unwrap().insert(p.to_path_buf(), pinned);
        }

        fn copy_failing_at(&self, call: usize) -> FakeFs {
            FakeFs { files: Mutex::new(self.files.lock().unwrap().clone()), calls: Mutex::new(Vec::new()), fail_calls: vec![call], held: Mutex::new(self.held.lock().unwrap().clone()) }
        }
    }

    impl Fs for FakeFs {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            let mut calls = self.calls.lock().unwrap();
            calls.push((from.to_path_buf(), to.to_path_buf()));
            let mut held = self.held.lock().unwrap();
            if self.fail_calls.contains(&calls.len()) || held.contains_key(to) || held.get(from) == Some(&true) {
                return Err(io::Error::from_raw_os_error(5));
            }
            let mut files = self.files.lock().unwrap();
            let content = files.remove(from).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            files.insert(to.to_path_buf(), content);
            if let Some(pinned) = held.remove(from) {
                held.insert(to.to_path_buf(), pinned);
            }
            Ok(())
        }

        fn exists(&self, p: &Path) -> bool {
            self.files.lock().unwrap().contains_key(p)
        }

        fn remove(&self, p: &Path) -> io::Result<()> {
            if self.held.lock().unwrap().contains_key(p) {
                return Err(io::Error::from_raw_os_error(5));
            }
            self.files.lock().unwrap().remove(p).map(|_| ()).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
    }

    fn layout() -> Layout {
        Layout::new(Path::new("R:/sl"))
    }

    const PARTS: [&str; 2] = ["ffmpeg/ffmpeg.exe", "yt-dlp/deno.exe"];

    fn parts() -> Vec<String> {
        PARTS.iter().map(|p| p.to_string()).collect()
    }

    /// Two live parts and the exe, each with its staged replacement.
    fn staged_install(l: &Layout) -> Vec<(PathBuf, &'static str)> {
        let mut files = vec![(l.exe.clone(), "old exe"), (l.staged_exe.clone(), "new exe")];
        for rel in PARTS {
            files.push((l.part(rel), "old part"));
            files.push((l.staged_part(rel), "new part"));
        }
        files
    }

    fn record() -> LandedRecord {
        LandedRecord { from: "3.3.0".into(), to: "3.3.1".into(), on_air: true, parts: parts(), ..Default::default() }
    }

    fn names_of(files: &[(PathBuf, &str)]) -> HashSet<PathBuf> {
        files.iter().map(|(p, _)| p.clone()).collect()
    }

    #[test]
    fn swap_in_renames_each_part_then_the_exe_last() {
        // Arrange
        let l = layout();
        let fs = FakeFs::new(&staged_install(&l), None);
        // Act
        let result = swap_in(&fs, &l, &parts());
        // Assert
        assert_eq!(result, Ok(()));
        let (ff, deno) = (l.part(PARTS[0]), l.part(PARTS[1]));
        let expected = vec![
            (ff.clone(), Layout::old_of(&ff)),
            (l.staged_part(PARTS[0]), ff.clone()),
            (deno.clone(), Layout::old_of(&deno)),
            (l.staged_part(PARTS[1]), deno.clone()),
            (l.exe.clone(), l.exe_old.clone()),
            (l.staged_exe.clone(), l.exe.clone()),
        ];
        assert_eq!(fs.renames(), expected);
        assert_eq!(fs.content(&l.exe).as_deref(), Some("new exe"));
        assert_eq!(fs.content(&l.exe_old).as_deref(), Some("old exe"));
    }

    #[test]
    fn with_no_parts_swap_in_does_the_two_exe_renames_of_a_plain_landing() {
        // Arrange
        let l = layout();
        let fs = FakeFs::new(&staged_install(&l), None);
        // Act
        swap_in(&fs, &l, &[]).unwrap();
        // Assert
        assert_eq!(fs.renames(), vec![(l.exe.clone(), l.exe_old.clone()), (l.staged_exe.clone(), l.exe.clone())]);
    }

    #[test]
    fn a_failed_rename_in_the_middle_undoes_every_rename_before_it() {
        // Arrange: the third rename, the second part's `.old`, is refused
        let l = layout();
        let before = staged_install(&l);
        let fs = FakeFs::new(&before, Some(3));
        // Act
        let result = swap_in(&fs, &l, &parts());
        // Assert
        let failed = result.unwrap_err();
        assert!(failed.reason.starts_with("yt-dlp\\deno.exe could not be renamed to yt-dlp\\deno.exe.old ("), "{}", failed.reason);
        assert!(failed.undone);
        assert_eq!(fs.names(), names_of(&before));
        assert_eq!(fs.content(&l.part(PARTS[0])).as_deref(), Some("old part"));
        assert_eq!(fs.content(&l.staged_part(PARTS[0])).as_deref(), Some("new part"));
        assert!(!fs.exists(&Layout::old_of(&l.part(PARTS[0]))));
    }

    #[test]
    fn a_failure_moving_the_new_exe_in_puts_the_parts_and_the_old_exe_back() {
        // Arrange: the sixth rename, the staged exe into place, is refused
        let l = layout();
        let before = staged_install(&l);
        let fs = FakeFs::new(&before, Some(6));
        // Act
        let failed = swap_in(&fs, &l, &parts()).unwrap_err();
        // Assert
        assert!(failed.reason.starts_with("The new streamloop.exe could not be moved into place ("), "{}", failed.reason);
        assert!(failed.undone);
        assert_eq!(fs.names(), names_of(&before));
        assert_eq!(fs.content(&l.exe).as_deref(), Some("old exe"));
        assert_eq!(fs.content(&l.part(PARTS[1])).as_deref(), Some("old part"));
    }

    #[test]
    fn a_swap_whose_undo_fails_says_so() {
        // Arrange: the new deno into place is refused (rename 4), and so is the undo of deno's `.old` (rename 5)
        let l = layout();
        let fs = FakeFs::failing(&staged_install(&l), &[4, 5]);
        // Act
        let failed = swap_in(&fs, &l, &parts()).unwrap_err();
        // Assert
        assert!(!failed.undone);
        assert!(failed.reason.contains("yt-dlp\\deno.exe.old could not be renamed back either ("), "{}", failed.reason);
        assert!(!fs.exists(&l.part(PARTS[1])), "deno was left between its two renames");
        assert_eq!(fs.content(&l.exe).as_deref(), Some("old exe"));
    }

    /// An install's own folder: the exe and one part in place, a second part not there yet, and the new files in
    /// `_install\`.
    fn installing(l: &Layout) -> (Vec<(PathBuf, &'static str)>, Vec<(PathBuf, PathBuf)>) {
        let new = |rel: &str| rel.split('/').fold(l.install_tmp.clone(), |p, name| p.join(name));
        let files = vec![
            (l.exe.clone(), "old exe"),
            (l.part(PARTS[0]), "old part"),
            (new("streamloop.exe"), "new exe"),
            (new(PARTS[0]), "new part"),
            (new(PARTS[1]), "new part"),
        ];
        let moves = vec![(new(PARTS[0]), l.part(PARTS[0])), (new(PARTS[1]), l.part(PARTS[1])), (new("streamloop.exe"), l.exe.clone())];
        (files, moves)
    }

    #[test]
    fn move_in_keeps_each_live_file_as_old_and_moves_a_new_one_where_there_was_none() {
        // Arrange
        let l = layout();
        let (files, moves) = installing(&l);
        let fs = FakeFs::new(&files, None);
        // Act
        let moved = move_in(&fs, &l, &moves).unwrap();
        // Assert
        let ff = l.part(PARTS[0]);
        assert_eq!(fs.content(&ff).as_deref(), Some("new part"));
        assert_eq!(fs.content(&Layout::old_of(&ff)).as_deref(), Some("old part"));
        assert_eq!(fs.content(&l.part(PARTS[1])).as_deref(), Some("new part"));
        assert!(!fs.exists(&Layout::old_of(&l.part(PARTS[1]))), "a part that was not there has no .old");
        assert_eq!(fs.content(&l.exe).as_deref(), Some("new exe"));
        assert_eq!(fs.content(&l.exe_old).as_deref(), Some("old exe"));
        assert_eq!(moved.old_files(), vec![Layout::old_of(&ff), l.exe_old.clone()]);
    }

    #[test]
    fn a_failed_move_in_undoes_every_rename_before_it() {
        // Arrange: the last rename, the new exe into place, is refused
        let l = layout();
        let (files, moves) = installing(&l);
        let fs = FakeFs::new(&files, Some(5));
        // Act
        let failed = move_in(&fs, &l, &moves).unwrap_err();
        // Assert
        assert!(failed.reason.starts_with("The new streamloop.exe could not be moved into place ("), "{}", failed.reason);
        assert!(failed.undone);
        assert_eq!(fs.names(), names_of(&files));
        assert_eq!(fs.content(&l.exe).as_deref(), Some("old exe"));
        assert_eq!(fs.content(&l.part(PARTS[0])).as_deref(), Some("old part"));
    }

    #[test]
    fn undoing_a_kept_move_puts_every_old_file_back() {
        // Arrange
        let l = layout();
        let (files, moves) = installing(&l);
        let fs = FakeFs::new(&files, None);
        let moved = move_in(&fs, &l, &moves).unwrap();
        // Act
        let undone = moved.undo(&fs, &l);
        // Assert
        assert_eq!(undone, Ok(()));
        assert_eq!(fs.names(), names_of(&files));
        assert_eq!(fs.content(&l.exe).as_deref(), Some("old exe"));
        assert_eq!(fs.content(&l.part(PARTS[0])).as_deref(), Some("old part"));
    }

    #[test]
    fn a_stale_old_is_removed_to_make_way() {
        // Arrange: an exe an earlier install left as .old, which nothing holds
        let l = layout();
        let (mut files, moves) = installing(&l);
        files.push((l.exe_old.clone(), "older exe"));
        let fs = FakeFs::new(&files, None);
        // Act
        let moved = move_in(&fs, &l, &moves).unwrap();
        // Assert
        assert_eq!(fs.content(&l.exe_old).as_deref(), Some("old exe"));
        assert!(Layout::asides_of(&l.exe).is_empty() && !fs.exists(&Layout::aside_of(&l.exe, 1)));
        assert!(moved.old_files().contains(&l.exe_old));
    }

    #[test]
    fn a_held_stale_old_is_set_aside_under_the_next_free_number_and_the_move_goes_on() {
        // Arrange: the .old an app of the install still runs from, and an .old-1 an earlier install set aside
        let l = layout();
        let (mut files, moves) = installing(&l);
        files.push((l.exe_old.clone(), "exe an app runs"));
        files.push((Layout::aside_of(&l.exe, 1), "set aside before"));
        let fs = FakeFs::new(&files, None);
        fs.hold(&l.exe_old, false);
        // Act
        let moved = move_in(&fs, &l, &moves).unwrap();
        // Assert
        assert_eq!(fs.content(&Layout::aside_of(&l.exe, 2)).as_deref(), Some("exe an app runs"));
        assert_eq!(fs.content(&l.exe_old).as_deref(), Some("old exe"));
        assert_eq!(fs.content(&l.exe).as_deref(), Some("new exe"));
        assert!(moved.old_files().contains(&l.exe_old));
    }

    #[test]
    fn a_stale_old_that_cannot_be_moved_at_all_has_the_live_file_kept_beside_it() {
        // Arrange: a stale .old Windows will neither delete nor rename
        let l = layout();
        let (mut files, moves) = installing(&l);
        files.push((l.exe_old.clone(), "pinned exe"));
        let fs = FakeFs::new(&files, None);
        fs.hold(&l.exe_old, true);
        // Act
        let moved = move_in(&fs, &l, &moves).unwrap();
        // Assert
        let aside = Layout::aside_of(&l.exe, 1);
        assert_eq!(fs.content(&aside).as_deref(), Some("old exe"));
        assert_eq!(fs.content(&l.exe_old).as_deref(), Some("pinned exe"));
        assert_eq!(fs.content(&l.exe).as_deref(), Some("new exe"));
        assert!(moved.old_files().contains(&aside));
        assert_eq!(moved.undo(&fs, &l), Ok(()));
        assert_eq!(fs.content(&l.exe).as_deref(), Some("old exe"), "the undo takes it back from where it was kept");
    }

    #[test]
    fn an_undo_that_cannot_put_a_file_back_names_it() {
        // Arrange: the five renames of the move work; the undo's first, the new exe back out, is refused
        let l = layout();
        let (files, moves) = installing(&l);
        let fs = FakeFs::new(&files, Some(6));
        let moved = move_in(&fs, &l, &moves).unwrap();
        // Act
        let undone = moved.undo(&fs, &l);
        // Assert
        let reason = undone.unwrap_err();
        assert!(reason.starts_with("streamloop.exe could not be renamed back either ("), "{reason}");
        assert_eq!(fs.content(&l.part(PARTS[0])).as_deref(), Some("old part"), "the other renames are still undone");
    }

    #[test]
    fn put_back_cut_off_parts_restores_what_a_failed_undo_left() {
        // Arrange: as above, then the put-back runs on the files the failed undo left
        let l = layout();
        let landing = FakeFs::failing(&staged_install(&l), &[4, 5]);
        swap_in(&landing, &l, &parts()).unwrap_err();
        let fs = landing.copy_failing_at(0);
        // Act
        let result = put_back_cut_off_parts(&fs, &l, &parts());
        // Assert
        assert_eq!(result, Ok(()));
        for rel in PARTS {
            assert_eq!(fs.content(&l.part(rel)).as_deref(), Some("old part"), "{rel}");
            assert!(!fs.exists(&Layout::old_of(&l.part(rel))), "{rel}");
        }
    }

    #[test]
    fn swap_back_puts_every_old_file_back_and_keeps_the_new_ones_as_bad() {
        // Arrange
        let l = layout();
        let fs = FakeFs::new(&staged_install(&l), None);
        swap_in(&fs, &l, &parts()).unwrap();
        // Act
        let result = swap_back(&fs, &l, &record());
        // Assert
        assert_eq!(result, Ok(()));
        for (live, old_content, new_content) in [(l.exe.clone(), "old exe", "new exe"), (l.part(PARTS[0]), "old part", "new part"), (l.part(PARTS[1]), "old part", "new part")] {
            assert_eq!(fs.content(&live).as_deref(), Some(old_content));
            assert_eq!(fs.content(&Layout::bad_of(&live)).as_deref(), Some(new_content));
            assert!(!fs.exists(&Layout::old_of(&live)));
        }
    }

    #[test]
    fn a_failed_swap_back_undoes_what_it_renamed() {
        // Arrange: landed, then the fifth rename of the rollback (the exe to `.bad`) is refused
        let l = layout();
        let landing = FakeFs::new(&staged_install(&l), None);
        swap_in(&landing, &l, &parts()).unwrap();
        let landed = landing.names();
        let fs = landing.copy_failing_at(5);
        // Act
        let reason = swap_back(&fs, &l, &record()).unwrap_err();
        // Assert
        assert!(reason.starts_with("streamloop.exe could not be renamed to streamloop.exe.bad ("), "{reason}");
        assert_eq!(fs.names(), landed);
        assert_eq!(fs.content(&l.part(PARTS[0])).as_deref(), Some("new part"));
        assert_eq!(fs.content(&l.exe).as_deref(), Some("new exe"));
    }

    #[test]
    fn a_part_that_is_new_in_this_release_is_moved_in_and_on_rollback_only_set_aside() {
        // Arrange: no live file for the part
        let l = layout();
        let live = l.part(PARTS[0]);
        let fs = FakeFs::new(&[(l.exe.clone(), "old exe"), (l.staged_exe.clone(), "new exe"), (l.staged_part(PARTS[0]), "new part")], None);
        let record = LandedRecord { parts: vec![PARTS[0].into()], ..record() };
        // Act
        swap_in(&fs, &l, &record.parts).unwrap();
        // Assert: one rename for the part, no `.old`
        assert_eq!(fs.renames()[0], (l.staged_part(PARTS[0]), live.clone()));
        assert_eq!(fs.renames().len(), 3);
        assert!(!fs.exists(&Layout::old_of(&live)));
        // Act again
        swap_back(&fs, &l, &record).unwrap();
        // Assert: the new file is `.bad` and nothing took its place
        assert!(!fs.exists(&live));
        assert_eq!(fs.content(&Layout::bad_of(&live)).as_deref(), Some("new part"));
        assert_eq!(fs.content(&l.exe).as_deref(), Some("old exe"));
    }

    #[test]
    fn a_record_without_parts_reads_from_a_3_2_landed_file() {
        // Arrange: what 3.2.2 writes
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("landed");
        let written = r#"{"from":"3.2.1","to":"3.2.2","onAir":true,"held":false}"#;
        std::fs::write(&path, written).unwrap();
        // Act
        let read = LandedRecord::read(&path).unwrap();
        read.write(&path).unwrap();
        // Assert
        assert_eq!(read, LandedRecord { from: "3.2.1".into(), to: "3.2.2".into(), on_air: true, ..Default::default() });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
    }

    #[test]
    fn a_record_marked_undo_failed_is_written_whole_and_read_as_pending() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path());
        std::fs::create_dir_all(&l.update_dir).unwrap();
        let marked = LandedRecord { undo_failed: true, ..record() };
        // Act
        let before = undo_pending(&l);
        record().write(&l.landed).unwrap();
        let unmarked = undo_pending(&l);
        marked.write(&l.landed).unwrap();
        let after = undo_pending(&l);
        // Assert
        assert!(!before && !unmarked && after);
        assert_eq!(LandedRecord::read(&l.landed), Some(marked));
        assert!(std::fs::read_to_string(&l.landed).unwrap().contains(r#""undoFailed":true"#));
        assert!(!l.update_dir.join("landed.tmp").exists());
    }

    #[test]
    fn a_record_with_parts_names_them_in_camel_case() {
        // Arrange
        let record = record();
        // Act
        let json = serde_json::to_string(&record).unwrap();
        // Assert
        assert!(json.contains(r#""onAir":true"#) && json.contains(r#""parts":["ffmpeg/ffmpeg.exe","yt-dlp/deno.exe"]"#), "{json}");
        assert_eq!(serde_json::from_str::<LandedRecord>(&json).unwrap(), record);
    }

    #[test]
    fn restore_cut_off_exe_renames_old_back_only_when_the_exe_is_missing() {
        // Arrange
        let l = layout();
        let cut_off = FakeFs::new(&[(l.exe_old.clone(), "old exe")], None);
        let whole = FakeFs::new(&[(l.exe.clone(), "exe"), (l.exe_old.clone(), "old exe")], None);
        // Act
        let restored = restore_cut_off_exe(&cut_off, &l);
        let left_alone = restore_cut_off_exe(&whole, &l);
        // Assert
        assert!(restored);
        assert_eq!(cut_off.content(&l.exe).as_deref(), Some("old exe"));
        assert!(!left_alone);
        assert!(whole.renames().is_empty());
    }

    /// Refuses to remove one path, as an antivirus scan holding it would.
    struct Holding(FakeFs, PathBuf);

    impl Fs for Holding {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.0.rename(from, to)
        }

        fn exists(&self, p: &Path) -> bool {
            self.0.exists(p)
        }

        fn remove(&self, p: &Path) -> io::Result<()> {
            if p == self.1 { Err(io::Error::from_raw_os_error(32)) } else { self.0.remove(p) }
        }
    }

    #[test]
    fn remove_old_files_returns_the_ones_still_held() {
        // Arrange
        let l = layout();
        let held = Layout::old_of(&l.part(PARTS[0]));
        let fs = Holding(FakeFs::new(&[(l.exe_old.clone(), "o"), (held.clone(), "o")], None), held.clone());
        // Act
        let still = remove_old_files(&fs, &l, &record());
        // Assert
        assert_eq!(still, vec![held]);
        assert!(!fs.exists(&l.exe_old));
    }

    #[test]
    fn remove_bad_files_removes_the_exes_and_each_named_parts_bad_file() {
        // Arrange
        let l = layout();
        let bad_part = Layout::bad_of(&l.part(PARTS[0]));
        let fs = FakeFs::new(&[(l.exe_bad.clone(), "b"), (bad_part.clone(), "b"), (l.exe.clone(), "keep")], None);
        // Act
        remove_bad_files(&fs, &l, &[PARTS[0].to_string()]);
        // Assert
        assert!(!fs.exists(&l.exe_bad));
        assert!(!fs.exists(&bad_part));
        assert!(fs.exists(&l.exe));
    }

    /// The files a landing of `PARTS` leaves when it is cut off after `renames` of its renames, the exe's not reached.
    fn cut_off_after(renames: usize) -> (Layout, FakeFs) {
        let l = layout();
        let fs = FakeFs::new(&staged_install(&l), None);
        let journal: Vec<(PathBuf, PathBuf)> = PARTS.iter().flat_map(|rel| [(l.part(rel), Layout::old_of(&l.part(rel))), (l.staged_part(rel), l.part(rel))]).collect();
        for (from, to) in &journal[..renames] {
            fs.rename(from, to).unwrap();
        }
        (l, fs)
    }

    #[test]
    fn put_back_cut_off_parts_restores_every_part_whatever_rename_the_landing_stopped_at() {
        for renames in 0..=4 {
            // Arrange
            let (l, fs) = cut_off_after(renames);
            // Act
            let result = put_back_cut_off_parts(&fs, &l, &parts());
            // Assert
            assert_eq!(result, Ok(()), "after {renames} renames");
            for rel in PARTS {
                assert_eq!(fs.content(&l.part(rel)).as_deref(), Some("old part"), "{rel} after {renames} renames");
                assert!(!fs.exists(&Layout::old_of(&l.part(rel))), "{rel} after {renames} renames");
            }
            let moved_in = (renames / 2).min(PARTS.len());
            for (i, rel) in PARTS.iter().enumerate() {
                let bad = fs.content(&Layout::bad_of(&l.part(rel)));
                assert_eq!(bad.as_deref(), (i < moved_in).then_some("new part"), "{rel} after {renames} renames");
            }
        }
    }

    #[test]
    fn put_back_cut_off_parts_leaves_a_part_that_had_no_old_file() {
        // Arrange: a part new in the release, moved in, then the landing was cut off
        let l = layout();
        let fs = FakeFs::new(&[(l.exe.clone(), "old exe"), (l.staged_exe.clone(), "new exe"), (l.part(PARTS[0]), "new part")], None);
        // Act
        let result = put_back_cut_off_parts(&fs, &l, &[PARTS[0].to_string()]);
        // Assert
        assert_eq!(result, Ok(()));
        assert_eq!(fs.content(&l.part(PARTS[0])).as_deref(), Some("new part"));
        assert!(fs.renames().is_empty());
    }

    #[test]
    fn put_back_cut_off_parts_leaves_parts_a_rollback_already_put_back() {
        // Arrange: landed and rolled back, with the record left behind
        let l = layout();
        let fs = FakeFs::new(&staged_install(&l), None);
        swap_in(&fs, &l, &parts()).unwrap();
        swap_back(&fs, &l, &record()).unwrap();
        let before = fs.names();
        // Act
        let result = put_back_cut_off_parts(&fs, &l, &parts());
        // Assert
        assert_eq!(result, Ok(()));
        assert_eq!(fs.names(), before);
        for rel in PARTS {
            assert_eq!(fs.content(&l.part(rel)).as_deref(), Some("old part"));
        }
    }

    #[test]
    fn put_back_cut_off_parts_goes_on_past_a_part_it_cannot_move_and_names_it() {
        // Arrange: both parts swapped; the first rename of the put-back, deno to `.bad`, is refused
        let (l, landed) = cut_off_after(4);
        let fs = landed.copy_failing_at(1);
        // Act
        let reason = put_back_cut_off_parts(&fs, &l, &parts()).unwrap_err();
        // Assert
        assert!(reason.starts_with("yt-dlp\\deno.exe could not be renamed to yt-dlp\\deno.exe.bad ("), "{reason}");
        assert_eq!(fs.content(&l.part(PARTS[0])).as_deref(), Some("old part"));
        assert_eq!(fs.content(&l.part(PARTS[1])).as_deref(), Some("new part"));
    }

    /// The disk, with every rename refused, and every remove too when `removes` is false.
    struct Refusing {
        removes: bool,
    }

    impl Fs for Refusing {
        fn rename(&self, _from: &Path, _to: &Path) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(5))
        }

        fn exists(&self, p: &Path) -> bool {
            RealFs.exists(p)
        }

        fn remove(&self, p: &Path) -> io::Result<()> {
            if self.removes { RealFs.remove(p) } else { Err(io::Error::from_raw_os_error(5)) }
        }
    }

    /// A temp install whose rollback is done, with the record still in `_update\` beside what was staged.
    fn rolled_back_install() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path());
        std::fs::create_dir_all(&l.update_dir).unwrap();
        std::fs::write(&l.staged_record, "{}").unwrap();
        record().write(&l.landed).unwrap();
        (dir, l)
    }

    #[test]
    fn keep_rolled_back_moves_the_record_to_data_and_removes_update() {
        // Arrange: no `data\` yet
        let (_dir, l) = rolled_back_install();
        // Act
        let problems = keep_rolled_back(&RealFs, &l, &record());
        // Assert
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(LandedRecord::read(&l.rolled_back), Some(record()));
        assert!(!l.landed.exists() && !l.update_dir.exists());
    }

    #[test]
    fn keep_rolled_back_writes_the_record_when_the_move_is_refused() {
        // Arrange
        let (_dir, l) = rolled_back_install();
        // Act
        let problems = keep_rolled_back(&Refusing { removes: true }, &l, &record());
        // Assert
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(LandedRecord::read(&l.rolled_back), Some(record()));
        assert!(!l.landed.exists() && !l.update_dir.exists());
    }

    #[test]
    fn keep_rolled_back_leaves_update_while_the_record_is_still_there() {
        // Arrange: the move refused, and `landed` held so it cannot go either
        let (_dir, l) = rolled_back_install();
        // Act
        let problems = keep_rolled_back(&Refusing { removes: false }, &l, &record());
        // Assert
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(LandedRecord::read(&l.landed), Some(record()));
        assert!(l.staged_record.exists());
    }

    #[test]
    fn a_staged_record_survives_a_write_and_a_read() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("staged.json");
        let record = StagedRecord { version: "3.3.1".into(), parts: vec!["ffmpeg/ffmpeg.exe".into()], bytes: 99 };
        // Act
        record.write(&path).unwrap();
        let read = StagedRecord::read(&path);
        // Assert
        assert_eq!(read, Some(record));
        assert!(!dir.path().join("staged.json.tmp").exists());
        assert_eq!(StagedRecord::read(&dir.path().join("missing.json")), None);
    }
}
