use super::*;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use streamloop_common::instance::{self, NamedMutex};
use streamloop_common::manifest::{ExeEntry, RELEASE_PUBLIC_KEY};
use streamloop_common::paths::same_path;
use streamloop_common::procs;

use super::real::{app_holds_lock, failed_quit, quit_install, status_answers};
use crate::autostart::FakeAutostart;
use crate::quit;
use crate::test_server::{Reply, Server};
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
        FakeSource { manifest, signature, served, stop: None, full: None, asked: Mutex::new(Vec::new()) }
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
}

/// The key the fake release is signed with, and downloads from the local test server only.
fn test_trust() -> Trust {
    Trust { key: key(7).verifying_key().to_bytes(), test_releases: true }
}

/// Windows in memory, except the registration, which goes to a test key and a temp Start menu folder.
struct FakeEnv {
    free: Mutex<u64>,
    targets: TestTargets,
    autostart: FakeAutostart,
    log: PathBuf,
    running: Mutex<bool>,
    quit_answer: Mutex<Result<(), QuitError>>,
    /// An app of the install that keeps its lock, as one from before the quit event does.
    app_stays: Mutex<bool>,
    start_fails: Mutex<bool>,
    calls: Mutex<Vec<(&'static str, PathBuf)>>,
    /// The folders of the user's own that stand in for the real ones; none unless a test names some.
    protected: Mutex<Vec<PathBuf>>,
    /// Targets in place of `targets` for a test that makes a registration step fail; still below the test key.
    targets_instead: Mutex<Option<Targets>>,
}

impl FakeEnv {
    fn new(log: PathBuf) -> FakeEnv {
        FakeEnv {
            free: Mutex::new(u64::MAX),
            targets: TestTargets::new(),
            autostart: FakeAutostart::new(),
            log,
            running: Mutex::new(false),
            quit_answer: Mutex::new(Ok(())),
            app_stays: Mutex::new(false),
            start_fails: Mutex::new(false),
            calls: Mutex::new(Vec::new()),
            protected: Mutex::new(Vec::new()),
            targets_instead: Mutex::new(None),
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
        self.targets_instead.lock().unwrap().clone().unwrap_or_else(|| self.targets.targets.clone())
    }

    fn autostart(&self) -> &dyn AutostartStore {
        &self.autostart
    }

    fn protected(&self) -> Vec<PathBuf> {
        self.protected.lock().unwrap().clone()
    }

    fn running(&self, root: &Path) -> bool {
        self.call("running", root);
        *self.running.lock().unwrap()
    }

    fn quit(&self, root: &Path) -> Result<(), QuitError> {
        self.call("quit", root);
        let answer = self.quit_answer.lock().unwrap().clone();
        if answer.is_ok() {
            *self.running.lock().unwrap() = false;
        }
        answer
    }

    fn app_runs(&self, _root: &Path) -> bool {
        *self.app_stays.lock().unwrap()
    }

    fn start_installed(&self, root: &Path) -> io::Result<()> {
        self.call("start", root);
        if *self.start_fails.lock().unwrap() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "streamloop.exe detach ui exited with exit code: 1"));
        }
        Ok(())
    }

    fn start_keeper(&self, root: &Path) -> io::Result<()> {
        self.call("keeper", root);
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

    fn install_seeing(&self, steps: &mut Vec<Step>) -> Result<Installed, InstallError> {
        install_trusting(&self.request(), &self.source, &self.env, test_trust(), &mut |s| steps.push(s))
    }

    fn install(&self) -> Result<Installed, InstallError> {
        self.install_seeing(&mut Vec::new())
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

    fn run_value(&self) -> Option<String> {
        self.env.autostart.run_value().unwrap()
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
    let mut steps = Vec::new();

    // Act
    let installed = f.install_seeing(&mut steps).unwrap();

    // Assert
    let l = f.layout();
    assert!(same_path(&installed.root, &f.dir), "{}", installed.root.display());
    assert!(installed.started);
    assert_eq!(read(&l.exe), NEW_EXE);
    for rel in PART_PATHS {
        assert_eq!(read(&l.part(rel)), part_bytes(rel), "{rel}");
    }
    assert_eq!(read(&l.config), DEFAULT_CONFIG.as_bytes());
    assert!(!l.install_tmp.exists(), "_install is gone");
    assert!(files_under(&f.dir).iter().all(|name| !name.contains(".old")), "{:?}", files_under(&f.dir));
    assert_eq!(f.registered(), Some((installed.root.clone(), VERSION.to_string())));
    assert!(f.env.targets.start_menu_dir().join("StreamLoop.lnk").is_file());
    assert_eq!(f.run_value(), run_command(&l).into_string().ok());
    assert_eq!(f.env.calls(), ["start"], "a new folder has nothing running to quit");
    assert!(f.env.roots().iter().all(|r| same_path(r, &f.dir)));
    let total = f.parts_bytes();
    let seen: Vec<Progress> = steps.iter().map(|s| match s {
        Step::Downloading(p) => *p,
        Step::Stopping => panic!("nothing was running"),
    }).collect();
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
fn a_failed_download_over_a_running_install_neither_asks_whether_it_runs_nor_quits_it() {
    // Arrange
    let mut f = Fixture::new();
    old_install(&f.dir);
    let before = files_under(&f.dir);
    *f.env.running.lock().unwrap() = true;
    f.source.stop = Some((url_of(PART_PATHS[4]), 4));

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::DownloadStopped);
    assert!(f.env.calls().is_empty(), "the stream stays on air: {:?}", f.env.calls());
    assert_eq!(files_under(&f.dir), before);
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
    assert!(!f.tmp.path().join("Åsa Öberg").exists(), "the copy that did not match is gone, with every folder made for it");
    assert!(f.source.downloads().is_empty());
    assert!(f.log().contains("is not the exe the manifest lists"), "{}", f.log());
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
fn the_release_key_is_the_installs_own_and_the_test_key_counts_only_beside_a_test_release_list() {
    // Arrange
    let test_key = key(7).verifying_key().to_bytes();
    let b64 = STANDARD.encode(test_key);
    let f = Fixture::new();

    // Act
    let in_a_test_run = Trust::new(true, Some(&b64));
    let without_the_list = Trust::new(false, Some(&b64));
    let installed = install_trusting(&f.request(), &f.source, &f.env, without_the_list, &mut |_| {});

    // Assert
    assert_eq!(in_a_test_run, Trust { key: test_key, test_releases: true });
    assert_eq!(without_the_list, Trust { key: RELEASE_PUBLIC_KEY, test_releases: false });
    assert_eq!(installed.unwrap_err(), InstallError::NotWhatReleaseLists, "a test-signed release does not pass the release key");
    assert!(!f.dir.exists());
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
    let mut steps = Vec::new();

    // Act
    f.install_seeing(&mut steps).unwrap();

    // Assert
    assert_eq!(f.env.calls(), ["running", "quit", "start"]);
    let stopping = steps.iter().position(|s| *s == Step::Stopping).expect("the console is told before the quit");
    assert_eq!(stopping, steps.len() - 1, "after the last download");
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
fn an_app_that_keeps_its_lock_after_the_quit_gets_the_keeper_started_beside_it() {
    // Arrange: the old install's app does not listen for the quit event, so it is still open after the wait
    let f = Fixture::new();
    old_install(&f.dir);
    *f.env.running.lock().unwrap() = true;
    *f.env.app_stays.lock().unwrap() = true;

    // Act
    let installed = f.install().unwrap();

    // Assert
    assert!(installed.started);
    assert_eq!(f.env.calls(), ["running", "quit", "keeper", "start"], "the keeper brings the control process up from the new exe");
    assert!(f.env.roots().iter().all(|r| same_path(r, &f.dir)));
    assert!(f.log().contains("its keeper was started too"), "{}", f.log());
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
    assert_eq!(f.env.calls(), ["running", "start"]);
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
    f.env.autostart.fail_writes();
    let l = f.layout();

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NoAutostart);
    assert_eq!(error.user_text(), "StreamLoop could not be installed: it could not be set to start with Windows. Try again.");
    assert_eq!(files_under(&f.dir), before, "nothing new is left and nothing old is missing");
    assert_eq!(read(&l.exe), b"old exe");
    assert_eq!(read(&l.ffmpeg), b"old ffmpeg");
    assert_eq!(read(&l.config), OLD_CONFIG.as_bytes());
    assert_eq!(read(&l.saved_manifest), b"the 3.2.2 manifest");
    assert_eq!(f.registered(), Some((full_path(&f.dir), "3.2.2".to_string())));
    assert_eq!(f.env.calls(), ["running", "quit", "start"], "the install that was quit is started again");
}

#[test]
fn a_failed_install_whose_quit_left_the_app_running_starts_the_keeper_too() {
    // Arrange
    let f = Fixture::new();
    old_install(&f.dir);
    *f.env.running.lock().unwrap() = true;
    *f.env.app_stays.lock().unwrap() = true;
    f.env.autostart.fail_writes();

    // Act
    f.install().unwrap_err();

    // Assert
    assert_eq!(f.env.calls(), ["running", "quit", "keeper", "start"]);
}

#[test]
fn a_failed_first_install_takes_its_registration_back() {
    // Arrange
    let f = Fixture::new();
    f.env.autostart.fail_writes();

    // Act
    f.install().unwrap_err();

    // Assert
    assert_eq!(f.registered(), None);
    assert!(!f.env.targets.start_menu_dir().join("StreamLoop.lnk").exists());
    assert!(!f.tmp.path().join("Åsa Öberg").exists());
}

#[test]
fn a_half_written_autostart_is_put_back_as_it_was() {
    // Arrange: another install's entry, disabled in Task Manager; the Run value is written, then clearing the flag fails
    let f = Fixture::new();
    let other = r#""D:\StreamLoop\streamloop.exe" ui --tray"#;
    f.env.autostart.set_run_value(other.as_ref()).unwrap();
    f.env.autostart.set_approved(&[3, 0, 0, 0]);
    f.env.autostart.fail_clears();

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NoAutostart);
    assert_eq!(f.run_value().as_deref(), Some(other), "the other install's entry is back");
    assert_eq!(f.env.autostart.approved().unwrap(), Some(vec![3, 0, 0, 0]), "and still disabled");
    assert!(!f.tmp.path().join("Åsa Öberg").exists());
}

#[test]
fn a_failed_first_install_leaves_no_run_value_behind() {
    // Arrange: nothing under Run; the Run value is written, then clearing the flag fails
    let f = Fixture::new();
    f.env.autostart.fail_clears();

    // Act
    f.install().unwrap_err();

    // Assert
    assert_eq!(f.run_value(), None, "no Run value points into the folder that was removed");
}

#[test]
fn a_quit_the_running_install_refuses_fails_the_install_and_leaves_it_as_it_was() {
    // Arrange
    let f = Fixture::new();
    old_install(&f.dir);
    let before = files_under(&f.dir);
    *f.env.running.lock().unwrap() = true;
    *f.env.quit_answer.lock().unwrap() = Err(QuitError::Refused("An update is running. Try again when it is done.".into()));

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
fn a_quit_that_was_taken_but_slow_fails_the_install_and_starts_the_old_one_again() {
    // Arrange: the control process took the quit and was still up a minute later
    let f = Fixture::new();
    old_install(&f.dir);
    let before = files_under(&f.dir);
    *f.env.running.lock().unwrap() = true;
    *f.env.quit_answer.lock().unwrap() = Err(quit::did_not_stop());

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(
        error.user_text(),
        "StreamLoop could not be installed: the StreamLoop already in that folder did not stop. It was still running a minute later. Quit StreamLoop from its tray icon, then try again."
    );
    assert_eq!(files_under(&f.dir), before);
    assert_eq!(f.env.calls(), ["running", "quit", "start"], "a stream that did stop goes back on air");
    assert!(f.log().contains("It took the quit but did not stop"), "{}", f.log());
}

#[test]
fn an_install_that_did_not_start_still_counts_as_installed() {
    // Arrange
    let f = Fixture::new();
    *f.env.start_fails.lock().unwrap() = true;

    // Act
    let installed = f.install().unwrap();

    // Assert
    assert!(!installed.started);
    assert_eq!(read(&f.layout().exe), NEW_EXE, "the install stays");
    assert!(f.log().contains("Installed, but StreamLoop did not start."), "{}", f.log());
}

#[test]
fn the_log_names_each_step() {
    // Arrange
    let f = Fixture::new();

    // Act
    f.install().unwrap();

    // Assert
    let log = f.log();
    for step in [
        "Installing StreamLoop 3.3.0 into",
        "is signed by StreamLoop",
        "This exe was copied in",
        "Downloaded ffmpeg/ffmpeg.exe",
        "are in place",
        "default settings",
        "Settings, Apps",
        "signs in to Windows",
        "Started StreamLoop.",
        "Installed.",
    ] {
        assert!(log.contains(step), "{step} is missing from:\n{log}");
    }
}

/// A process started from a stand-in exe, ended with its children when dropped.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        procs::kill_tree(self.0.id());
        let _ = self.0.wait();
    }
}

/// Runs a copy of cmd.exe as `exe`, holding the file as an app of the install holds the exe it runs from.
#[cfg(windows)]
fn run_cmd_as(exe: &Path) -> Running {
    let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    std::fs::copy(system.join("System32").join("cmd.exe"), exe).unwrap();
    Running(procs::command(exe).args(["/d", "/c", "pause"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap())
}

#[cfg(windows)]
#[test]
fn an_old_exe_that_still_runs_stays_as_old_and_the_install_goes_on() {
    // Arrange: the old install's streamloop.exe runs, as an app of it that is still open does
    let f = Fixture::new();
    old_install(&f.dir);
    let l = f.layout();
    let _running = run_cmd_as(&l.exe);

    // Act
    let result = f.install();

    // Assert
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(read(&l.exe), NEW_EXE);
    assert!(l.exe_old.is_file(), "the exe that runs stays as .old");
    assert!(std::fs::remove_file(&l.exe_old).is_err(), "it is still held");
    assert!(f.log().contains("is still in use"), "{}", f.log());
}

#[cfg(windows)]
#[test]
fn a_second_reinstall_while_the_first_ones_old_exe_still_runs_sets_it_aside_and_goes_on() {
    // Arrange: an app still runs from the streamloop.exe.old a first reinstall left
    let f = Fixture::new();
    old_install(&f.dir);
    let l = f.layout();
    let _running = run_cmd_as(&l.exe_old);

    // Act
    let result = f.install();

    // Assert
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(read(&l.exe), NEW_EXE);
    assert!(!l.exe_old.exists(), "the exe this install replaced is removed");
    assert_eq!(Layout::asides_of(&l.exe), [Layout::aside_of(&l.exe, 1)], "the one that runs is set aside, for a later start to remove");
    assert!(f.log().contains("streamloop.exe.old-1 is still in use"), "{}", f.log());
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
    let server = Server::start(|_, _| Reply::ok("{}"));
    let dir = install_on_port(server.port);
    let root = full_path(dir.path());
    assert!(status_answers(server.port));

    // Act
    let runs = running(&root);

    // Assert
    assert!(!runs, "another StreamLoop on the same port is never quit");
}

const STAND_IN_PORT_FILE: &str = "STREAMLOOP_TEST_STAND_IN_PORT_FILE";

/// Not a test of its own: run by a copy of this binary as `ROOT\streamloop.exe`, standing in for the control process
/// on a port it writes to the file the variable names, until quit or for a minute.
#[test]
#[ignore = "run by stand_in only"]
fn stand_in_control_process() {
    let Some(port_file) = std::env::var_os(STAND_IN_PORT_FILE) else { return };
    let quit = Arc::new(AtomicBool::new(false));
    let seen = quit.clone();
    let server = Server::start(move |req, closer| match req.path.as_str() {
        "/api/token" => Reply::ok(r#"{"token":"t0k3n"}"#),
        "/api/quit" => {
            seen.store(true, Ordering::SeqCst);
            closer.close_in(Duration::from_millis(300));
            Reply::ok(r#"{"ok":true}"#)
        }
        _ => Reply::ok("{}"),
    });
    std::fs::write(&port_file, server.port.to_string()).unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    while !quit.load(Ordering::SeqCst) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
}

/// An install in a temp folder whose `streamloop.exe`, a copy of this test binary, answers on its config's port.
struct StandIn {
    /// Ended before the folder it runs from is removed: fields drop in this order.
    _process: Running,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl StandIn {
    fn start() -> StandIn {
        let dir = tempfile::Builder::new().prefix("sl-install stand-in Ö").tempdir().unwrap();
        let root = full_path(dir.path());
        let l = Layout::new(&root);
        std::fs::copy(std::env::current_exe().unwrap(), &l.exe).unwrap();
        let port_file = root.join("port.txt");
        let process = procs::command(&l.exe)
            .args(["--ignored", "--exact", "install::tests::stand_in_control_process", "--test-threads=1"])
            .env(STAND_IN_PORT_FILE, &port_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let process = Running(process);
        let until = Instant::now() + Duration::from_secs(30);
        let port: u16 = loop {
            if let Some(port) = std::fs::read_to_string(&port_file).ok().and_then(|t| t.trim().parse().ok()) {
                break port;
            }
            assert!(Instant::now() < until, "the stand-in did not start");
            std::thread::sleep(Duration::from_millis(50));
        };
        write(&l.config, format!(r#"{{ "port": {port} }}"#).as_bytes());
        StandIn { _process: process, root, _dir: dir }
    }
}

#[cfg(windows)]
#[test]
fn an_install_whose_own_exe_answers_its_port_counts_as_running() {
    // Arrange
    let install = StandIn::start();

    // Act
    let runs = running(&install.root);

    // Assert
    assert!(runs);
}

#[cfg(windows)]
#[test]
fn quitting_an_install_posts_the_quit_and_waits_for_its_keeper_to_let_go() {
    // Arrange: the install's control process, and a keeper that lets go 4 s later, well after the port has closed
    let install = StandIn::start();
    let keeper = NamedMutex::take(&instance::names(Some(&install.root)).keeper).unwrap();
    let started = Instant::now();
    let letting_go = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(4));
        drop(keeper);
    });

    // Act
    let result = quit_install(&install.root, Duration::from_secs(20), Duration::from_secs(2));
    let waited = started.elapsed();

    // Assert
    letting_go.join().unwrap();
    assert_eq!(result, Ok(()));
    assert!(waited >= Duration::from_secs(4), "returned before the keeper let go: {waited:?}");
    assert!(!running(&install.root), "the control process took the quit");
}

#[test]
fn a_keeper_that_never_lets_go_is_a_quit_that_did_not_stop_in_time() {
    // Arrange: nothing on the port, and a keeper that holds its mutex throughout
    let dir = install_on_port(free_port());
    let root = full_path(dir.path());
    let _keeper = NamedMutex::take(&instance::names(Some(&root)).keeper).unwrap();
    let started = Instant::now();

    // Act
    let result = quit_install(&root, Duration::from_millis(1500), Duration::ZERO);

    // Assert
    assert_eq!(result, Err(quit::did_not_stop()));
    assert!(started.elapsed() >= Duration::from_millis(1500));
}

#[test]
fn an_app_that_keeps_its_lock_is_waited_for_no_longer_than_its_wait() {
    // Arrange: the port answered from outside the install, so the quit only signals; an app holds its lock throughout
    let elsewhere = Server::start(|_, _| Reply::ok("{}"));
    let dir = install_on_port(elsewhere.port);
    let root = full_path(dir.path());
    let _app = NamedMutex::take(&instance::names(Some(&root)).app).unwrap();
    let started = Instant::now();

    // Act
    let result = quit_install(&root, Duration::from_secs(5), Duration::from_millis(800));

    // Assert
    assert_eq!(result, Ok(()));
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(800) && waited < Duration::from_secs(5), "{waited:?}");
    assert!(app_holds_lock(&root), "so the install starts its keeper beside it");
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

#[test]
fn check_folder_tells_a_new_folder_an_install_and_a_folder_with_other_files() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let new = temp.path().join("new");
    let install = temp.path().join("install");
    std::fs::create_dir_all(install.join("app")).unwrap();
    std::fs::write(install.join("streamloop.exe"), b"x").unwrap();
    let other = temp.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("notes.txt"), b"x").unwrap();

    // Act
    let results = (check_folder(&new), check_folder(&install), check_folder(&other));

    // Assert
    assert_eq!(results, (Ok(false), Ok(true), Err(InstallError::FolderNotEmpty)));
}

/// A junction at `link` to `target`, as `mklink /J` makes one.
fn junction(link: &Path, target: &Path) {
    let status = procs::command(std::env::var_os("ComSpec").unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".into()))
        .arg("/d")
        .arg("/c")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

/// A Twitch sign-in in `data\twitch-auth.json` as the control process stores it.
const KEPT_AUTH: &[u8] = br#"{
  "channel": {
    "login": "kept",
    "userId": "123",
    "refreshTokenProtected": "AQAAANCMnd8BFdERjHoAwE",
    "seenLive": true,
    "notSeenWarned": false,
    "lapsed": false,
    "savedAt": "2026-12-02T10:00:00Z"
  }
}"#;

/// What an uninstall that kept the settings leaves: the settings, the sign-in and an empty logs folder.
fn kept_settings(dir: &Path) {
    let l = Layout::new(dir);
    write(&l.config, OLD_CONFIG.as_bytes());
    write(&l.twitch_auth, KEPT_AUTH);
    std::fs::create_dir_all(&l.app_logs).unwrap();
}

#[test]
fn check_folder_reuses_a_folder_holding_only_kept_settings_and_refuses_one_with_more() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let kept = temp.path().join("kept");
    kept_settings(&kept);
    let only_auth = temp.path().join("only-auth");
    write(&Layout::new(&only_auth).twitch_auth, KEPT_AUTH);
    let more = temp.path().join("more");
    kept_settings(&more);
    write(&more.join("notes.txt"), b"mine");
    let linked = temp.path().join("linked");
    kept_settings(&linked);
    junction(&linked.join("data").join("elsewhere"), temp.path());

    // Act
    let results = (check_folder(&kept), check_folder(&only_auth), check_folder(&more), check_folder(&linked));

    // Assert
    assert_eq!(results, (Ok(true), Ok(true), Err(InstallError::FolderNotEmpty), Err(InstallError::FolderNotEmpty)));
}

#[test]
fn install_into_a_folder_holding_only_kept_settings_keeps_both_files() {
    // Arrange
    let f = Fixture::new();
    kept_settings(&f.dir);

    // Act
    let installed = f.install();

    // Assert
    assert!(installed.is_ok(), "{installed:?}");
    let l = f.layout();
    assert_eq!(read(&l.config), OLD_CONFIG.as_bytes());
    assert_eq!(read(&l.twitch_auth), KEPT_AUTH);
    assert_eq!(read(&l.exe), NEW_EXE);
    assert!(f.log().contains("settings of an earlier install"), "{}", f.log());
}

/// What a kept-settings removal leaves when its copy could not delete files Windows still held: the settings, and
/// StreamLoop's own folders and exe leftovers with the held files in them.
fn removal_leftovers(dir: &Path) {
    kept_settings(dir);
    let l = Layout::new(dir);
    write(&l.ffmpeg, b"a held ffmpeg");
    write(&dir.join("yt-dlp").join("yt-dlp-2026.12.01.exe"), b"a held yt-dlp copy");
    write(&Layout::aside_of(&l.exe, 1), b"a held exe");
}

#[test]
fn check_folder_reuses_a_folder_holding_only_streamloops_own_leftovers() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("left");
    removal_leftovers(&dir);

    // Act
    let result = check_folder_with(&dir, &[]);

    // Assert
    assert_eq!(result, Ok(true));
}

#[test]
fn check_folder_reuses_an_install_whose_exe_was_cut_off_between_its_renames() {
    // Arrange: streamloop.exe.old and app\ with no streamloop.exe, beside a file of the user's
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("cut");
    let l = Layout::new(&dir);
    write(&l.exe_old, b"old exe");
    write(&l.config, OLD_CONFIG.as_bytes());
    write(&dir.join("notes.txt"), b"mine");

    // Act
    let result = check_folder_with(&dir, &[]);

    // Assert
    assert_eq!(result, Ok(true));
}

#[test]
fn check_folder_refuses_leftovers_beside_a_file_of_the_users() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("left");
    removal_leftovers(&dir);
    write(&dir.join("notes.txt"), b"mine");

    // Act
    let result = check_folder_with(&dir, &[]);

    // Assert
    assert_eq!(result, Err(InstallError::FolderNotEmpty));
}

#[test]
fn check_folder_refuses_leftovers_with_a_link_inside() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("left");
    removal_leftovers(&dir);
    junction(&dir.join("yt-dlp").join("elsewhere"), temp.path());

    // Act
    let result = check_folder_with(&dir, &[]);

    // Assert
    assert_eq!(result, Err(InstallError::FolderNotEmpty));
}

#[test]
fn check_folder_refuses_a_folder_of_the_users_own_ffmpeg_and_yt_dlp() {
    // Arrange: a streamer's own tools, in folders named as StreamLoop's are
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("tools");
    write(&dir.join("ffmpeg").join("ffmpeg.exe"), b"the person's ffmpeg");
    write(&dir.join("yt-dlp").join("yt-dlp.exe"), b"the person's yt-dlp");

    // Act
    let result = check_folder_with(&dir, &[]);

    // Assert
    assert_eq!(result, Err(InstallError::FolderNotEmpty));
}

#[test]
fn check_folder_refuses_a_folder_holding_only_a_readme() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("readme");
    write(&dir.join("README.txt"), b"the person's notes");

    // Act
    let result = check_folder_with(&dir, &[]);

    // Assert
    assert_eq!(result, Err(InstallError::FolderNotEmpty));
}

