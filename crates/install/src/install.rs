//! Install from the exe itself: the release's signed manifest, this exe copied in once its SHA-256 matches the
//! manifest, every part downloaded into `_install\` and checked as it streams, then everything moved into place by
//! renames, the config, the registration and the start. A step that fails undoes what this run did. A folder that
//! already holds an install keeps its config, key, `data\` and logs; when that install runs, it is quit before the
//! files move and started again after.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use streamloop_common::config::{self, DEFAULT_CONFIG};
use streamloop_common::instance::{self, NamedMutex};
use streamloop_common::manifest::{self, is_sha256_hex, Manifest, Part};
use streamloop_common::parts::{save_manifest, Hashing};
use streamloop_common::paths::{same_path, Layout};
use streamloop_common::update_files::{move_in, Moved, RealFs};
use streamloop_common::{github, procs, time};

use crate::autostart::{run_command, AutostartStore, Registry};
use crate::quit;
use crate::registration::{self, Targets};
use crate::source::{ReleaseSource, SourceError};

pub const MB: u64 = 1024 * 1024;
/// Room for the videos StreamLoop keeps ready, asked for beside what its files take.
pub const VIDEO_ROOM: u64 = 1024 * MB;
const DEFAULT_PORT: u16 = 7654;
const LOG_NAME: &str = "streamloop-install.log";
/// How long a running install gets to stop: its control process's quit, then its keeper's exit.
const STOP_WAIT: Duration = Duration::from_secs(60);
/// How long the app of a quit install gets to let go of its lock before the new one starts.
const APP_EXIT_WAIT: Duration = Duration::from_secs(10);

pub struct InstallRequest {
    pub dir: PathBuf,
    pub autostart: bool,
    /// This exe's version: the release whose manifest is fetched.
    pub version: String,
    /// The running exe, which is copied in.
    pub self_exe: PathBuf,
}

/// Bytes of the parts received so far, of all the parts' bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub received: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    FolderNotEmpty,
    /// Found before anything was written: less free space than the files plus `VIDEO_ROOM`.
    NoSpace { drive: String, needed_mb: u64 },
    DownloadStopped,
    NotWhatReleaseLists,
    CannotWrite,
    /// The disk filled while the files were written.
    DiskFull { drive: String },
    /// The StreamLoop in the folder runs and did not stop; the text is its own plain reason.
    NotStopped(String),
}

const NOT_INSTALLED: &str = "StreamLoop could not be installed: ";

impl InstallError {
    pub fn user_text(&self) -> String {
        match self {
            InstallError::FolderNotEmpty => "That folder already has files in it. Pick an empty folder or a new one.".into(),
            InstallError::NoSpace { drive, needed_mb } => {
                format!("There is not enough free space on {drive}. StreamLoop needs about {needed_mb} MB, plus room for the videos it keeps ready.")
            }
            InstallError::DownloadStopped => format!("{NOT_INSTALLED}the download stopped. Check the internet connection."),
            InstallError::NotWhatReleaseLists => format!("{NOT_INSTALLED}a downloaded file was not what this release lists, so it was not used."),
            InstallError::CannotWrite => format!("{NOT_INSTALLED}the folder can't be written to."),
            InstallError::DiskFull { drive } => format!("{NOT_INSTALLED}there is not enough free space on {drive}."),
            InstallError::NotStopped(reason) => format!("{NOT_INSTALLED}the StreamLoop already in that folder did not stop. {reason}"),
        }
    }
}

