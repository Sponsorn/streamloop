//! Removing an install: `streamloop.exe uninstall`, which Settings, Apps runs. The uninstall quits StreamLoop,
//! removes the Run value when it starts this install, takes the install out of Settings, Apps and the Start menu,
//! then hands the files to a copy of itself in `%TEMP%`, since a running exe cannot delete itself. The copy waits for
//! the uninstall to exit, removes StreamLoop's own files and folders from the root (all but `app\config.json` and
//! `data\twitch-auth.json` when the settings stay), the root itself only when nothing else is in it, and removes
//! itself through a short `cmd.exe` command.
//!
//! A removal cannot be undone, so nothing is removed from a folder that does not look like an install, from a
//! drive's top or a folder the user's own files live in (or one above it), however the path is spelled, from a
//! network or share path, from a folder that is itself a link, or by an exe that lies inside the folder. Links
//! inside the folder go as links and are never followed.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Command, Stdio};
use std::time::Duration;

use streamloop_common::instance::{self, NamedMutex};
use streamloop_common::paths::{same_path, Layout};
use streamloop_common::procs;
use streamloop_common::version::VERSION;

use crate::autostart::{run_target, AutostartStore, Registry};
use crate::install::{full_path, quit_and_wait, Log};
use crate::quit::QuitError;
use crate::registration::{self, Targets};

pub const USAGE: &str = "Usage: streamloop.exe uninstall [--quiet [--remove-settings]]";
const LOG_NAME: &str = "streamloop-uninstall.log";
/// The temp copy is named this, the uninstall's PID and `.exe`.
pub const COPY_PREFIX: &str = "streamloop-uninstall-";
/// How long the copy waits for the uninstall that started it to exit.
pub const WAIT_FOR_ORIGINAL: Duration = Duration::from_secs(60);
/// A file held for a moment (an app still letting go, a virus scan) gets this many passes, a second apart.
const DELETE_TRIES: u32 = 10;
const DELETE_RETRY_EVERY: Duration = Duration::from_secs(1);
/// The files kept with the settings, below the root, lowercased, with `/` between names.
const KEPT: [&str; 2] = ["app/config.json", "data/twitch-auth.json"];
const EXIT_FAILED: i32 = 1;
const EXIT_USAGE: i32 = 64;

const NOT_REMOVED: &str = "StreamLoop could not be removed: ";
const NOTHING_CHANGED: &str = "Nothing was changed.";
pub const NO_START_MENU: &str = "StreamLoop could not be removed: the Start menu folder could not be found. Nothing was changed.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UninstallArgs {
    Dialog,
    /// `--quiet`: no dialog, and the settings stay unless `--remove-settings`.
    Quiet { remove_settings: bool },
    /// `--finish ROOT --wait PID [--keep-settings]`, which only the temp copy is started with.
    Finish { root: PathBuf, wait: u32, keep_settings: bool },
}

/// `[--quiet [--remove-settings]]`, or the copy's `--finish ROOT --wait PID [--keep-settings]`, in any order;
/// anything else is the usage line.
pub fn parse_uninstall(args: &[String]) -> Result<UninstallArgs, String> {
    let usage = || USAGE.to_string();
    let (mut quiet, mut remove_settings, mut keep_settings) = (false, false, false);
    let (mut finish, mut wait) = (None, None);
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--quiet" => quiet = true,
            "--remove-settings" => remove_settings = true,
            "--keep-settings" => keep_settings = true,
            "--finish" => finish = Some(PathBuf::from(rest.next().filter(|r| !r.is_empty()).ok_or_else(usage)?)),
            "--wait" => wait = Some(rest.next().and_then(|p| p.parse::<u32>().ok()).filter(|&p| p != 0).ok_or_else(usage)?),
            _ => return Err(usage()),
        }
    }
    match (finish, wait) {
        (Some(root), Some(wait)) if !quiet && !remove_settings => Ok(UninstallArgs::Finish { root, wait, keep_settings }),
        (None, None) if quiet && !keep_settings => Ok(UninstallArgs::Quiet { remove_settings }),
        (None, None) if !keep_settings && !remove_settings => Ok(UninstallArgs::Dialog),
        _ => Err(usage()),
    }
}

