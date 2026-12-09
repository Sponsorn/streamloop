//! Install from the exe itself: the release's signed manifest, this exe copied in and checked against it, every part
//! downloaded into `_install\` and checked as it streams, then everything moved into place by renames, the config,
//! the registration, autostart and the start. A step that fails undoes what this run did. A folder that already holds
//! an install keeps its config, key, `data\` and logs; when that install runs, it is quit before the files move and
//! started again after, also when the install fails once the quit was taken.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::SystemTime;

use streamloop_common::config::DEFAULT_CONFIG;
use streamloop_common::keeper_record::KeeperRecord;
use streamloop_common::manifest::{self, is_sha256_hex, Manifest, Part};
use streamloop_common::parts::{save_manifest, Hashing};
use streamloop_common::paths::{Layout, PART_PATHS};
use streamloop_common::update_files::{move_in, Moved, RealFs};
use streamloop_common::{github, time};

use crate::autostart::{run_command, AutostartStore};
use crate::quit::QuitError;
use crate::registration::{self, Targets};
use crate::source::{self, ReleaseSource, SourceError, TEST_RELEASE_KEY_VAR};
use crate::uninstall::{self, Refusal};

mod real;

pub use real::{free_bytes, quit_and_wait, running, RealEnv};

pub const MB: u64 = 1024 * 1024;
/// Room for the videos StreamLoop keeps ready, asked for beside what its files take.
pub const VIDEO_ROOM: u64 = 1024 * MB;
const LOG_NAME: &str = "streamloop-install.log";

#[derive(Debug, Clone, PartialEq, Eq)]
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

/// What the install tells its caller as it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Downloading(Progress),
    /// The StreamLoop in the folder runs and is quit now, to start again after.
    Stopping,
}

/// A finished install: its folder as a full path, and whether StreamLoop started from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub root: PathBuf,
    pub started: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    FolderNotEmpty,
    /// The folder is on the network or a share, a mapped drive included.
    NetworkFolder,
    /// A drive's top, one of the user's own folders (the profile, Desktop, Documents, ...) or a folder above one.
    UsersOwnFolder,
    /// The folder is itself a link to another folder.
    LinkedFolder,
    /// Found before anything was written: less free space than the files plus `VIDEO_ROOM`.
    NoSpace { drive: String, needed_mb: u64 },
    DownloadStopped,
    NotWhatReleaseLists,
    CannotWrite,
    /// The disk filled while the files were written.
    DiskFull { drive: String },
    /// The StreamLoop in the folder runs and did not stop; the text is a plain reason that says what to do.
    NotStopped(String),
    /// The entry in Settings, Apps could not be written.
    NotInApps,
    /// The Start menu shortcut could not be written.
    NoStartMenuLink,
    /// The Run value that starts StreamLoop with Windows could not be written.
    NoAutostart,
    /// Windows did not give the Start menu's folder, so the install could not begin.
    NoStartMenu,
}

const NOT_INSTALLED: &str = "StreamLoop could not be installed: ";