/// What the install needs from Windows beyond the folder, so tests can answer instead.
pub trait InstallEnv {
    /// Free space for this user on the drive that holds `dir`, which need not exist yet.
    fn free_bytes(&self, dir: &Path) -> io::Result<u64>;
    fn targets(&self) -> Targets;
    fn set_autostart(&self, root: &Path) -> io::Result<()>;
    /// Whether the install at `root` runs: its port answers, or its keeper holds its mutex.
    fn running(&self, root: &Path) -> bool;
    /// Quits the install at `root` as the app's Quit does; the `Err` is a plain sentence saying why it did not stop.
    fn quit(&self, root: &Path) -> Result<(), String>;
    /// Starts the installed app, as a double-click on its exe would.
    fn start_installed(&self, root: &Path) -> io::Result<()>;
    /// `%TEMP%\streamloop-install.log`, which gets a line per step and the full error.
    fn log_path(&self) -> PathBuf {
        std::env::temp_dir().join(LOG_NAME)
    }
}

/// Installs the release of `req.version` into `req.dir` and returns the folder as a full path.
pub fn install(req: &InstallRequest, src: &dyn ReleaseSource, env: &dyn InstallEnv, progress: &mut dyn FnMut(Progress)) -> Result<PathBuf, InstallError> {
    let log = Log::create(&env.log_path());
    let root = full_path(&req.dir);
    log.line(&format!("Installing StreamLoop {} into {}", req.version, root.display()));
    let mut run = Run { req, root: root.clone(), layout: Layout::new(&root), src, env, log: &log, undo: Undo::default(), quit: false };
    let result = run.go(progress);
    match &result {
        Ok(()) => log.line("Installed."),
        Err(e) => log.line(&e.user_text()),
    }
    result.map(|()| root)
}

/// `dir` as a full path with no separator at its end, the form the install's own processes name their root by.
fn full_path(dir: &Path) -> PathBuf {
    std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()).components().collect()
}

/// `C:` for a folder on a drive, `\\server\share` for one on a share.
pub fn drive_of(path: &Path) -> String {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => format!("{}:", char::from(letter).to_ascii_uppercase()),
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => format!(r"\\{}\{}", server.to_string_lossy(), share.to_string_lossy()),
            _ => prefix.as_os_str().to_string_lossy().into_owned(),
        },
        _ => path.display().to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Folder {
    Missing,
    /// Empty, or holding only the `_install\` a cut-off run left.
    Empty,
    /// It holds `streamloop.exe` and `app\`.
    Install,
    Taken,
}

fn folder_kind(layout: &Layout) -> io::Result<Folder> {
    match std::fs::metadata(&layout.root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Folder::Missing),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_dir() => return Err(io::Error::new(io::ErrorKind::AlreadyExists, "a file has that name")),
        Ok(_) => {}
    }
    let leftover = layout.install_tmp.file_name().unwrap_or_default().to_os_string();
    if std::fs::read_dir(&layout.root)?.flatten().all(|entry| entry.file_name() == leftover) {
        return Ok(Folder::Empty);
    }
    Ok(if layout.exe.is_file() && layout.app_dir.is_dir() { Folder::Install } else { Folder::Taken })
}

fn disk_full(e: &io::Error) -> bool {
    // ERROR_HANDLE_DISK_FULL and ERROR_DISK_FULL.
    e.kind() == io::ErrorKind::StorageFull || matches!(e.raw_os_error(), Some(39 | 112))
}

/// Refuses every write once `left` bytes have passed, so a download never takes more room than the manifest lists.
struct Capped<W: Write> {
    inner: W,
    left: u64,
    over: bool,
}

impl<W: Write> Write for Capped<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.left {
            self.over = true;
            return Err(io::Error::other("more bytes arrived than the release lists"));
        }
        let n = self.inner.write(buf)?;
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// What this run changed, so a failure can put it back.
#[derive(Default)]
struct Undo {
    /// Folders this run made, outermost first; everything in one is this run's.
    dirs: Vec<PathBuf>,
    /// Files this run wrote where there were none.
    files: Vec<PathBuf>,
    /// Files this run wrote over, with what they held.
    replaced: Vec<(PathBuf, Vec<u8>)>,
    moved: Option<Moved>,
    /// Set once registration began: the entry there was before, if any.
    registered_over: Option<Option<(PathBuf, String)>>,
}