/// Why a folder is not removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// It holds no `app\config.json` beside a `streamloop.exe` or `streamloop.exe.old`.
    NotAnInstall,
    /// A drive's top, a folder the user's own files live in, or a folder above one, however it is spelled.
    Protected,
    /// The exe that would remove it lies inside it.
    RunsInside,
    /// It is itself a link to another folder.
    Link,
    /// A network or share path, even one of this PC's own drives.
    NotLocal,
}

impl Refusal {
    /// What the person reads: what happened, and that nothing changed.
    pub fn user_text(&self, root: &Path) -> String {
        let root = root.display();
        let why = match self {
            Refusal::NotAnInstall => format!("{root} does not hold a StreamLoop install."),
            Refusal::Protected => format!("it is in {root}, which holds more than StreamLoop. Remove its files by hand."),
            Refusal::RunsInside => format!("the temporary folder is inside {root}."),
            Refusal::Link => format!("{root} is a link to another folder."),
            Refusal::NotLocal => format!("{root} is a network folder, and StreamLoop is only removed from a drive of this PC."),
        };
        format!("{NOT_REMOVED}{why} {NOTHING_CHANGED}")
    }

    fn log_line(&self, root: &Path) -> String {
        let root = root.display();
        match self {
            Refusal::NotAnInstall => format!("{root} does not hold a StreamLoop install (app\\config.json beside streamloop.exe or streamloop.exe.old), so it is left alone."),
            Refusal::Protected => format!("{root} is a drive's top, a folder of the user's own or a folder above one, so it is left alone."),
            Refusal::RunsInside => format!("The exe that would remove {root} lies inside it, so it is left alone."),
            Refusal::Link => format!("{root} is a link to another folder, so it is left alone."),
            Refusal::NotLocal => format!("{root} is reached over the network or a share, not on a drive of this PC, so it is left alone."),
        }
    }
}

/// Whether `root` may be removed by `own_exe`; `protected` are the folders that are never removed, nor any folder
/// above one. Only reads. Each check runs on the path as written and on the folder Windows resolves it to, so a
/// drive's top or a protected folder is refused however it is spelled.
pub fn check_root(root: &Path, own_exe: &Path, protected: &[PathBuf]) -> Result<(), Refusal> {
    check_place(root, protected)?;
    let root = full_path(root);
    match std::fs::symlink_metadata(&root) {
        Ok(meta) if meta.is_dir() => {}
        _ => return Err(Refusal::NotAnInstall),
    }
    let Ok(resolved) = root.canonicalize() else { return Err(Refusal::NotAnInstall) };
    let l = Layout::new(&resolved);
    if !(l.app_dir.is_dir() && l.config.is_file() && (l.exe.is_file() || l.exe_old.is_file())) {
        return Err(Refusal::NotAnInstall);
    }
    let roots = [folded(&root), folded(&resolved)];
    if forms(own_exe).iter().any(|form| roots.iter().any(|root| within(form, root))) {
        return Err(Refusal::RunsInside);
    }
    Ok(())
}

/// The checks on where a folder is, which the install runs too: not a drive's top, not on the network or a share,
/// not a link itself, and not one of `protected` nor a folder above one. A folder that does not exist yet is judged
/// by the nearest folder above it that does, so a new folder on a mapped network drive is refused too. Only reads.
pub fn check_place(given: &Path, protected: &[PathBuf]) -> Result<(), Refusal> {
    let root = full_path(given);
    if root.parent().is_none() {
        return Err(Refusal::Protected);
    }
    if over_a_share(given) || over_a_share(&root) {
        return Err(Refusal::NotLocal);
    }
    // `full_path` drops a trailing separator, which turns `\\?\GLOBALROOT\Device\HarddiskVolumeN\`, a volume's top
    // folder, into the volume itself; so the path as given is resolved too.
    if let Ok(resolved) = given.canonicalize() {
        if resolved.parent().is_none() {
            return Err(Refusal::Protected);
        }
        if !on_a_drive(&resolved) {
            return Err(Refusal::NotLocal);
        }
    }
    if std::fs::symlink_metadata(&root).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(Refusal::Link);
    }
    let resolved = resolved_or_above(&root);
    if let Some(resolved) = &resolved {
        if resolved.parent().is_none() {
            return Err(Refusal::Protected);
        }
        if !on_a_drive(resolved) {
            return Err(Refusal::NotLocal);
        }
    }
    let roots: Vec<String> = std::iter::once(folded(&root)).chain(resolved.as_deref().map(folded)).collect();
    let inside_root = |p: &Path| forms(p).iter().any(|form| roots.iter().any(|root| within(form, root)));
    if protected.iter().filter(|p| !p.as_os_str().is_empty()).any(|p| inside_root(p)) {
        return Err(Refusal::Protected);
    }
    Ok(())
}