impl InstallError {
    pub fn user_text(&self) -> String {
        match self {
            InstallError::FolderNotEmpty => "That folder already has files in it. Pick an empty folder or a new one.".into(),
            InstallError::NetworkFolder => "That folder is on the network. Pick a folder on this PC.".into(),
            InstallError::UsersOwnFolder => {
                "StreamLoop needs a folder of its own, not a whole drive or one of your own folders such as Documents. Pick a new folder inside it.".into()
            }
            InstallError::LinkedFolder => "That folder is a link to another folder. Pick a new folder instead.".into(),
            InstallError::NoSpace { drive, needed_mb } => {
                format!("There is not enough free space on {drive}. StreamLoop needs about {needed_mb} MB, plus room for the videos it keeps ready.")
            }
            InstallError::DownloadStopped => format!("{NOT_INSTALLED}the download stopped. Check the internet connection."),
            InstallError::NotWhatReleaseLists => format!("{NOT_INSTALLED}a downloaded file was not what this release lists, so it was not used."),
            InstallError::CannotWrite => format!("{NOT_INSTALLED}the folder can't be written to."),
            InstallError::DiskFull { drive } => format!("{NOT_INSTALLED}there is not enough free space on {drive}."),
            InstallError::NotStopped(reason) => format!("{NOT_INSTALLED}the StreamLoop already in that folder did not stop. {reason}"),
            InstallError::NotInApps => format!("{NOT_INSTALLED}it could not be added to Settings, Apps. Try again."),
            InstallError::NoStartMenuLink => format!("{NOT_INSTALLED}its Start menu shortcut could not be made. Try again."),
            InstallError::NoAutostart => format!("{NOT_INSTALLED}it could not be set to start with Windows. Try again."),
            InstallError::NoStartMenu => format!("{NOT_INSTALLED}the Start menu folder could not be found."),
        }
    }

    /// Whether the person fixes this by picking another folder, so the install window shows it beside the folder.
    pub fn is_about_the_folder(&self) -> bool {
        matches!(
            self,
            InstallError::FolderNotEmpty | InstallError::NetworkFolder | InstallError::UsersOwnFolder | InstallError::LinkedFolder | InstallError::NoSpace { .. }
        )
    }
}

/// What the install needs from Windows beyond the folder, so tests can answer instead.
pub trait InstallEnv {
    /// Free space for this user on the drive that holds `dir`, which need not exist yet.
    fn free_bytes(&self, dir: &Path) -> io::Result<u64>;
    fn targets(&self) -> Targets;
    /// Where the autostart Run value and Task Manager's flag for it live.
    fn autostart(&self) -> &dyn AutostartStore;
    /// The user's own folders, which no install goes into or above: those the uninstall never removes.
    fn protected(&self) -> Vec<PathBuf> {
        uninstall::protected_folders()
    }
    /// Whether the install at `root` runs: its port answers, or its keeper holds its mutex.
    fn running(&self, root: &Path) -> bool;
    /// Quits the install at `root` as the app's Quit does.
    fn quit(&self, root: &Path) -> Result<(), QuitError>;
    /// Whether an app of the install at `root` holds its lock.
    fn app_runs(&self, root: &Path) -> bool;
    /// Starts the installed app, as a double-click on its exe would.
    fn start_installed(&self, root: &Path) -> io::Result<()>;
    /// Starts the install's keeper, which brings its control process up.
    fn start_keeper(&self, root: &Path) -> io::Result<()>;
    /// `%TEMP%\streamloop-install.log`, which gets a line per step and the full error.
    fn log_path(&self) -> PathBuf {
        default_log_path()
    }
}

/// `%TEMP%\streamloop-install.log`, where every install writes its lines and its full error.
pub fn default_log_path() -> PathBuf {
    std::env::temp_dir().join(LOG_NAME)
}

/// The key the manifest must be signed with, and whether downloads may come only from the local test server. The
/// install picks both from its own environment; a source has no say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Trust {
    pub(crate) key: [u8; 32],
    pub(crate) test_releases: bool,
}

impl Trust {
    fn from_env() -> Trust {
        Trust::new(source::test_release_list().is_some(), std::env::var(TEST_RELEASE_KEY_VAR).ok().as_deref())
    }

    /// The test key counts only beside a test release list, as in the updater.
    pub(crate) fn new(test_releases: bool, test_key_b64: Option<&str>) -> Trust {
        Trust { key: manifest::release_key(test_releases, test_key_b64), test_releases }
    }
}

/// Installs the release of `req.version` into `req.dir`.
pub fn install(req: &InstallRequest, src: &dyn ReleaseSource, env: &dyn InstallEnv, progress: &mut dyn FnMut(Step)) -> Result<Installed, InstallError> {
    install_trusting(req, src, env, Trust::from_env(), progress)
}