struct Run<'a> {
    req: &'a InstallRequest,
    root: PathBuf,
    layout: Layout,
    src: &'a dyn ReleaseSource,
    env: &'a dyn InstallEnv,
    log: &'a Log,
    undo: Undo,
    /// The install in the folder was quit, so it is started again whatever happens.
    quit: bool,
}

impl Run<'_> {
    fn go(&mut self, progress: &mut dyn FnMut(Progress)) -> Result<(), InstallError> {
        let folder = folder_kind(&self.layout).map_err(|e| self.fail(InstallError::CannotWrite, &format!("The folder cannot be used ({e}).")))?;
        if folder == Folder::Taken {
            return Err(self.fail(InstallError::FolderNotEmpty, "The folder holds files and no StreamLoop install."));
        }
        self.log.line(&format!("The folder is {}.", match folder {
            Folder::Missing => "new",
            Folder::Empty => "empty",
            _ => "a StreamLoop install, which keeps its settings",
        }));
        let (bytes, manifest) = self.fetch_manifest()?;
        self.check_this_exe(&manifest)?;
        self.check_space(&manifest)?;
        let placed = self.place(&bytes, &manifest, folder == Folder::Install, progress);
        if let Err(e) = placed {
            self.put_back();
            if self.quit {
                self.start("the StreamLoop that was there");
            }
            return Err(e);
        }
        self.clean_up(folder == Folder::Install);
        self.start("StreamLoop");
        Ok(())
    }

    fn fail(&self, error: InstallError, detail: &str) -> InstallError {
        self.log.line(detail);
        error
    }

    fn drive(&self) -> String {
        drive_of(&self.root)
    }

    fn write_error(&self, e: &io::Error, what: &str) -> InstallError {
        self.log.line(&format!("{what} ({e})."));
        if disk_full(e) { InstallError::DiskFull { drive: self.drive() } } else { InstallError::CannotWrite }
    }

    /// The signed manifest of this exe's own release, checked before anything is written into the folder.
    fn fetch_manifest(&self) -> Result<(Vec<u8>, Manifest), InstallError> {
        let version = &self.req.version;
        let (bytes, signature) = self.src.manifest(version).map_err(|e| self.source_failure(e, &format!("The manifest of {version} could not be fetched")))?;
        let manifest = manifest::verify(&bytes, &signature, &self.src.release_key())
            .map_err(|e| self.fail(InstallError::NotWhatReleaseLists, &format!("The manifest of {version} was refused: {e}.")))?;
        if manifest.version != *version {
            return Err(self.fail(InstallError::NotWhatReleaseLists, &format!("The manifest is for {}, not {version}.", manifest.version)));
        }
        if !is_sha256_hex(&manifest.exe.sha256) {
            return Err(self.fail(InstallError::NotWhatReleaseLists, "The manifest holds a checksum for the exe that cannot be read."));
        }
        for part in &manifest.parts {
            if !github::url_is_plain(&part.url, self.src.test_releases()) || !is_sha256_hex(&part.sha256) {
                return Err(self.fail(InstallError::NotWhatReleaseLists, &format!("The manifest's entry for {} is not one to download from.", part.path)));
            }
        }
        let total: u64 = manifest.parts.iter().map(|p| p.size).sum();
        self.log.line(&format!("The manifest of {version} is signed by StreamLoop: {} parts, {} MB.", manifest.parts.len(), total.div_ceil(MB)));
        Ok((bytes, manifest))
    }

    fn source_failure(&self, e: SourceError, what: &str) -> InstallError {
        self.log.line(&format!("{what}: {e}."));
        match e {
            SourceError::Stopped(_) => InstallError::DownloadStopped,
            SourceError::Refused(_) => InstallError::NotWhatReleaseLists,
            SourceError::Write(e) => {
                if disk_full(&e) { InstallError::DiskFull { drive: self.drive() } } else { InstallError::CannotWrite }
            }
        }
    }

    fn check_this_exe(&self, manifest: &Manifest) -> Result<(), InstallError> {
        let exe = &self.req.self_exe;
        let mut hashing = Hashing::new(io::sink());
        let read = File::open(exe).and_then(|mut f| io::copy(&mut f, &mut hashing));
        if let Err(e) = read {
            return Err(self.fail(InstallError::NotWhatReleaseLists, &format!("{} could not be read ({e}).", exe.display())));
        }
        let (_, sha256, len) = hashing.finish();
        if sha256 != manifest.exe.sha256 || len != manifest.exe.size {
            return Err(self.fail(
                InstallError::NotWhatReleaseLists,
                &format!("{} ({len} bytes, SHA-256 {sha256}) is not the exe the manifest lists ({} bytes, SHA-256 {}).", exe.display(), manifest.exe.size, manifest.exe.sha256),
            ));
        }
        Ok(())
    }

    fn check_space(&self, manifest: &Manifest) -> Result<(), InstallError> {
        let needed = manifest.exe.size + manifest.parts.iter().map(|p| p.size).sum::<u64>();
        let free = self.env.free_bytes(&self.root).map_err(|e| self.fail(InstallError::CannotWrite, &format!("The free space of {} could not be read ({e}).", self.drive())))?;
        if free < needed.saturating_add(VIDEO_ROOM) {
            let needed_mb = needed.div_ceil(MB);
            self.log.line(&format!("{} has {} MB free; the files take {needed_mb} MB, and 1024 MB more is kept for the videos.", self.drive(), free / MB));
            return Err(InstallError::NoSpace { drive: self.drive(), needed_mb });
        }
        Ok(())
    }

    /// Creates `dir` and the folders above it that are missing, and remembers the ones it made.
    fn make_dir(&mut self, dir: &Path) -> Result<(), InstallError> {
        let mut missing: Vec<PathBuf> = dir.ancestors().take_while(|d| !d.exists()).map(Path::to_path_buf).collect();
        missing.reverse();
        let made = std::fs::create_dir_all(dir);
        self.undo.dirs.extend(missing.into_iter().filter(|d| d.is_dir()));
        made.map_err(|e| self.write_error(&e, &format!("{} could not be created", dir.display())))
    }

    fn staged(&self, rel: &str) -> PathBuf {
        rel.split('/').fold(self.layout.install_tmp.clone(), |p, name| p.join(name))
    }

    /// Every step that writes, in order; a failure here is put back by `put_back`.
    fn place(&mut self, bytes: &[u8], manifest: &Manifest, over_install: bool, progress: &mut dyn FnMut(Progress)) -> Result<(), InstallError> {
        let root = self.root.clone();
        self.make_dir(&root)?;
        let tmp = self.layout.install_tmp.clone();
        if tmp.exists() {
            std::fs::remove_dir_all(&tmp).map_err(|e| self.write_error(&e, "What an earlier install left in _install could not be removed"))?;
        }
        self.make_dir(&tmp)?;
        self.copy_this_exe()?;
        self.download_parts(manifest, progress)?;
        if over_install && self.env.running(&root) {
            self.log.line("StreamLoop runs in the folder: quitting it.");
            self.env.quit(&root).map_err(|why| self.fail(InstallError::NotStopped(why.clone()), &format!("It did not stop: {why}")))?;
            self.quit = true;
            self.log.line("StreamLoop in the folder has stopped.");
        }
        self.move_files(manifest)?;
        self.write_config()?;
        self.save_manifest(bytes)?;
        self.register()?;
        if self.req.autostart {
            self.env.set_autostart(&root).map_err(|e| self.write_error(&e, "Start with Windows could not be turned on"))?;
            self.log.line("StreamLoop starts when the user signs in to Windows.");
        }
        Ok(())
    }

    /// Read and written, not copied, so the download's mark of the web stays behind and Windows does not warn again.
    fn copy_this_exe(&mut self) -> Result<(), InstallError> {
        let to = self.staged("streamloop.exe");
        let copied = File::open(&self.req.self_exe).and_then(|mut from| io::copy(&mut from, &mut File::create(&to)?));
        copied.map_err(|e| self.write_error(&e, "This exe could not be copied in"))?;
        self.log.line("This exe was copied in.");
        Ok(())
    }

    fn download_parts(&mut self, manifest: &Manifest, progress: &mut dyn FnMut(Progress)) -> Result<(), InstallError> {
        let total: u64 = manifest.parts.iter().map(|p| p.size).sum();
        progress(Progress { received: 0, total });
        let mut done = 0;
        for part in &manifest.parts {
            self.download_part(part, done, total, progress)?;
            done += part.size;
            self.log.line(&format!("Downloaded {} {} ({} bytes).", part.path, part.version, part.size));
        }
        Ok(())
    }

    fn download_part(&mut self, part: &Part, done: u64, total: u64, progress: &mut dyn FnMut(Progress)) -> Result<(), InstallError> {
        let target = self.staged(&part.path);
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir).map_err(|e| self.write_error(&e, &format!("{} could not be created", dir.display())))?;
        }
        let file = File::create(&target).map_err(|e| self.write_error(&e, &format!("{} could not be created", target.display())))?;
        let mut writer = Hashing::new(Capped { inner: file, left: part.size, over: false });
        let result = self.src.download(&part.url, &mut writer, &mut |got| progress(Progress { received: done + got.min(part.size), total }));
        let (capped, sha256, len) = writer.finish();
        drop(capped.inner);
        let what = format!("The download of {} from {}", part.path, part.url);
        match result {
            Err(_) if capped.over => Err(self.fail(InstallError::NotWhatReleaseLists, &format!("{what} sent more than the {} bytes listed.", part.size))),
            Err(e) => Err(self.source_failure(e, &what)),
            Ok(_) if len < part.size => Err(self.fail(InstallError::DownloadStopped, &format!("{what} stopped at {len} of {} bytes.", part.size))),
            Ok(_) if sha256 != part.sha256 => Err(self.fail(InstallError::NotWhatReleaseLists, &format!("{what} has SHA-256 {sha256}, not the {} listed.", part.sha256))),
            Ok(_) => Ok(()),
        }
    }

    /// Each part, then the exe, renamed from `_install\` into place; a file that was there stays as `.old` until the
    /// install is kept, so the old exe may still run.
    fn move_files(&mut self, manifest: &Manifest) -> Result<(), InstallError> {
        let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        for part in &manifest.parts {
            let live = self.layout.part(&part.path);
            if let Some(dir) = live.parent() {
                self.make_dir(dir)?;
            }
            moves.push((self.staged(&part.path), live));
        }
        moves.push((self.staged("streamloop.exe"), self.layout.exe.clone()));
        let moved = move_in(&RealFs, &self.layout, &moves).map_err(|e| {
            let note = if e.undone { "" } else { " Files of both versions are in place." };
            self.fail(InstallError::CannotWrite, &format!("{}{note}", e.reason))
        })?;
        self.undo.moved = Some(moved);
        self.log.line("The exe and the parts are in place.");
        Ok(())
    }

    /// The default config, only where there is none: a reinstall keeps the settings and the key.
    fn write_config(&mut self) -> Result<(), InstallError> {
        let config = self.layout.config.clone();
        let app_dir = self.layout.app_dir.clone();
        self.make_dir(&app_dir)?;
        if config.exists() {
            self.log.line("The settings that were there are kept.");
            return Ok(());
        }
        std::fs::write(&config, DEFAULT_CONFIG).map_err(|e| self.write_error(&e, "The settings could not be written"))?;
        self.undo.files.push(config);
        self.log.line("The default settings were written.");
        Ok(())
    }

    /// The verified manifest's exact bytes, which repair works from.
    fn save_manifest(&mut self, bytes: &[u8]) -> Result<(), InstallError> {
        let saved = self.layout.saved_manifest.clone();
        let data = self.layout.data.clone();
        self.make_dir(&data)?;
        match std::fs::read(&saved) {
            Ok(before) => self.undo.replaced.push((saved.clone(), before)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.undo.files.push(saved.clone()),
            Err(e) => return Err(self.write_error(&e, "The manifest that was there could not be read")),
        }
        save_manifest(&self.layout, bytes).map_err(|e| self.write_error(&e, "The manifest could not be saved"))?;
        Ok(())
    }

    fn register(&mut self) -> Result<(), InstallError> {
        let targets = self.env.targets();
        self.undo.registered_over = Some(registration::registered_root(&targets));
        let size = registration::install_size_kb(&self.root);
        registration::register(&targets, &self.root, &self.req.version, size).map_err(|e| self.write_error(&e, "The install could not be added to Settings, Apps and the Start menu"))?;
        self.log.line("The install is in Settings, Apps and the Start menu.");
        Ok(())
    }

    /// Puts back what `place` changed; what cannot be put back is logged.
    fn put_back(&mut self) {
        let undo = std::mem::take(&mut self.undo);
        if let Some(moved) = undo.moved {
            match moved.undo(&RealFs, &self.layout) {
                Ok(()) => self.log.line("The files that were there are back in place."),
                Err(why) => self.log.line(&format!("Not every file could be put back: {why}")),
            }
        }
        for file in &undo.files {
            remove_file(file, self.log);
        }
        for (file, before) in &undo.replaced {
            if let Err(e) = std::fs::write(file, before) {
                self.log.line(&format!("{} could not be put back ({e}).", file.display()));
            }
        }
        remove_dir(&self.layout.install_tmp, self.log);
        for dir in undo.dirs.iter().rev() {
            remove_dir(dir, self.log);
        }
        if let Some(before) = undo.registered_over {
            let targets = self.env.targets();
            let restored = match &before {
                Some((root, version)) => registration::register(&targets, root, version, registration::install_size_kb(root)),
                None => registration::unregister(&targets, &self.root),
            };
            if let Err(e) = restored {
                self.log.line(&format!("The registration could not be put back ({e})."));
            }
        }
    }

    /// Once the install is kept: `_install\`, the `.old` files Windows lets go of, and over an install the update
    /// it may have been part way through, whose files this install has replaced.
    fn clean_up(&mut self, over_install: bool) {
        remove_dir(&self.layout.install_tmp, self.log);
        if let Some(moved) = self.undo.moved.take() {
            for old in moved.old_files() {
                if let Err(e) = std::fs::remove_file(&old) {
                    self.log.line(&format!("{} is still in use and stays until StreamLoop next starts ({e}).", old.display()));
                }
            }
        }
        if over_install {
            remove_dir(&self.layout.update_dir, self.log);
        }
    }

    fn start(&self, what: &str) {
        match self.env.start_installed(&self.root) {
            Ok(()) => self.log.line(&format!("Started {what}.")),
            Err(e) => self.log.line(&format!("{what} could not be started ({e}). Start it from the Start menu.")),
        }
    }
}