/// `root` as Windows resolves it or, when it does not exist, the nearest folder above it resolved with the rest of
/// the path added back; `None` when no folder of it exists.
fn resolved_or_above(root: &Path) -> Option<PathBuf> {
    let mut rest = Vec::new();
    let mut at = root;
    loop {
        if let Ok(resolved) = at.canonicalize() {
            return Some(rest.iter().rev().fold(resolved, |path, name| path.join(name)));
        }
        rest.push(at.file_name()?);
        at = at.parent()?;
    }
}

/// A UNC path, `\\server\share\...` in any of its spellings, this PC's own admin shares included.
fn over_a_share(p: &Path) -> bool {
    match p.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
            Prefix::DeviceNS(name) | Prefix::Verbatim(name) => name.eq_ignore_ascii_case("UNC"),
            _ => false,
        },
        _ => false,
    }
}

/// A path on a drive letter, as a resolved local folder is.
fn on_a_drive(p: &Path) -> bool {
    matches!(p.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

/// `p` as written and, where it or its folder exists, as Windows resolves it, each `folded`.
fn forms(p: &Path) -> Vec<String> {
    let full = full_path(p);
    let resolved = full.canonicalize().ok().or_else(|| Some(full.parent()?.canonicalize().ok()?.join(full.file_name()?)));
    std::iter::once(folded(&full)).chain(resolved.as_deref().map(folded)).collect()
}

/// `p` as one string to compare: `\\?\` dropped, lowercased, with no separator at its end.
fn folded(p: &Path) -> String {
    let text = p.to_string_lossy().replace('/', "\\");
    let text = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        text
    };
    text.trim_end_matches('\\').to_lowercase()
}

/// Whether `inner` is `outer` or lies below it, both `folded`.
fn within(inner: &str, outer: &str) -> bool {
    inner.strip_prefix(outer).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
}

/// The folders an uninstall never removes, nor any folder above one: the user's profile, `%LOCALAPPDATA%` and its
/// Programs folder, `%APPDATA%`, `%TEMP%`, and the Desktop, Documents and Downloads folders.
pub fn protected_folders() -> Vec<PathBuf> {
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads};
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let mut folders: Vec<PathBuf> = Vec::new();
    folders.extend(var("USERPROFILE"));
    if let Some(local) = var("LOCALAPPDATA") {
        folders.push(local.join("Programs"));
        folders.push(local);
    }
    folders.extend(var("APPDATA"));
    folders.push(std::env::temp_dir());
    folders.extend([FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads].iter().filter_map(known_folder));
    folders
}

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    // SAFETY: the call returns a COM-allocated, NUL-terminated string that is copied, then freed.
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let copied = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Some(copied)
    }
}

/// What the uninstall needs from Windows, so tests answer instead.
pub trait UninstallEnv {
    fn targets(&self) -> &Targets;
    fn autostart(&self) -> &dyn AutostartStore;
    /// Quits StreamLoop as the app's Quit does and waits for it to stop; a plain reason, which says what to do,
    /// when it did not.
    fn quit(&self, root: &Path) -> Result<(), String>;
    /// `%TEMP%`, where the copy and the log go.
    fn temp_dir(&self) -> PathBuf;
    /// This exe, which is copied.
    fn self_exe(&self) -> io::Result<PathBuf>;
    /// See `protected_folders`.
    fn protected(&self) -> Vec<PathBuf>;
    /// Starts the copy so that it outlives this process.
    fn start_copy(&self, copy: &Path, args: &[OsString]) -> io::Result<()>;
}

/// Windows as it is; the registration and autostart test switches move what it changes for test runs.
struct Machine<'a> {
    targets: &'a Targets,
    quit: &'a dyn Fn(&Path) -> Result<(), String>,
    autostart: Registry,
}