pub(crate) fn install_trusting(req: &InstallRequest, src: &dyn ReleaseSource, env: &dyn InstallEnv, trust: Trust, progress: &mut dyn FnMut(Step)) -> Result<Installed, InstallError> {
    let log = Log::create(&env.log_path());
    let root = full_path(&req.dir);
    log.line(&format!("Installing StreamLoop {} into {}", req.version, root.display()));
    let mut run = Run { req, root: root.clone(), layout: Layout::new(&root), src, env, trust, log: &log, undo: Undo::default(), quit: false };
    let result = run.go(progress);
    match &result {
        Ok(true) => log.line("Installed."),
        Ok(false) => log.line("Installed, but StreamLoop did not start."),
        Err(e) => log.line(&e.user_text()),
    }
    result.map(|started| Installed { root, started })
}

/// Writes one line to a fresh `%TEMP%\streamloop-install.log`, for a failure before the install itself begins.
pub fn log_before_install(text: &str) {
    Log::create(&default_log_path()).line(text);
}

/// `dir` as a full path with no separator at its end, the form the install's own processes name their root by.
pub(crate) fn full_path(dir: &Path) -> PathBuf {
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
    /// It holds `app\` and `streamloop.exe`, or only `streamloop.exe.old` when an update was cut off between the
    /// exe's two renames.
    Install,
    /// It holds only what an uninstall that kept the settings leaves, with a mark of StreamLoop's (`holds_a_mark`).
    Settings,
    /// Everything at its top is StreamLoop's own, with no link anywhere and a mark of StreamLoop's: what a removal
    /// leaves when Windows still held some of its files. It is installed over as an install is.
    Leftovers,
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
    if layout.app_dir.is_dir() && (layout.exe.is_file() || layout.exe_old.is_file()) {
        return Ok(Folder::Install);
    }
    if !holds_a_mark(layout)? {
        return Ok(Folder::Taken);
    }
    if holds_only_settings(layout)? {
        return Ok(Folder::Settings);
    }
    Ok(if holds_only_own(layout)? { Folder::Leftovers } else { Folder::Taken })
}

/// Whether the root holds a file only StreamLoop writes, so a person's folder whose names merely match StreamLoop's
/// (`ffmpeg\`, `data\`, `README.txt`) is never installed over and later removed by an uninstall. A file in `data\`
/// or `app\` counts by its content, never by its name alone.
fn holds_a_mark(layout: &Layout) -> io::Result<bool> {
    for entry in std::fs::read_dir(&layout.root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.starts_with("streamloop.exe.") && uninstall::is_own(&name) && entry.file_type()?.is_file() {
            return Ok(true);
        }
    }
    Ok(read_json::<Manifest>(&layout.saved_manifest).is_some()
        || is_streamloops_keeper_record(&layout.keeper_record)
        || is_streamloops_sign_in(&layout.twitch_auth)
        || is_streamloops_config(&layout.config))
}

/// The JSON in `path`, past a BOM; `None` when the file is missing or does not read as a `T`.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).ok()
}

/// The keeper always records its PID and version; every field has a default, so `{}` reads as a record too.
fn is_streamloops_keeper_record(path: &Path) -> bool {
    read_json::<KeeperRecord>(path).is_some_and(|record| record.keeper_pid != 0 && !record.version.is_empty())
}

/// The sign-in file as the control process writes it (`twitch_auth_store` in `crates/control`): roles, at least one of
/// them a stored sign-in.
fn is_streamloops_sign_in(path: &Path) -> bool {
    const SIGN_IN: [&str; 4] = ["login", "userId", "refreshTokenProtected", "savedAt"];
    read_json::<serde_json::Map<String, serde_json::Value>>(path)
        .is_some_and(|roles| roles.values().any(|role| SIGN_IN.iter().all(|field| role.get(field).is_some_and(serde_json::Value::is_string))))
}