fn remove_file(path: &Path, log: &Log) {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => log.line(&format!("{} could not be removed ({e}).", path.display())),
        _ => {}
    }
}

fn remove_dir(path: &Path, log: &Log) {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => log.line(&format!("{} could not be removed ({e}).", path.display())),
        _ => {}
    }
}

/// The install log. A line that cannot be written is dropped: the install goes on without its log.
struct Log(Option<File>);

impl Log {
    fn create(path: &Path) -> Log {
        Log(File::create(path).ok())
    }

    fn line(&self, text: &str) {
        if let Some(mut file) = self.0.as_ref() {
            let (y, mo, d, h, mi, s) = time::local_parts(SystemTime::now());
            let _ = writeln!(file, "{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} {text}");
        }
    }
}

/// Windows as it is; the registration and autostart test switches move what it writes for test runs.
pub struct RealEnv {
    targets: Targets,
}

impl RealEnv {
    pub fn new() -> io::Result<RealEnv> {
        Ok(RealEnv { targets: Targets::from_env()? })
    }
}

impl InstallEnv for RealEnv {
    fn free_bytes(&self, dir: &Path) -> io::Result<u64> {
        free_bytes(dir)
    }

    fn targets(&self) -> Targets {
        self.targets.clone()
    }

    fn set_autostart(&self, root: &Path) -> io::Result<()> {
        let test_key = std::env::var("STREAMLOOP_TEST_AUTOSTART_KEY").ok().filter(|k| !k.trim_matches(|c: char| c == '\\' || c.is_whitespace()).is_empty());
        let store = Registry::real(test_key.as_deref());
        store.set_run_value(&run_command(&Layout::new(root)))?;
        store.clear_approved()
    }