impl UninstallEnv for Machine<'_> {
    fn targets(&self) -> &Targets {
        self.targets
    }

    fn autostart(&self) -> &dyn AutostartStore {
        &self.autostart
    }

    fn quit(&self, root: &Path) -> Result<(), String> {
        (self.quit)(root)
    }

    fn temp_dir(&self) -> PathBuf {
        std::env::temp_dir()
    }

    fn self_exe(&self) -> io::Result<PathBuf> {
        std::env::current_exe()
    }

    fn protected(&self) -> Vec<PathBuf> {
        protected_folders()
    }

    fn start_copy(&self, copy: &Path, args: &[OsString]) -> io::Result<()> {
        start_detached(copy, args)
    }
}

/// Quits StreamLoop, removes the Run value when it starts this install, unregisters it and starts the copy in
/// `%TEMP%` that removes the files; `quit` is `quit_streamloop` outside tests. Returns once the copy runs, with
/// the plain reason when anything failed. Before the copy runs, a failure changes nothing it can put back.
pub fn uninstall(root: &Path, keep_settings: bool, t: &Targets, quit: &dyn Fn(&Path) -> Result<(), String>) -> Result<(), String> {
    uninstall_with(root, keep_settings, &Machine { targets: t, quit, autostart: Registry::from_env() })
}

pub fn uninstall_with(root: &Path, keep_settings: bool, env: &dyn UninstallEnv) -> Result<(), String> {
    let temp = resolved_dir(&env.temp_dir());
    let log = Log::create(&temp.join(LOG_NAME));
    let root = full_path(root);
    let keeping = if keep_settings { ", keeping its settings and sign-ins" } else { "" };
    log.line(&format!("Removing StreamLoop {VERSION} from {}{keeping}.", root.display()));
    let result = hand_off(&root, keep_settings, env, &temp, &log);
    if let Err(text) = &result {
        log.line(text);
    }
    result
}

/// `dir` with its links and short names resolved, so the copy's path names the folder the copy really lands in;
/// `dir` as it is when it cannot be resolved.
fn resolved_dir(dir: &Path) -> PathBuf {
    dir.canonicalize().map(plain_path).unwrap_or_else(|_| dir.to_path_buf())
}

fn hand_off(root: &Path, keep_settings: bool, env: &dyn UninstallEnv, temp: &Path, log: &Log) -> Result<(), String> {
    let pid = std::process::id();
    let copy = temp.join(format!("{COPY_PREFIX}{pid}.exe"));
    let fail = |detail: String, text: String| {
        log.line(&detail);
        let _ = std::fs::remove_file(&copy);
        text
    };
    let exe = env.self_exe().map_err(|e| fail(format!("This exe's own path could not be read ({e})."), format!("{NOT_REMOVED}it could not find its own file. {NOTHING_CHANGED}")))?;
    if let Err(refusal) = check_root(root, &copy, &env.protected()) {
        log.line(&refusal.log_line(root));
        return Err(refusal.user_text(root));
    }
    std::fs::copy(&exe, &copy).map_err(|e| {
        fail(format!("{} could not be copied to {} ({e}).", exe.display(), copy.display()), format!("{NOT_REMOVED}the temporary folder can't be written to. {NOTHING_CHANGED}"))
    })?;
    log.line(&format!("This exe was copied to {}.", copy.display()));
    env.quit(root).map_err(|reason| fail(format!("StreamLoop did not stop: {reason}"), format!("{NOT_REMOVED}it did not stop. {reason}")))?;
    log.line("StreamLoop has stopped.");
    let autostart = turn_off_autostart(env.autostart(), &Layout::new(root).exe, log)
        .map_err(|e| fail(format!("Start with Windows could not be turned off ({e})."), format!("{NOT_REMOVED}its start with Windows could not be turned off. Try again.")))?;
    if autostart.is_some() {
        log.line("StreamLoop no longer starts when the user signs in to Windows.");
    }
    let registered = registration::registered_root(env.targets()).filter(|(entry, _)| same_path(entry, root));
    if let Err(e) = registration::unregister(env.targets(), root) {
        put_back_autostart(env.autostart(), autostart.as_ref(), log);
        return Err(fail(format!("The install could not be taken out of Settings, Apps and the Start menu ({e})."), format!("{NOT_REMOVED}it could not be taken out of Settings, Apps and the Start menu. Try again.")));
    }
    log.line("The install is out of Settings, Apps and the Start menu.");
    log.line("The copy starts, and removes the files once this uninstall has exited.");
    if let Err(e) = env.start_copy(&copy, &finish_args(root, pid, keep_settings)) {
        if let Some((entry, version)) = &registered {
            if let Err(e) = registration::register(env.targets(), entry, version, registration::install_size_kb(entry)) {
                log.line(&format!("The registration could not be put back ({e})."));
            }
        }
        put_back_autostart(env.autostart(), autostart.as_ref(), log);
        return Err(fail(format!("{} could not be started ({e}).", copy.display()), format!("{NOT_REMOVED}it could not start removing its files. Try again from Settings, Apps.")));
    }
    Ok(())
}

