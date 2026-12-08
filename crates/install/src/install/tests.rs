use super::*;
use std::collections::HashMap;
use std::sync::Mutex;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use streamloop_common::manifest::ExeEntry;
use streamloop_common::paths::PART_PATHS;

use crate::testing::TestTargets;

const VERSION: &str = "3.3.0";
const NEW_EXE: &[u8] = b"the new streamloop.exe";

fn part_bytes(rel: &str) -> Vec<u8> {
    format!("new {rel}").into_bytes()
}

fn url_of(rel: &str) -> String {
    format!("http://127.0.0.1:8791/{}", rel.rsplit('/').next().unwrap())
}

fn sha(bytes: &[u8]) -> String {
    let mut hashing = Hashing::new(io::sink());
    hashing.write_all(bytes).unwrap();
    hashing.finish().1
}

/// The release's manifest, pretty-printed so a copy that was parsed and written again would differ from it.
fn manifest_with(exe: &[u8], change: impl FnOnce(&mut Manifest)) -> Vec<u8> {
    let parts = PART_PATHS
        .iter()
        .map(|rel| Part { path: rel.to_string(), version: "1".into(), url: url_of(rel), sha256: sha(&part_bytes(rel)), size: part_bytes(rel).len() as u64, update: *rel != "yt-dlp/yt-dlp.exe" })
        .collect();
    let mut m = Manifest { version: VERSION.into(), exe: ExeEntry { name: "streamloop-v3.3.0.exe".into(), sha256: sha(exe), size: exe.len() as u64 }, parts };
    change(&mut m);
    serde_json::to_vec_pretty(&m).unwrap()
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn sign(key: &SigningKey, bytes: &[u8]) -> String {
    STANDARD.encode(key.sign(bytes).to_bytes())
}

/// A release in memory: its manifest and signature, and each part's bytes by URL.
struct FakeSource {
    manifest: Vec<u8>,
    signature: String,
    key: [u8; 32],
    served: HashMap<String, Vec<u8>>,
    /// A URL whose download breaks off after this many bytes.
    stop: Option<(String, usize)>,
    /// A URL whose download finds the disk full after its first bytes.
    full: Option<String>,
    asked: Mutex<Vec<String>>,
}

impl FakeSource {
    fn new(manifest: Vec<u8>) -> FakeSource {
        let signature = sign(&key(7), &manifest);
        let served = PART_PATHS.iter().map(|rel| (url_of(rel), part_bytes(rel))).collect();
        FakeSource { manifest, signature, key: key(7).verifying_key().to_bytes(), served, stop: None, full: None, asked: Mutex::new(Vec::new()) }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    fn downloads(&self) -> Vec<String> {
        self.asked().into_iter().filter(|a| a.starts_with("http")).collect()
    }
}

impl ReleaseSource for FakeSource {
    fn manifest(&self, version: &str) -> Result<(Vec<u8>, String), SourceError> {
        self.asked.lock().unwrap().push(format!("manifest {version}"));
        Ok((self.manifest.clone(), self.signature.clone()))
    }

    /// Hands the bytes over four at a time, as a connection does in chunks.
    fn download(&self, url: &str, to: &mut dyn Write, progress: &mut dyn FnMut(u64)) -> Result<u64, SourceError> {
        self.asked.lock().unwrap().push(url.to_string());
        let bytes = self.served.get(url).ok_or_else(|| SourceError::Refused(format!("{url} is not there")))?;
        let stop_at = self.stop.as_ref().filter(|(u, _)| u == url).map(|(_, n)| *n);
        let mut sent = 0;
        for chunk in bytes.chunks(4) {
            if stop_at.is_some_and(|n| sent >= n) {
                return Err(SourceError::Stopped("the connection broke off".into()));
            }
            if sent > 0 && self.full.as_deref() == Some(url) {
                return Err(SourceError::Write(io::Error::from_raw_os_error(112)));
            }
            to.write_all(chunk).map_err(SourceError::Write)?;
            sent += chunk.len();
            progress(sent as u64);
        }
        Ok(sent as u64)
    }

    fn release_key(&self) -> [u8; 32] {
        self.key
    }

    fn test_releases(&self) -> bool {
        true
    }
}

/// Windows in memory, except the registration, which goes to a test key and a temp Start menu folder.
struct FakeEnv {
    free: Mutex<u64>,
    targets: TestTargets,
    log: PathBuf,
    running: Mutex<bool>,
    quit_answer: Mutex<Result<(), String>>,
    autostart_fails: Mutex<bool>,
    calls: Mutex<Vec<(&'static str, PathBuf)>>,
}

impl FakeEnv {
    fn new(log: PathBuf) -> FakeEnv {
        FakeEnv {
            free: Mutex::new(u64::MAX),
            targets: TestTargets::new(),
            log,
            running: Mutex::new(false),
            quit_answer: Mutex::new(Ok(())),
            autostart_fails: Mutex::new(false),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().iter().map(|(name, _)| *name).collect()
    }

    fn roots(&self) -> Vec<PathBuf> {
        self.calls.lock().unwrap().iter().map(|(_, root)| root.clone()).collect()
    }

    fn call(&self, name: &'static str, root: &Path) {
        self.calls.lock().unwrap().push((name, root.to_path_buf()));
    }
}

impl InstallEnv for FakeEnv {
    fn free_bytes(&self, _dir: &Path) -> io::Result<u64> {
        Ok(*self.free.lock().unwrap())
    }

    fn targets(&self) -> Targets {
        self.targets.targets.clone()
    }

    fn set_autostart(&self, root: &Path) -> io::Result<()> {
        self.call("autostart", root);
        if *self.autostart_fails.lock().unwrap() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the registry refused the write"));
        }
        Ok(())
    }

    fn running(&self, root: &Path) -> bool {
        self.call("running", root);
        *self.running.lock().unwrap()
    }

    fn quit(&self, root: &Path) -> Result<(), String> {
        self.call("quit", root);
        let answer = self.quit_answer.lock().unwrap().clone();
        if answer.is_ok() {
            *self.running.lock().unwrap() = false;
        }
        answer
    }

    fn start_installed(&self, root: &Path) -> io::Result<()> {
        self.call("start", root);
        Ok(())
    }

    fn log_path(&self) -> PathBuf {
        self.log.clone()
    }
}

struct Fixture {
    tmp: tempfile::TempDir,
    /// A folder that does not exist yet, under a user name with a space and non-ASCII letters.
    dir: PathBuf,
    self_exe: PathBuf,
    manifest: Vec<u8>,
    source: FakeSource,
    env: FakeEnv,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture::with_manifest(manifest_with(NEW_EXE, |_| {}))
    }

    fn with_manifest(manifest: Vec<u8>) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let self_exe = tmp.path().join("Downloads").join("streamloop-v3.3.0.exe");
        std::fs::create_dir_all(self_exe.parent().unwrap()).unwrap();
        std::fs::write(&self_exe, NEW_EXE).unwrap();
        let env = FakeEnv::new(tmp.path().join("streamloop-install.log"));
        let dir = tmp.path().join("Åsa Öberg").join("AppData").join("Local").join("Programs").join("StreamLoop");
        Fixture { source: FakeSource::new(manifest.clone()), manifest, self_exe, env, dir, tmp }
    }

    fn request(&self) -> InstallRequest {
        InstallRequest { dir: self.dir.clone(), autostart: true, version: VERSION.into(), self_exe: self.self_exe.clone() }
    }

    fn install(&self) -> Result<PathBuf, InstallError> {
        install(&self.request(), &self.source, &self.env, &mut |_| {})
    }

    fn layout(&self) -> Layout {
        Layout::new(&self.dir)
    }

    fn parts_bytes(&self) -> u64 {
        PART_PATHS.iter().map(|rel| part_bytes(rel).len() as u64).sum()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.env.log).unwrap_or_default()
    }

    fn registered(&self) -> Option<(PathBuf, String)> {
        registration::registered_root(&self.env.targets.targets)
    }
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Every file under `dir`, relative to it, with `/` between names.
fn files_under(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, top: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, top, out);
            } else {
                out.push(path.strip_prefix(top).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

const OLD_CONFIG: &str = r#"{ "port": 7655, "playlists": [{ "id": "PLkept" }] }"#;

/// A 3.2.2 install as the ZIP left it: its exe, two of its parts, its settings, a sign-in, a log and its manifest.
fn old_install(dir: &Path) {
    let l = Layout::new(dir);
    write(&l.exe, b"old exe");
    write(&l.ffmpeg, b"old ffmpeg");
    write(&l.slate, b"old slate");
    write(&l.config, OLD_CONFIG.as_bytes());
    write(&l.app_logs.join("streamloop-2026-12-07.log"), b"a line from yesterday");
    write(&l.twitch_auth, br#"{"channel":{"login":"kept"}}"#);
    write(&l.keeper_record, br#"{"keeperPid":4100}"#);
    write(&l.saved_manifest, b"the 3.2.2 manifest");
    write(&l.start_bat, b"@echo off");
}

#[test]
fn install_puts_the_exe_and_every_part_in_place_registers_and_starts() {
    // Arrange
    let f = Fixture::new();
    let mut seen = Vec::new();

    // Act
    let root = install(&f.request(), &f.source, &f.env, &mut |p| seen.push(p)).unwrap();

    // Assert
    let l = f.layout();
    assert!(same_path(&root, &f.dir), "{}", root.display());
    assert_eq!(read(&l.exe), NEW_EXE);
    for rel in PART_PATHS {
        assert_eq!(read(&l.part(rel)), part_bytes(rel), "{rel}");
    }
    assert_eq!(read(&l.config), DEFAULT_CONFIG.as_bytes());
    assert!(!l.install_tmp.exists(), "_install is gone");
    assert!(files_under(&f.dir).iter().all(|name| !name.ends_with(".old")), "{:?}", files_under(&f.dir));
    assert_eq!(f.registered(), Some((root.clone(), VERSION.to_string())));
    assert!(f.env.targets.start_menu_dir().join("StreamLoop.lnk").is_file());
    assert_eq!(f.env.calls(), ["autostart", "start"], "a new folder has nothing running to quit");
    assert!(f.env.roots().iter().all(|r| same_path(r, &f.dir)));
    let total = f.parts_bytes();
    assert_eq!(seen.first(), Some(&Progress { received: 0, total }));
    assert_eq!(seen.last(), Some(&Progress { received: total, total }));
    assert!(seen.windows(2).all(|w| w[0].received <= w[1].received));
}

#[test]
fn the_verified_manifest_is_saved_as_data_manifest_json_byte_for_byte() {
    // Arrange
    let f = Fixture::new();

    // Act
    f.install().unwrap();

    // Assert
    assert_eq!(read(&f.layout().saved_manifest), f.manifest, "repair reads the manifest written at install");
}

#[test]
fn install_refuses_a_folder_with_files_that_is_not_an_install() {
    // Arrange
    let f = Fixture::new();
    write(&f.dir.join("notes.txt"), b"mine");

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::FolderNotEmpty);
    assert_eq!(error.user_text(), "That folder already has files in it. Pick an empty folder or a new one.");
    assert_eq!(files_under(&f.dir), ["notes.txt"]);
    assert!(f.source.asked().is_empty(), "nothing was fetched");
    assert!(f.env.calls().is_empty());
    assert_eq!(f.registered(), None);
}

#[test]
fn install_refuses_when_free_space_is_below_parts_plus_1_gb() {
    // Arrange
    let f = Fixture::new();
    let needed = NEW_EXE.len() as u64 + f.parts_bytes();
    *f.env.free.lock().unwrap() = needed + VIDEO_ROOM - 1;

    // Act
    let error = f.install().unwrap_err();

    // Assert
    let drive = format!("{}:", f.dir.to_string_lossy().chars().next().unwrap().to_ascii_uppercase());
    assert_eq!(error, InstallError::NoSpace { drive: drive.clone(), needed_mb: 1 });
    assert_eq!(error.user_text(), format!("There is not enough free space on {drive}. StreamLoop needs about 1 MB, plus room for the videos it keeps ready."));
    assert!(!f.dir.exists(), "nothing was written");
    assert!(f.source.downloads().is_empty());
}

#[test]
fn free_space_of_the_parts_plus_1_gb_is_enough() {
    // Arrange
    let f = Fixture::new();
    *f.env.free.lock().unwrap() = NEW_EXE.len() as u64 + f.parts_bytes() + VIDEO_ROOM;

    // Act
    let result = f.install();

    // Assert
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn a_download_that_stops_undoes_this_runs_files_and_says_so() {
    // Arrange: the third part's download breaks off half way
    let mut f = Fixture::new();
    f.source.stop = Some((url_of(PART_PATHS[2]), 8));

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::DownloadStopped);
    assert_eq!(error.user_text(), "StreamLoop could not be installed: the download stopped. Check the internet connection.");
    assert!(!f.tmp.path().join("Åsa Öberg").exists(), "every folder this run made is gone");
    assert_eq!(f.registered(), None);
    assert!(f.env.calls().is_empty(), "nothing was started");
    let log = f.log();
    assert!(log.contains(&format!("The download of {} from {}", PART_PATHS[2], url_of(PART_PATHS[2]))), "{log}");
    assert!(log.contains("the connection broke off"), "the full error is in the log: {log}");
}

#[test]
fn a_failed_install_into_an_empty_folder_leaves_the_folder_there_and_empty() {
    // Arrange
    let mut f = Fixture::new();
    std::fs::create_dir_all(&f.dir).unwrap();
    f.source.stop = Some((url_of(PART_PATHS[5]), 4));

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::DownloadStopped);
    assert!(f.dir.is_dir(), "a folder that was there stays");
    assert_eq!(std::fs::read_dir(&f.dir).unwrap().count(), 0);
}

#[test]
fn a_part_that_does_not_match_the_manifest_is_not_used() {
    // Arrange: the same length, other bytes
    let mut f = Fixture::new();
    let mut evil = part_bytes(PART_PATHS[0]);
    evil[0] = b'N';
    f.source.served.insert(url_of(PART_PATHS[0]), evil);

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NotWhatReleaseLists);
    assert_eq!(error.user_text(), "StreamLoop could not be installed: a downloaded file was not what this release lists, so it was not used.");
    assert!(!f.dir.exists());
    assert!(f.log().contains("has SHA-256"), "{}", f.log());
}

#[test]
fn a_part_longer_than_the_manifest_lists_is_cut_off_and_not_used() {
    // Arrange
    let mut f = Fixture::new();
    let mut longer = part_bytes(PART_PATHS[1]);
    longer.extend_from_slice(&[0; 4096]);
    f.source.served.insert(url_of(PART_PATHS[1]), longer);

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NotWhatReleaseLists);
    assert!(!f.dir.exists());
    assert!(f.log().contains("sent more than"), "{}", f.log());
}