    fn running(&self, root: &Path) -> bool {
        running(root)
    }

    fn quit(&self, root: &Path) -> Result<(), String> {
        quit_install(root)
    }

    fn start_installed(&self, root: &Path) -> io::Result<()> {
        let status = procs::command(Layout::new(root).exe).args(["detach", "ui"]).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
        if status.success() { Ok(()) } else { Err(io::Error::other(format!("streamloop.exe detach ui exited with {status}"))) }
    }
}

fn port_of(root: &Path) -> u16 {
    config::read_port(&Layout::new(root).config).unwrap_or(DEFAULT_PORT)
}

fn keeper_holds(root: &Path) -> bool {
    NamedMutex::exists(&instance::names(Some(root)).keeper)
}

/// The install's port answers on `/api/status`, unless the process answering runs from another folder (another
/// install on the same port), or its keeper holds its mutex.
pub fn running(root: &Path) -> bool {
    let port = port_of(root);
    keeper_holds(root) || (status_answers(port) && !port_held_elsewhere(root, port))
}

fn status_answers(port: u16) -> bool {
    let Ok(client) = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(2)).build() else { return false };
    client.get(format!("http://127.0.0.1:{port}/api/status")).send().is_ok_and(|r| r.status().is_success())
}

/// True only when the process listening on `port` is known to run from outside `root`.
fn port_held_elsewhere(root: &Path, port: u16) -> bool {
    let Some(image) = procs::pid_on_port(port).and_then(image_path) else { return false };
    image.parent().is_some_and(|dir| !same_path(dir, root))
}