/// The Run value and Task Manager's flag for it, before they were removed.
type AutostartBefore = (String, Option<Vec<u8>>);

/// Removes the Run value and Task Manager's flag when the value starts `exe`; another install's stay. A flag that
/// cannot be removed puts the value back, so a failure leaves autostart as it was.
fn turn_off_autostart(store: &dyn AutostartStore, exe: &Path, log: &Log) -> io::Result<Option<AutostartBefore>> {
    let Some(run) = store.run_value()? else { return Ok(None) };
    if !run_target(&run).is_some_and(|target| same_path(&target, exe)) {
        return Ok(None);
    }
    let approved = store.approved()?;
    store.delete_run_value()?;
    let before = (run, approved);
    if let Err(e) = store.clear_approved() {
        put_back_autostart(store, Some(&before), log);
        return Err(e);
    }
    Ok(Some(before))
}

fn put_back_autostart(store: &dyn AutostartStore, before: Option<&AutostartBefore>, log: &Log) {
    let Some((run, approved)) = before else { return };
    let put = store.set_run_value(run.as_ref()).and_then(|()| match approved {
        Some(bytes) => store.write_approved(bytes),
        None => Ok(()),
    });
    if let Err(e) = put {
        log.line(&format!("Start with Windows could not be put back ({e})."));
    }
}

fn finish_args(root: &Path, pid: u32, keep_settings: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["uninstall".into(), "--finish".into(), root.into(), "--wait".into(), pid.to_string().into()];
    if keep_settings {
        args.push("--keep-settings".into());
    }
    args
}

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
const ERROR_ACCESS_DENIED: i32 = 5;

/// Starts the copy with no console and, where the caller's job allows it, outside that job, so it outlives this
/// process; a job that refuses breakaway gets the copy inside it.
fn start_detached(exe: &Path, args: &[OsString]) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    let mut breakaway = true;
    loop {
        let mut c = procs::command(exe);
        c.args(args).stdout(Stdio::null()).stderr(Stdio::null());
        c.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | if breakaway { CREATE_BREAKAWAY_FROM_JOB } else { 0 });
        match c.spawn() {
            Ok(_) => return Ok(()),
            Err(e) if breakaway && e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => breakaway = false,
            Err(e) => return Err(e),
        }
    }
}

/// The copy's run: waits up to a minute for the uninstall `wait_pid` to exit, removes `root` when it may, then
/// starts the command that removes the copy. What happened goes to `%TEMP%\streamloop-uninstall.log`.
pub fn finish(root: &Path, wait_pid: u32, keep_settings: bool) -> Result<(), String> {
    let temp = std::env::temp_dir();
    let log_path = temp.join(LOG_NAME);
    let own = match std::env::current_exe() {
        Ok(own) => own,
        Err(e) => {
            let line = format!("This copy's own path could not be read ({e}), so nothing was removed.");
            Log::append(&log_path).line(&line);
            return Err(line);
        }
    };
    let protected = protected_folders();
    let result = finish_with(&Finish { root, wait_pid, keep_settings, own_exe: &own, protected: &protected, wait_limit: WAIT_FOR_ORIGINAL, tries: DELETE_TRIES, log: &log_path });
    let log = Log::append(&log_path);
    if !is_temp_copy(&own, &temp) {
        log.line(&format!("{} is not a copy in the temporary folder, so it stays.", own.display()));
    } else if let Err(e) = self_delete_command(&own).spawn() {
        log.line(&format!("This copy could not remove itself ({e}), so it stays in {}.", temp.display()));
    }
    result
}