/// Every config StreamLoop writes holds the `supervisor` section, the default and each save alike.
fn is_streamloops_config(path: &Path) -> bool {
    read_json::<serde_json::Value>(path).is_some_and(|json| json.get("supervisor").is_some_and(serde_json::Value::is_object))
}

/// Whether every entry at the top of the root is one of StreamLoop's own (`uninstall::is_own`), with no link at the
/// top or anywhere below it.
fn holds_only_own(layout: &Layout) -> io::Result<bool> {
    fn no_link(dir: &Path) -> io::Result<bool> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() || (meta.is_dir() && !no_link(&path)?) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    for entry in std::fs::read_dir(&layout.root)? {
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(uninstall::is_own) {
            return Ok(false);
        }
    }
    no_link(&layout.root)
}

/// Whether every file under the root, apart from a cut-off run's `_install\`, is `app\config.json` or
/// `data\twitch-auth.json`, with any folders around them. A link inside counts as something else.
fn holds_only_settings(layout: &Layout) -> io::Result<bool> {
    fn only_kept(dir: &Path, kept: &[&Path], skip: &Path) -> io::Result<bool> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path == skip {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path)?;
            let fine = if meta.file_type().is_symlink() {
                false
            } else if meta.is_dir() {
                only_kept(&path, kept, skip)?
            } else {
                kept.iter().any(|k| k.as_os_str().eq_ignore_ascii_case(path.as_os_str()))
            };
            if !fine {
                return Ok(false);
            }
        }
        Ok(true)
    }
    only_kept(&layout.root, &[&layout.config, &layout.twitch_auth], &layout.install_tmp)
}

/// What an install does with `dir`, before anything is written: `Ok(true)` for a StreamLoop install, what one left,
/// or the settings an uninstall kept, which stay; `Ok(false)` for a new or empty folder; `FolderNotEmpty` for a
/// folder of other files; and the place's own error for a folder the uninstall would refuse to remove (see
/// `uninstall::check_place`).
pub fn check_folder(dir: &Path) -> Result<bool, InstallError> {
    check_folder_with(dir, &uninstall::protected_folders())
}

/// `check_folder` with `protected` as the user's own folders.
pub fn check_folder_with(dir: &Path, protected: &[PathBuf]) -> Result<bool, InstallError> {
    uninstall::check_place(dir, protected).map_err(place_error)?;
    match folder_kind(&Layout::new(&full_path(dir))) {
        Ok(Folder::Taken) => Err(InstallError::FolderNotEmpty),
        Ok(Folder::Install | Folder::Settings | Folder::Leftovers) => Ok(true),
        Ok(Folder::Missing | Folder::Empty) => Ok(false),
        Err(_) => Err(InstallError::CannotWrite),
    }
}

fn place_error(refusal: Refusal) -> InstallError {
    match refusal {
        Refusal::NotLocal => InstallError::NetworkFolder,
        Refusal::Link => InstallError::LinkedFolder,
        // `check_place` refuses nothing else; a drive's top and the user's own folders are `Protected`.
        Refusal::Protected | Refusal::NotAnInstall | Refusal::RunsInside => InstallError::UsersOwnFolder,
    }
}