/// Quits the control process, then waits for the keeper to let go of its mutex. A keeper waiting out its 10 s
/// before a restart starts a control process again, which is quit in turn.
fn quit_install(root: &Path) -> Result<(), String> {
    let port = port_of(root);
    let names = instance::names(Some(root));
    let deadline = Instant::now() + STOP_WAIT;
    loop {
        if port_held_elsewhere(root, port) {
            quit::signal_quit(root);
        } else {
            quit::quit_running(root, port)?;
        }
        if !NamedMutex::exists(&names.keeper) {
            break;
        }
        if Instant::now() >= deadline {
            return Err(quit::DID_NOT_STOP.into());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    let app_deadline = Instant::now() + APP_EXIT_WAIT;
    while NamedMutex::exists(&names.app) && Instant::now() < app_deadline {
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

/// Free space for this user on the drive of `dir`, read at the nearest folder above it that exists.
#[cfg(windows)]
pub fn free_bytes(dir: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let full = full_path(dir);
    let existing = full.ancestors().find(|d| d.is_dir()).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no folder of {} exists", full.display())))?;
    let wide: Vec<u16> = existing.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut available = 0u64;
    // SAFETY: `wide` is a NUL-terminated path that outlives the call; the two totals it does not need are null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(not(windows))]
pub fn free_bytes(_dir: &Path) -> io::Result<u64> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "free space is only read on Windows"))
}

/// The exe a process runs from; `None` when it cannot be opened.
#[cfg(windows)]
fn image_path(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: the handle is checked before use and closed after it; `buf` holds `len` UTF-16 units.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        (ok != 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..len as usize])))
    }
}

#[cfg(not(windows))]
fn image_path(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests;