pub(crate) struct Finish<'a> {
    pub root: &'a Path,
    pub wait_pid: u32,
    pub keep_settings: bool,
    pub own_exe: &'a Path,
    pub protected: &'a [PathBuf],
    pub wait_limit: Duration,
    /// Passes over the files while some are still held.
    pub tries: u32,
    pub log: &'a Path,
}

pub(crate) fn finish_with(f: &Finish) -> Result<(), String> {
    let log = Log::append(f.log);
    let root = full_path(f.root);
    let keeping = if f.keep_settings { ", keeping its settings and sign-ins," } else { "" };
    log.line(&format!("Removing {}{keeping} once process {} has exited.", root.display(), f.wait_pid));
    if let Err(why) = wait_for_exit(f.wait_pid, &Layout::new(&root).exe, f.wait_limit) {
        let line = format!("{why}, so nothing was removed.");
        log.line(&line);
        return Err(line);
    }
    if let Err(refusal) = check_root(&root, f.own_exe, f.protected) {
        let line = refusal.log_line(&root);
        log.line(&line);
        return Err(line);
    }
    remove_root(&root, f.keep_settings, f.tries, &log)
}

/// Waits up to `limit` for `pid` to exit. A PID that is gone, or that now names a process of another exe than
/// `exe`, counts as exited.
fn wait_for_exit(pid: u32, exe: &Path, limit: Duration) -> Result<(), String> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };
    // Below INFINITE, which is u32::MAX.
    let ms = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX - 1).min(u32::MAX - 1);
    // SAFETY: the handle is checked before use and closed after it; `buf` holds `len` UTF-16 units.
    let exited = unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return Ok(());
        }
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        let image = (QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0)
            .then(|| PathBuf::from(OsString::from_wide(&buf[..len as usize])));
        let another = image.is_some_and(|image| !same_path(&image, exe));
        let exited = another || WaitForSingleObject(process, ms) == WAIT_OBJECT_0;
        CloseHandle(process);
        exited
    };
    if exited {
        Ok(())
    } else {
        Err(format!("Process {pid} was still running after {} s", limit.as_secs()))
    }
}

/// Whether a name at the top of an install is StreamLoop's own: its exe and the exe's update leftovers, its folders,
/// and the files a 3.x ZIP shipped. Anything else there is the user's and stays.
pub(crate) fn is_own(name: &str) -> bool {
    let name = name.to_lowercase();
    let own_exe = |ext: &str| matches!(ext, "old" | "bad" | "part") || ext.strip_prefix("old-").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    matches!(name.as_str(), "streamloop.exe" | "app" | "data" | "ffmpeg" | "yt-dlp" | "supervisor" | "_update" | "_install" | "start.bat" | "readme.txt")
        || name.strip_prefix("streamloop.exe.").is_some_and(own_exe)
}

/// Removes StreamLoop's own entries from the root, or with `keep_settings` all of them but the kept files, in
/// passes a second apart while something is still held. The root goes only when nothing is left in it.
fn remove_root(root: &Path, keep_settings: bool, tries: u32, log: &Log) -> Result<(), String> {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if !is_own(&entry.file_name().to_string_lossy()) {
            log.line(&format!("{} is not StreamLoop's, so it stays.", entry.path().display()));
        }
    }
    let mut pass = 1;
    loop {
        let failed = removal_pass(root, keep_settings);
        if failed.is_empty() {
            let line = match (root.exists(), keep_settings) {
                (false, _) => format!("{} is removed.", root.display()),
                (true, true) => format!("StreamLoop is removed from {}, apart from the settings and the sign-in.", root.display()),
                (true, false) => format!("StreamLoop is removed from {}, and the folder stays for what is left in it.", root.display()),
            };
            log.line(&line);
            return Ok(());
        }
        if pass >= tries {
            for (path, e) in &failed {
                log.line(&format!("{} could not be removed ({e}).", path.display()));
            }
            return Err(format!("{} of what is in {} could not be removed", failed.len(), root.display()));
        }
        pass += 1;
        std::thread::sleep(DELETE_RETRY_EVERY);
    }
}