#[test]
fn a_disk_that_fills_during_the_download_says_so_and_leaves_nothing() {
    // Arrange
    let mut f = Fixture::new();
    f.source.full = Some(url_of(PART_PATHS[3]));

    // Act
    let error = f.install().unwrap_err();

    // Assert
    let drive = drive_of(&f.dir);
    assert_eq!(error, InstallError::DiskFull { drive: drive.clone() });
    assert_eq!(error.user_text(), format!("StreamLoop could not be installed: there is not enough free space on {drive}."));
    assert!(!f.tmp.path().join("Åsa Öberg").exists());
}

#[test]
fn the_running_exe_must_match_the_manifests_exe() {
    // Arrange: the downloaded exe is not the one the release lists
    let f = Fixture::new();
    std::fs::write(&f.self_exe, b"the new streamloop.exb").unwrap();

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NotWhatReleaseLists);
    assert!(!f.dir.exists(), "nothing was written");
    assert!(f.source.downloads().is_empty());
}

#[test]
fn a_bad_signature_installs_nothing() {
    // Arrange: the manifest signed by another key
    let mut f = Fixture::new();
    f.source.signature = sign(&key(8), &f.manifest);

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NotWhatReleaseLists);
    assert!(!f.dir.exists(), "nothing was written");
    assert!(f.source.downloads().is_empty());
    assert!(f.log().contains("signature"), "{}", f.log());
}