#[test]
fn check_folder_refuses_a_data_folder_of_other_files() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("data-only");
    write(&dir.join("data").join("notes.txt"), b"the person's notes");
    write(&dir.join("data").join("cache").join("video.mp4"), b"the person's video");

    // Act
    let result = check_folder_with(&dir, &[]);

    // Assert
    assert_eq!(result, Err(InstallError::FolderNotEmpty));
}

#[test]
fn check_folder_refuses_a_config_of_another_program_under_app() {
    // Arrange: another program's app\config.json, alone and beside a tools folder
    let temp = tempfile::tempdir().unwrap();
    let alone = temp.path().join("alone");
    write(&Layout::new(&alone).config, br#"{ "theme": "dark" }"#);
    let beside = temp.path().join("beside");
    write(&Layout::new(&beside).config, br#"{ "theme": "dark" }"#);
    write(&Layout::new(&beside).ffmpeg, b"the person's ffmpeg");

    // Act
    let results = (check_folder_with(&alone, &[]), check_folder_with(&beside, &[]));

    // Assert
    assert_eq!(results, (Err(InstallError::FolderNotEmpty), Err(InstallError::FolderNotEmpty)));
}

/// A folder under `parent` for each of `contents`: a held ffmpeg, and `rel` holding those bytes.
fn leftovers_marked_by(parent: &Path, rel: &str, contents: &[&[u8]]) -> Vec<PathBuf> {
    contents
        .iter()
        .enumerate()
        .map(|(i, bytes)| {
            let dir = parent.join(format!("{}-{i}", rel.replace('/', "-")));
            write(&Layout::new(&dir).ffmpeg, b"a held ffmpeg");
            write(&rel.split('/').fold(dir.clone(), |p, part| p.join(part)), bytes);
            dir
        })
        .collect()
}

/// `data\keeper.json` as the keeper writes it.
fn keeper_record() -> Vec<u8> {
    let record = KeeperRecord { keeper_pid: 4100, version: VERSION.into(), control_pid: Some(4200), holds_control: true, ..Default::default() };
    serde_json::to_vec(&record).unwrap()
}

#[test]
fn check_folder_reuses_leftovers_that_hold_any_file_only_streamloop_writes() {
    // Arrange: a held ffmpeg beside each mark in turn, each as StreamLoop writes it
    let temp = tempfile::tempdir().unwrap();
    let manifest = manifest_with(NEW_EXE, |_| {});
    let keeper = keeper_record();
    let marks: [(&str, &[u8]); 8] = [
        ("streamloop.exe.old", b"exe"),
        ("streamloop.exe.bad", b"exe"),
        ("streamloop.exe.old-2", b"exe"),
        ("streamloop.exe.part", b"exe"),
        ("data/manifest.json", &manifest),
        ("data/keeper.json", &keeper),
        ("data/twitch-auth.json", KEPT_AUTH),
        ("app/config.json", DEFAULT_CONFIG.as_bytes()),
    ];
    let dirs: Vec<PathBuf> = marks.iter().flat_map(|(mark, bytes)| leftovers_marked_by(temp.path(), mark, &[bytes])).collect();

    // Act
    let results: Vec<_> = dirs.iter().map(|dir| check_folder_with(dir, &[])).collect();

    // Assert
    assert_eq!(results, vec![Ok(true); marks.len()], "{marks:?}");
}

#[test]
fn check_folder_refuses_a_folder_whose_only_mark_is_a_data_manifest_json_that_is_no_release_manifest() {
    // Arrange: another program's manifest, an empty object and text, each beside a held ffmpeg
    let temp = tempfile::tempdir().unwrap();
    let dirs = leftovers_marked_by(temp.path(), "data/manifest.json", &[br#"{ "name": "my-site", "version": "1.0.0" }"#, b"{}", b"not json"]);

    // Act
    let results: Vec<_> = dirs.iter().map(|dir| check_folder_with(dir, &[])).collect();

    // Assert
    assert_eq!(results, vec![Err(InstallError::FolderNotEmpty); dirs.len()]);
}

#[test]
fn check_folder_refuses_a_folder_whose_only_mark_is_a_data_keeper_json_that_is_no_keeper_record() {
    // Arrange: another program's file, and an empty object and array, which fill a keeper record with its defaults
    let temp = tempfile::tempdir().unwrap();
    let dirs = leftovers_marked_by(temp.path(), "data/keeper.json", &[br#"{ "keeper": "mine" }"#, b"{}", b"[]"]);

    // Act
    let results: Vec<_> = dirs.iter().map(|dir| check_folder_with(dir, &[])).collect();

    // Assert
    assert_eq!(results, vec![Err(InstallError::FolderNotEmpty); dirs.len()]);
}

#[test]
fn check_folder_refuses_a_folder_whose_only_mark_is_a_data_twitch_auth_json_that_holds_no_sign_in() {
    // Arrange: a role with only a login, another program's token and an empty object
    let temp = tempfile::tempdir().unwrap();
    let dirs = leftovers_marked_by(
        temp.path(),
        "data/twitch-auth.json",
        &[br#"{ "channel": { "login": "someone" } }"#, br#"{ "token": "abc" }"#, b"{}"],
    );

    // Act
    let results: Vec<_> = dirs.iter().map(|dir| check_folder_with(dir, &[])).collect();

    // Assert
    assert_eq!(results, vec![Err(InstallError::FolderNotEmpty); dirs.len()]);
}

#[test]
fn check_folder_refuses_kept_settings_whose_sign_in_file_and_config_are_not_streamloops() {
    // Arrange: the two files an uninstall keeps, a sign-in file with no stored sign-in and a config with no
    // `supervisor` section
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("kept");
    let l = Layout::new(&dir);
    write(&l.config, OLD_CONFIG.as_bytes());
    write(&l.twitch_auth, br#"{ "channel": { "login": "someone" } }"#);

    // Act
    let result = check_folder_with(&dir, &[]);

    // Assert
    assert_eq!(result, Err(InstallError::FolderNotEmpty));
}

#[test]
fn check_folder_reuses_what_a_removal_left_with_only_streamloops_config_in_it() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("left");
    let l = Layout::new(&dir);
    write(&l.config, DEFAULT_CONFIG.as_bytes());
    write(&l.ffmpeg, b"a held ffmpeg");
    write(&dir.join("yt-dlp").join("yt-dlp-2026.12.01.exe"), b"a held yt-dlp copy");

    // Act
    let result = check_folder_with(&dir, &[]);

    // Assert
    assert_eq!(result, Ok(true));
}

#[test]
fn an_install_whose_exe_was_cut_off_between_its_renames_is_still_an_install_with_no_config() {
    // Arrange: streamloop.exe.old and an empty app\
    let f = Fixture::new();
    let l = f.layout();
    write(&l.exe_old, b"old exe");
    std::fs::create_dir_all(&l.app_dir).unwrap();

    // Act
    let (checked, installed) = (check_folder_with(&f.dir, &[]), f.install());

    // Assert
    assert_eq!(checked, Ok(true));
    assert!(installed.is_ok(), "{installed:?}");
    assert!(f.log().contains("a StreamLoop install"), "{}", f.log());
}

#[test]
fn install_into_what_a_cut_off_removal_left_keeps_the_settings_and_replaces_the_rest() {
    // Arrange
    let f = Fixture::new();
    removal_leftovers(&f.dir);

    // Act
    let installed = f.install();

    // Assert
    assert!(installed.is_ok(), "{installed:?}");
    let l = f.layout();
    assert_eq!(read(&l.config), OLD_CONFIG.as_bytes());
    assert_eq!(read(&l.twitch_auth), KEPT_AUTH);
    assert_eq!(read(&l.exe), NEW_EXE);
    assert_eq!(read(&l.ffmpeg), part_bytes("ffmpeg/ffmpeg.exe"));
    assert!(!Layout::aside_of(&l.exe, 1).exists(), "the held exe was let go of, so it is removed");
    assert_eq!(f.env.calls(), ["running", "start"], "a StreamLoop left there is asked whether it runs");
}

#[test]
fn install_over_an_update_cut_off_between_the_exes_renames_replaces_it_and_clears_the_update() {
    // Arrange: the landing renamed the exe to .old and stopped before the new one was moved in
    let f = Fixture::new();
    let l = f.layout();
    write(&l.exe_old, b"old exe");
    write(&l.config, OLD_CONFIG.as_bytes());
    write(&l.ffmpeg, b"the landing's ffmpeg");
    write(&Layout::old_of(&l.ffmpeg), b"old ffmpeg");
    write(&l.landed, br#"{"from":"3.2.1","to":"3.2.2","onAir":true}"#);

    // Act
    let installed = f.install();

    // Assert
    assert!(installed.is_ok(), "{installed:?}");
    assert_eq!(read(&l.exe), NEW_EXE);
    assert_eq!(read(&l.ffmpeg), part_bytes("ffmpeg/ffmpeg.exe"));
    assert_eq!(read(&l.config), OLD_CONFIG.as_bytes());
    assert!(!l.update_dir.exists(), "every file the update named was replaced");
    assert_eq!(f.env.calls(), ["running", "start"]);
}

#[test]
fn check_folder_refuses_a_folder_of_the_users_own_and_any_folder_above_it() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("Åsa Öberg");
    let documents = profile.join("Documents");
    std::fs::create_dir_all(&documents).unwrap();
    let protected = [documents.clone()];

    // Act
    let results = (
        check_folder_with(&documents, &protected),
        check_folder_with(&profile, &protected),
        check_folder_with(&documents.join("StreamLoop"), &protected),
    );

    // Assert
    assert_eq!(results, (Err(InstallError::UsersOwnFolder), Err(InstallError::UsersOwnFolder), Ok(false)));
    assert_eq!(
        InstallError::UsersOwnFolder.user_text(),
        "StreamLoop needs a folder of its own, not a whole drive or one of your own folders such as Documents. Pick a new folder inside it."
    );
}

#[test]
fn check_folder_refuses_the_top_of_a_drive() {
    // Arrange
    let drive = PathBuf::from(format!(r"{}\", drive_of(&std::env::temp_dir())));

    // Act
    let result = check_folder_with(&drive, &[]);

    // Assert
    assert_eq!(result, Err(InstallError::UsersOwnFolder));
}

#[test]
fn check_folder_refuses_a_network_folder_even_one_of_this_pc() {
    // Arrange
    let share = PathBuf::from(r"\\localhost\C$\StreamLoop");
    let spelled = PathBuf::from(r"\\?\UNC\localhost\C$\StreamLoop");

    // Act
    let results = (check_folder_with(&share, &[]), check_folder_with(&spelled, &[]));

    // Assert
    assert_eq!(results, (Err(InstallError::NetworkFolder), Err(InstallError::NetworkFolder)));
    assert_eq!(InstallError::NetworkFolder.user_text(), "That folder is on the network. Pick a folder on this PC.");
}

#[test]
fn check_folder_refuses_a_folder_that_is_a_link() {
    // Arrange
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    std::fs::create_dir_all(&target).unwrap();
    let link = temp.path().join("link");
    junction(&link, &target);

    // Act
    let result = check_folder_with(&link, &[]);

    // Assert
    assert_eq!(result, Err(InstallError::LinkedFolder));
}

#[test]
fn install_into_a_folder_of_the_users_own_is_refused_before_anything_is_fetched() {
    // Arrange
    let f = Fixture::new();
    *f.env.protected.lock().unwrap() = vec![f.dir.join("Documents")];

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::UsersOwnFolder);
    assert!(error.is_about_the_folder());
    assert!(f.source.asked().is_empty(), "nothing was fetched");
    assert!(f.env.calls().is_empty());
    assert!(!f.dir.exists(), "no folder was made");
    assert_eq!(f.registered(), None);
}

#[test]
fn a_start_menu_shortcut_that_cannot_be_made_says_so_and_takes_the_install_back() {
    // Arrange: a file where the Start menu folder would be
    let f = Fixture::new();
    let blocked = f.tmp.path().join("not a folder");
    write(&blocked, b"a file");
    *f.env.targets_instead.lock().unwrap() = Some(Targets { uninstall_key: f.env.targets.targets.uninstall_key.clone(), start_menu_dir: blocked });

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NoStartMenuLink);
    assert_eq!(error.user_text(), "StreamLoop could not be installed: its Start menu shortcut could not be made. Try again.");
    assert!(!f.tmp.path().join("Åsa Öberg").exists());
    assert_eq!(f.registered(), None);
}

#[test]
fn an_entry_in_settings_apps_that_cannot_be_written_says_so_and_takes_the_install_back() {
    // Arrange: a key name longer than the registry allows, below the test key
    let f = Fixture::new();
    let too_long = f.env.targets.subkey(&"x".repeat(300));
    *f.env.targets_instead.lock().unwrap() = Some(Targets { uninstall_key: too_long, start_menu_dir: f.env.targets.start_menu_dir().to_path_buf() });

    // Act
    let error = f.install().unwrap_err();

    // Assert
    assert_eq!(error, InstallError::NotInApps);
    assert_eq!(error.user_text(), "StreamLoop could not be installed: it could not be added to Settings, Apps. Try again.");
    assert!(!f.tmp.path().join("Åsa Öberg").exists());
}

#[test]
fn a_start_menu_folder_windows_does_not_give_has_a_reason_of_its_own() {
    // Act
    let text = InstallError::NoStartMenu.user_text();

    // Assert
    assert_eq!(text, "StreamLoop could not be installed: the Start menu folder could not be found.");
}

#[test]
fn a_refusal_after_the_quit_was_taken_reads_as_still_running_a_minute_later() {
    // Arrange: the keeper's next control process refuses, after the first one took the quit
    let refused = QuitError::Refused("An update is running. Try again when it is done.".into());

    // Act
    let after = failed_quit(refused.clone(), true);
    let first = failed_quit(refused.clone(), false);

    // Assert
    assert_eq!(after, quit::did_not_stop());
    assert_eq!(first, refused, "a first refusal keeps the install's own reason");
    assert_eq!(failed_quit(quit::did_not_stop(), true), quit::did_not_stop());
}