fn removal_pass(root: &Path, keep_settings: bool) -> Vec<(PathBuf, io::Error)> {
    let mut failed = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return failed,
        Err(e) => {
            failed.push((root.to_path_buf(), e));
            return failed;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if !is_own(&name) {
            continue;
        }
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                failed.push((path, e));
                continue;
            }
        };
        if keep_settings && !meta.file_type().is_symlink() && meta.is_dir() && KEPT.iter().any(|k| k.starts_with(&format!("{name}/"))) {
            clear(&path, &name, &mut failed);
            let _ = std::fs::remove_dir(&path);
        } else if let Err(e) = remove_entry(&path, &meta) {
            failed.push((path, e));
        }
    }
    // Goes only when nothing is left in it.
    let _ = std::fs::remove_dir(root);
    failed
}

/// Removes everything under `dir` but the kept files; `rel` is `dir` below the root. A folder that leads to a kept
/// file is gone into, and removed once nothing is left in it.
fn clear(dir: &Path, rel: &str, failed: &mut Vec<(PathBuf, io::Error)>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return failed.push((dir.to_path_buf(), e)),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_lowercase();
        let here = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                failed.push((path, e));
                continue;
            }
        };
        let link = meta.file_type().is_symlink();
        if !link && meta.is_dir() && KEPT.iter().any(|k| k.starts_with(&format!("{here}/"))) {
            clear(&path, &here, failed);
            let _ = std::fs::remove_dir(&path);
        } else if !(!link && meta.is_file() && KEPT.contains(&here.as_str())) {
            if let Err(e) = remove_entry(&path, &meta) {
                failed.push((path, e));
            }
        }
    }
}

/// A link goes as a link, whatever it points at; a folder with everything in it; a file even when it is read-only.
fn remove_entry(path: &Path, meta: &std::fs::Metadata) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    let kind = meta.file_type();
    if kind.is_symlink() {
        if kind.is_symlink_dir() { std::fs::remove_dir(path) } else { std::fs::remove_file(path) }
    } else if kind.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && meta.permissions().readonly() => {
                let mut writable = meta.permissions();
                writable.set_readonly(false);
                std::fs::set_permissions(path, writable)?;
                std::fs::remove_file(path)
            }
            other => other,
        }
    }
}

/// `%SystemRoot%\System32\cmd.exe /d /c ping -n 3 127.0.0.1 >nul & del "COPY"`: removes the copy about two seconds
/// later, once it has exited.
pub fn self_delete_command(copy: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let system = std::env::var_os("SystemRoot").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let mut c = procs::command(system.join("System32").join("cmd.exe"));
    // One raw argument, since cmd does not read its command line by the quoting rules Command writes.
    let mut line = OsString::from(r#"/d /c ping -n 3 127.0.0.1 >nul & del ""#);
    line.push(copy.as_os_str());
    line.push("\"");
    c.raw_arg(line).stdout(Stdio::null()).stderr(Stdio::null());
    c
}

/// Whether `exe` is an uninstall's copy: `streamloop-uninstall-PID.exe` in `temp`. Only such a copy removes itself.
pub fn is_temp_copy(exe: &Path, temp: &Path) -> bool {
    let named = exe.file_name().and_then(OsStr::to_str).is_some_and(|name| {
        let name = name.to_lowercase();
        name.strip_prefix(COPY_PREFIX).and_then(|rest| rest.strip_suffix(".exe")).is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
    });
    named && exe.parent().is_some_and(|dir| same_path(dir, temp))
}

/// Whether this exe's copy may remove the install at `root`; the plain reason when not, which goes to the log too.
pub fn check(root: &Path) -> Result<(), String> {
    let root = full_path(root);
    let copy = resolved_dir(&std::env::temp_dir()).join(format!("{COPY_PREFIX}{}.exe", std::process::id()));
    check_root(&root, &copy, &protected_folders()).map_err(|refusal| {
        Log::create(&std::env::temp_dir().join(LOG_NAME)).line(&refusal.log_line(&root));
        refusal.user_text(&root)
    })
}

/// Quits the install at `root` as the app's Quit does and waits for its keeper and its app: the `quit` that
/// `uninstall` is given outside tests.
pub fn quit_streamloop(root: &Path) -> Result<(), String> {
    quit_then_app_gone(root, &quit_and_wait)
}

/// `quit`, then the app's lock: an app still running once the files are gone would start StreamLoop again, which
/// writes a new config and registers the install anew.
fn quit_then_app_gone(root: &Path, quit: &dyn Fn(&Path) -> Result<(), QuitError>) -> Result<(), String> {
    quit(root).map_err(|e| e.reason().to_string())?;
    if NamedMutex::exists(&instance::names(Some(root)).app) {
        return Err(crate::quit::did_not_stop().reason().to_string());
    }
    Ok(())
}

/// `\\?\C:\x` as `C:\x`; any other path as it is.
pub(crate) fn plain_path(p: PathBuf) -> PathBuf {
    let mut parts = p.components();
    match parts.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(letter) => {
                let rest: PathBuf = parts.filter(|c| matches!(c, Component::Normal(_))).collect();
                PathBuf::from(format!("{}:\\", char::from(letter))).join(rest)
            }
            _ => p,
        },
        _ => p,
    }
}