/// The log's line for a folder `check_place` refused.
fn place_log_line(refusal: &Refusal, root: &Path) -> String {
    let why = match refusal {
        Refusal::NotLocal => "is on the network or a share, not on a drive of this PC",
        Refusal::Link => "is a link to another folder",
        _ => "is a drive's top, a folder of the user's own or a folder above one",
    };
    format!("{} {why}, so nothing is installed there.", root.display())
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

/// The autostart entry before this run wrote it.
struct AutostartBefore {
    run: Option<String>,
    approved: Option<Vec<u8>>,
}

fn restore_autostart(store: &dyn AutostartStore, before: &AutostartBefore) -> io::Result<()> {
    match &before.run {
        Some(command) => store.set_run_value(command.as_ref())?,
        None => store.delete_run_value()?,
    }
    match &before.approved {
        Some(bytes) => store.write_approved(bytes),
        None => store.clear_approved(),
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
    /// Set once autostart began.
    autostart: Option<AutostartBefore>,
}

struct Run<'a> {
    req: &'a InstallRequest,
    root: PathBuf,
    layout: Layout,
    src: &'a dyn ReleaseSource,
    env: &'a dyn InstallEnv,
    trust: Trust,
    log: &'a Log,
    undo: Undo,
    /// The install in the folder took the quit, so it is started again whatever happens.
    quit: bool,
}

impl Run<'_> {
    /// `Ok(started)` once installed.
    fn go(&mut self, progress: &mut dyn FnMut(Step)) -> Result<bool, InstallError> {
        if let Err(refusal) = uninstall::check_place(&self.root, &self.env.protected()) {
            return Err(self.fail(place_error(refusal.clone()), &place_log_line(&refusal, &self.root)));
        }
        let folder = folder_kind(&self.layout).map_err(|e| self.fail(InstallError::CannotWrite, &format!("The folder cannot be used ({e}).")))?;
        if folder == Folder::Taken {
            return Err(self.fail(InstallError::FolderNotEmpty, "The folder holds files and no StreamLoop install."));
        }
        self.log.line(&format!("The folder is {}.", match folder {
            Folder::Missing => "new",
            Folder::Empty => "empty",
            Folder::Settings => "what an uninstall left: the settings of an earlier install, which are kept",
            Folder::Leftovers => "only what StreamLoop left there, whose settings are kept",
            _ => "a StreamLoop install, which keeps its settings",
        }));
        let (bytes, manifest) = self.fetch_manifest()?;
        self.check_space(&manifest)?;
        // What StreamLoop left there may still run, and may hold an update part way, as an install may.
        let over_install = matches!(folder, Folder::Install | Folder::Leftovers);
        let placed = self.place(&bytes, &manifest, over_install, progress);
        if let Err(e) = placed {
            self.put_back();
            if self.quit {
                self.start("the StreamLoop that was there");
            }
            return Err(e);
        }
        self.clean_up(over_install);
        Ok(self.start("StreamLoop"))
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
        let manifest = manifest::verify(&bytes, &signature, &self.trust.key)
            .map_err(|e| self.fail(InstallError::NotWhatReleaseLists, &format!("The manifest of {version} was refused: {e}.")))?;
        if manifest.version != *version {
            return Err(self.fail(InstallError::NotWhatReleaseLists, &format!("The manifest is for {}, not {version}.", manifest.version)));
        }
        if !is_sha256_hex(&manifest.exe.sha256) {
            return Err(self.fail(InstallError::NotWhatReleaseLists, "The manifest holds a checksum for the exe that cannot be read."));
        }
        for part in &manifest.parts {
            if !github::url_is_plain(&part.url, self.trust.test_releases) || !is_sha256_hex(&part.sha256) {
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
    fn place(&mut self, bytes: &[u8], manifest: &Manifest, over_install: bool, progress: &mut dyn FnMut(Step)) -> Result<(), InstallError> {
        let root = self.root.clone();
        self.make_dir(&root)?;
        let tmp = self.layout.install_tmp.clone();
        if tmp.exists() {
            std::fs::remove_dir_all(&tmp).map_err(|e| self.write_error(&e, "What an earlier install left in _install could not be removed"))?;
        }
        self.make_dir(&tmp)?;
        self.copy_this_exe(manifest)?;
        self.download_parts(manifest, progress)?;
        if over_install && self.env.running(&root) {
            progress(Step::Stopping);
            self.stop_running()?;
        }
        self.move_files(manifest)?;
        self.write_config()?;
        self.save_manifest(bytes)?;
        self.register()?;
        if self.req.autostart {
            self.turn_on_autostart()?;
        }
        Ok(())
    }

    /// Read and written, not copied, so the download's mark of the web stays behind and Windows does not warn again.
    /// The bytes written are the ones checked against the manifest.
    fn copy_this_exe(&mut self, manifest: &Manifest) -> Result<(), InstallError> {
        let exe = self.req.self_exe.clone();
        let to = self.staged("streamloop.exe");
        let mut from = File::open(&exe).map_err(|e| self.fail(InstallError::NotWhatReleaseLists, &format!("{} could not be read ({e}).", exe.display())))?;
        let file = File::create(&to).map_err(|e| self.write_error(&e, "This exe could not be copied in"))?;
        let mut hashing = Hashing::new(file);
        io::copy(&mut from, &mut hashing).map_err(|e| self.write_error(&e, "This exe could not be copied in"))?;
        let (file, sha256, len) = hashing.finish();
        drop(file);
        if sha256 != manifest.exe.sha256 || len != manifest.exe.size {
            return Err(self.fail(
                InstallError::NotWhatReleaseLists,
                &format!("{} ({len} bytes, SHA-256 {sha256}) is not the exe the manifest lists ({} bytes, SHA-256 {}).", exe.display(), manifest.exe.size, manifest.exe.sha256),
            ));
        }
        self.log.line("This exe was copied in and is the one the manifest lists.");
        Ok(())
    }

    fn download_parts(&mut self, manifest: &Manifest, progress: &mut dyn FnMut(Step)) -> Result<(), InstallError> {
        let total: u64 = manifest.parts.iter().map(|p| p.size).sum();
        progress(Step::Downloading(Progress { received: 0, total }));
        let mut done = 0;
        for part in &manifest.parts {
            self.download_part(part, done, total, progress)?;
            done += part.size;
            self.log.line(&format!("Downloaded {} {} ({} bytes).", part.path, part.version, part.size));
        }
        Ok(())
    }

    fn download_part(&mut self, part: &Part, done: u64, total: u64, progress: &mut dyn FnMut(Step)) -> Result<(), InstallError> {
        let target = self.staged(&part.path);
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir).map_err(|e| self.write_error(&e, &format!("{} could not be created", dir.display())))?;
        }
        let file = File::create(&target).map_err(|e| self.write_error(&e, &format!("{} could not be created", target.display())))?;
        let mut writer = Hashing::new(Capped { inner: file, left: part.size, over: false });
        let result = self.src.download(&part.url, &mut writer, &mut |got| progress(Step::Downloading(Progress { received: done + got.min(part.size), total })));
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

    /// Quits the install in the folder. Once it has taken the quit it counts as quit, even when it was not down in
    /// time, so a failure after this starts it again.
    fn stop_running(&mut self) -> Result<(), InstallError> {
        self.log.line("StreamLoop runs in the folder: quitting it.");
        match self.env.quit(&self.root) {
            Ok(()) => {
                self.quit = true;
                self.log.line("StreamLoop in the folder has stopped.");
                Ok(())
            }
            Err(e) => {
                self.quit = matches!(e, QuitError::Slow(_));
                let taken = if self.quit { "It took the quit but" } else { "It" };
                Err(self.fail(InstallError::NotStopped(e.reason().to_string()), &format!("{taken} did not stop: {}", e.reason())))
            }
        }
    }

    /// Each part, then the exe, renamed from `_install\` into place; a file that was there is kept as `.old` until
    /// the install is kept, so the old exe may still run.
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
        for kept in moved.old_files().iter().filter(|p| p.extension().is_none_or(|ext| ext != "old")) {
            self.log.line(&format!("An earlier .old was still in use, so the file it replaced is kept as {}.", kept.display()));
        }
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
        registration::register_link(&targets, &self.root).map_err(|e| self.fail(InstallError::NoStartMenuLink, &format!("The Start menu shortcut could not be made ({e}).")))?;
        registration::register_entry(&targets, &self.root, &self.req.version, size)
            .map_err(|e| self.fail(InstallError::NotInApps, &format!("The install could not be added to Settings, Apps ({e}).")))?;
        self.log.line("The install is in Settings, Apps and the Start menu.");
        Ok(())
    }

    /// The Run value for this install, with Task Manager's disable cleared; what was there before is kept for the undo.
    fn turn_on_autostart(&mut self) -> Result<(), InstallError> {
        let store = self.env.autostart();
        let before = store.run_value().and_then(|run| Ok(AutostartBefore { run, approved: store.approved()? }));
        self.undo.autostart = Some(before.map_err(|e| self.fail(InstallError::NoAutostart, &format!("Start with Windows could not be read ({e}).")))?);
        let set = store.set_run_value(&run_command(&self.layout)).and_then(|()| store.clear_approved());
        set.map_err(|e| self.fail(InstallError::NoAutostart, &format!("Start with Windows could not be turned on ({e}).")))?;
        self.log.line("StreamLoop starts when the user signs in to Windows.");
        Ok(())
    }

    /// Puts back what `place` changed, newest first; what cannot be put back is logged.
    fn put_back(&mut self) {
        let undo = std::mem::take(&mut self.undo);
        if let Some(before) = undo.autostart {
            if let Err(e) = restore_autostart(self.env.autostart(), &before) {
                self.log.line(&format!("Start with Windows could not be put back ({e})."));
            }
        }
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

    /// Once the install is kept: `_install\`, the kept and set-aside files Windows lets go of, and over an install
    /// `_update\`, whose files this install has replaced.
    fn clean_up(&mut self, over_install: bool) {
        remove_dir(&self.layout.install_tmp, self.log);
        let mut leftovers = self.undo.moved.take().map(|moved| moved.old_files()).unwrap_or_default();
        let lives = PART_PATHS.iter().map(|rel| self.layout.part(rel)).chain(std::iter::once(self.layout.exe.clone()));
        leftovers.extend(lives.flat_map(|live| Layout::asides_of(&live)));
        leftovers.sort();
        leftovers.dedup();
        for old in leftovers {
            if let Err(e) = std::fs::remove_file(&old) {
                self.log.line(&format!("{} is still in use and stays until StreamLoop next starts ({e}).", old.display()));
            }
        }
        if over_install {
            remove_dir(&self.layout.update_dir, self.log);
        }
    }

    /// Starts the app. An app of the install that still runs takes a new start as a request to show its window and,
    /// after a Quit, starts no keeper, so the keeper is started too.
    fn start(&self, what: &str) -> bool {
        let mut started = true;
        if self.env.app_runs(&self.root) {
            match self.env.start_keeper(&self.root) {
                Ok(()) => self.log.line(&format!("An app of {what} still runs, so its keeper was started too.")),
                Err(e) => {
                    self.log.line(&format!("The keeper of {what} could not be started ({e})."));
                    started = false;
                }
            }
        }
        match self.env.start_installed(&self.root) {
            Ok(()) => self.log.line(&format!("Started {what}.")),
            Err(e) => {
                self.log.line(&format!("{what} could not be started ({e}). Start it from the Start menu."));
                started = false;
            }
        }
        started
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

/// The install's and the uninstall's log. A line that cannot be written is dropped: the work goes on without its log.
pub(crate) struct Log(Option<File>);

impl Log {
    /// An empty log, written in append mode, so lines another process appends meanwhile are never written over.
    pub(crate) fn create(path: &Path) -> Log {
        let _ = File::create(path);
        Log::append(path)
    }

    /// Lines after the ones already there, as the uninstall's copy adds them to the uninstall's own.
    pub(crate) fn append(path: &Path) -> Log {
        Log(std::fs::OpenOptions::new().create(true).append(true).open(path).ok())
    }

    pub(crate) fn line(&self, text: &str) {
        if let Some(mut file) = self.0.as_ref() {
            let (y, mo, d, h, mi, s) = time::local_parts(SystemTime::now());
            let _ = writeln!(file, "{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} {text}");
        }
    }
}

#[cfg(test)]
mod tests;