#[test]
fn a_manifest_for_another_version_installs_nothing() {
    // Arrange
    let f = Fixture::with_manifest(manifest_with(NEW_EXE, |m| m.version = "3.3.1".into()));

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NotWhatReleaseLists);
    assert!(!f.dir.exists());
}

#[test]
fn a_manifest_naming_a_part_off_the_allowed_hosts_or_with_an_unreadable_checksum_installs_nothing() {
    // Arrange
    let off_host = Fixture::with_manifest(manifest_with(NEW_EXE, |m| m.parts[0].url = "https://example.com/ffmpeg.exe".into()));
    let dotted = Fixture::with_manifest(manifest_with(NEW_EXE, |m| m.parts[0].url = "http://127.0.0.1:8791/a/../ffmpeg.exe".into()));
    let upper = Fixture::with_manifest(manifest_with(NEW_EXE, |m| m.parts[0].sha256 = m.parts[0].sha256.to_uppercase()));

    for f in [off_host, dotted, upper] {
        // Act
        let error = f.install().unwrap_err();

        // Assert
        assert_eq!(error, InstallError::NotWhatReleaseLists);
        assert!(!f.dir.exists());
        assert!(f.source.downloads().is_empty());
    }
}

#[test]
fn install_over_a_running_install_quits_it_keeps_config_and_data_and_starts_it() {
    // Arrange
    let f = Fixture::new();
    old_install(&f.dir);
    *f.env.running.lock().unwrap() = true;
    let l = f.layout();

    // Act
    f.install().unwrap();

    // Assert
    assert_eq!(f.env.calls(), ["running", "quit", "autostart", "start"]);
    assert_eq!(read(&l.exe), NEW_EXE);
    assert_eq!(read(&l.ffmpeg), part_bytes("ffmpeg/ffmpeg.exe"));
    assert_eq!(read(&l.slate), part_bytes("supervisor/slate.mp4"));
    assert_eq!(read(&l.deno), part_bytes("yt-dlp/deno.exe"));
    assert_eq!(read(&l.config), OLD_CONFIG.as_bytes(), "the settings and the key stay");
    assert_eq!(read(&l.twitch_auth), br#"{"channel":{"login":"kept"}}"#);
    assert_eq!(read(&l.keeper_record), br#"{"keeperPid":4100}"#);
    assert_eq!(read(&l.app_logs.join("streamloop-2026-12-07.log")), b"a line from yesterday");
    assert_eq!(read(&l.saved_manifest), f.manifest);
    assert!(!l.exe_old.exists() && !Layout::old_of(&l.ffmpeg).exists(), "the .old files Windows let go of are gone");
    assert!(!l.install_tmp.exists());
}

#[test]
fn a_reinstall_writes_the_settings_only_when_they_are_missing() {
    // Arrange: an install that is not running and has lost its config.json
    let f = Fixture::new();
    old_install(&f.dir);
    std::fs::remove_file(f.layout().config).unwrap();

    // Act
    f.install().unwrap();

    // Assert
    assert_eq!(read(&f.layout().config), DEFAULT_CONFIG.as_bytes());
    assert_eq!(read(&f.layout().twitch_auth), br#"{"channel":{"login":"kept"}}"#);
    assert_eq!(f.env.calls(), ["running", "autostart", "start"]);
}

#[test]
fn a_reinstall_clears_an_update_the_old_install_left_part_way() {
    // Arrange
    let f = Fixture::new();
    old_install(&f.dir);
    write(&f.layout().landed, br#"{"from":"3.2.1","to":"3.2.2","onAir":true}"#);
    write(&f.layout().staged_exe, b"a staged exe");

    // Act
    f.install().unwrap();

    // Assert
    assert!(!f.layout().update_dir.exists(), "its files were all replaced, so nothing is left to confirm or put back");
}

#[test]
fn an_over_install_whose_step_fails_puts_every_old_file_back_and_starts_it_again() {
    // Arrange: a running install registered as 3.2.2; autostart, the last step, fails
    let f = Fixture::new();
    old_install(&f.dir);
    let before = files_under(&f.dir);
    registration::register(&f.env.targets.targets, &f.dir, "3.2.2", 1).unwrap();
    *f.env.running.lock().unwrap() = true;
    *f.env.autostart_fails.lock().unwrap() = true;
    let l = f.layout();

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::CannotWrite);
    assert_eq!(error.user_text(), "StreamLoop could not be installed: the folder can't be written to.");
    assert_eq!(files_under(&f.dir), before, "nothing new is left and nothing old is missing");
    assert_eq!(read(&l.exe), b"old exe");
    assert_eq!(read(&l.ffmpeg), b"old ffmpeg");
    assert_eq!(read(&l.config), OLD_CONFIG.as_bytes());
    assert_eq!(read(&l.saved_manifest), b"the 3.2.2 manifest");
    assert_eq!(f.registered(), Some((full_path(&f.dir), "3.2.2".to_string())));
    assert_eq!(f.env.calls(), ["running", "quit", "autostart", "start"], "the install that was quit is started again");
}

#[test]
fn a_failed_first_install_takes_its_registration_back() {
    // Arrange
    let f = Fixture::new();
    *f.env.autostart_fails.lock().unwrap() = true;

    // Act
    f.install().unwrap_err();

    // Assert
    assert_eq!(f.registered(), None);
    assert!(!f.env.targets.start_menu_dir().join("StreamLoop.lnk").exists());
    assert!(!f.tmp.path().join("Åsa Öberg").exists());
}

#[test]
fn a_quit_the_running_install_refuses_fails_the_install_and_leaves_it_as_it_was() {
    // Arrange
    let f = Fixture::new();
    old_install(&f.dir);
    let before = files_under(&f.dir);
    *f.env.running.lock().unwrap() = true;
    *f.env.quit_answer.lock().unwrap() = Err("An update is running. Try again when it is done.".into());

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NotStopped("An update is running. Try again when it is done.".into()));
    assert_eq!(
        error.user_text(),
        "StreamLoop could not be installed: the StreamLoop already in that folder did not stop. An update is running. Try again when it is done."
    );
    assert_eq!(files_under(&f.dir), before);
    assert_eq!(read(&f.layout().exe), b"old exe");
    assert_eq!(f.env.calls(), ["running", "quit"], "it still runs, so it is not started again");
}

#[test]
fn the_log_names_each_step() {
    // Arrange
    let f = Fixture::new();

    // Act
    f.install().unwrap();

    // Assert
    let log = f.log();
    for step in ["Installing StreamLoop 3.3.0 into", "is signed by StreamLoop", "This exe was copied in.", "Downloaded ffmpeg/ffmpeg.exe", "are in place", "default settings", "Settings, Apps", "Started StreamLoop.", "Installed."] {
        assert!(log.contains(step), "{step} is missing from:\n{log}");
    }
}

/// A process running from a copy of cmd.exe, ended with its children when dropped.
#[cfg(windows)]
struct Running(std::process::Child);

#[cfg(windows)]
impl Drop for Running {
    fn drop(&mut self) {
        procs::kill_tree(self.0.id());
        let _ = self.0.wait();
    }
}

#[cfg(windows)]
#[test]
fn an_old_exe_that_still_runs_stays_as_old_and_the_install_goes_on() {
    // Arrange: the old install's streamloop.exe runs, as an app of it that is still open does
    let f = Fixture::new();
    old_install(&f.dir);
    let l = f.layout();
    let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    std::fs::copy(system.join("System32").join("cmd.exe"), &l.exe).unwrap();
    let _running = Running(procs::command(&l.exe).args(["/d", "/c", "pause"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());

    // Act
    let result = f.install();

    // Assert
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(read(&l.exe), NEW_EXE);
    assert!(l.exe_old.is_file(), "the exe that runs stays as .old");
    assert!(std::fs::remove_file(&l.exe_old).is_err(), "it is still held");
    assert!(f.log().contains("is still in use"), "{}", f.log());
}

#[test]
fn the_drive_is_named_by_its_letter_or_its_share() {
    // Act, assert
    assert_eq!(drive_of(Path::new(r"c:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop")), "C:");
    assert_eq!(drive_of(Path::new(r"\\?\D:\StreamLoop")), "D:");
    assert_eq!(drive_of(Path::new(r"\\box\share\StreamLoop")), r"\\box\share");
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// An install folder whose config names `port`.
fn install_on_port(port: u16) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(&Layout::new(dir.path()).config, format!(r#"{{ "port": {port} }}"#).as_bytes());
    dir
}

#[test]
fn an_install_whose_keeper_holds_its_mutex_counts_as_running() {
    // Arrange: nothing on its port, as while its keeper waits out the 10 s before a restart
    let dir = install_on_port(free_port());
    let root = full_path(dir.path());
    let _keeper = NamedMutex::take(&instance::names(Some(&root)).keeper).unwrap();

    // Act
    let runs = running(&root);

    // Assert
    assert!(runs);
}

#[test]
fn an_install_with_nothing_on_its_port_and_no_keeper_is_not_running() {
    // Arrange
    let dir = install_on_port(free_port());

    // Act
    let runs = running(&full_path(dir.path()));

    // Assert
    assert!(!runs);
}

#[test]
fn a_port_answered_by_a_program_outside_the_install_does_not_count_as_it_running() {
    // Arrange: the install's port answers, but from this test, which does not run from the install's folder
    let server = crate::test_server::Server::start(|_, _| crate::test_server::Reply::ok("{}"));
    let dir = install_on_port(server.port);
    let root = full_path(dir.path());
    assert!(status_answers(server.port));

    // Act
    let runs = running(&root);

    // Assert
    assert!(!runs, "another StreamLoop on the same port is never quit");
}

#[cfg(windows)]
#[test]
fn free_space_is_read_on_the_drive_of_a_folder_not_made_yet() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();

    // Act
    let free = free_bytes(&dir.path().join("not").join("made"));

    // Assert
    assert!(free.unwrap() > 0);
}