/// The console's last line once the copy has the files, which it removes a moment later.
pub fn being_removed_line(root: &Path, keep_settings: bool) -> String {
    if keep_settings {
        format!("StreamLoop is being removed from this PC. Your settings and sign-ins stay in {} for when you install it again.", root.display())
    } else {
        "StreamLoop is being removed from this PC.".to_string()
    }
}

/// A console that went away loses the line; the uninstall goes on.
fn say(line: &str) {
    let _ = writeln!(io::stdout(), "{line}");
}

fn tell(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}

/// `streamloop.exe uninstall`: the dialog (`dialog`, given the install's root, answers whether the copy runs),
/// `--quiet` on the console, or the temp copy's `--finish`. The install is the folder of this exe. 0 once the copy
/// runs, 1 when not (the dialog's Cancel included, as installers report a cancel), 64 for bad arguments.
pub fn uninstall_main(args: Vec<String>, dialog: &dyn Fn(PathBuf) -> bool) -> i32 {
    // The copy outlives this process, so a caller reading this output to the end would otherwise wait for it.
    procs::keep_std_handles_from_children();
    let parsed = match parse_uninstall(&args) {
        Ok(parsed) => parsed,
        Err(usage) => {
            tell(&usage);
            return EXIT_USAGE;
        }
    };
    if let UninstallArgs::Finish { root, wait, keep_settings } = parsed {
        return if finish(&root, wait, keep_settings).is_ok() { 0 } else { EXIT_FAILED };
    }
    let Some(root) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(full_path)) else {
        tell(&format!("{NOT_REMOVED}it could not find its own file. {NOTHING_CHANGED}"));
        return EXIT_FAILED;
    };
    match parsed {
        UninstallArgs::Quiet { remove_settings } => quiet(&root, !remove_settings),
        _ => {
            if dialog(root) { 0 } else { EXIT_FAILED }
        }
    }
}

fn quiet(root: &Path, keep_settings: bool) -> i32 {
    if let Err(text) = check(root) {
        tell(&text);
        return EXIT_FAILED;
    }
    let var = |name: &str| std::env::var(name).ok();
    if let Some(warning) = registration::half_set_warning(var("STREAMLOOP_TEST_UNINSTALL_KEY").as_deref(), var("STREAMLOOP_TEST_START_MENU_DIR").as_deref()) {
        tell(warning);
    }
    let targets = match Targets::from_env() {
        Ok(targets) => targets,
        Err(e) => {
            Log::create(&std::env::temp_dir().join(LOG_NAME)).line(&format!("The Start menu folder could not be found ({e})."));
            tell(NO_START_MENU);
            return EXIT_FAILED;
        }
    };
    say("Removing StreamLoop...");
    match uninstall(root, keep_settings, &targets, &quit_streamloop) {
        Ok(()) => {
            say(&being_removed_line(root, keep_settings));
            0
        }
        Err(text) => {
            tell(&text);
            EXIT_FAILED
        }
    }
}

#[cfg(test)]
mod tests;
