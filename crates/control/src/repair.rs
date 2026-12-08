//! Repair: puts back a part file that has gone missing (deleted by the user or by antivirus) before the stream
//! launches. The parts come from the manifest the install last saved; an install with none for the running version
//! fetches that version's signed manifest from its release first.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use streamloop_common::manifest::{self, Manifest, Part};
use streamloop_common::parts::{missing_parts, save_manifest, saved_manifest};
use streamloop_common::paths::{Layout, PART_PATHS};
use tokio::task::JoinHandle;

use crate::http::Http;
use crate::launcher::Launcher;
use crate::updater::{check_downloaded, fetch_release_list, fetch_small_asset, is_sha256_hex, select_release_assets, url_is_plain, GITHUB_RELEASES_URL};

pub const REPAIR_FAILED: &str = "StreamLoop is missing a file it needs and could not download it. Check the internet connection.";
/// How long a failed repair waits before it tries again.
pub const RETRY_EVERY: Duration = Duration::from_secs(60);
const MB: u64 = 1024 * 1024;

/// `/api/status`'s `repair`: the download in progress, or why it failed. `None` when nothing is missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairStatus {
    /// Whole megabytes received, rounded down.
    pub received_mb: u64,
    /// Megabytes to download, rounded up.
    pub total_mb: u64,
    pub error: Option<String>,
}

pub type SharedRepair = Arc<Mutex<Option<RepairStatus>>>;

pub struct RepairDeps {
    pub layout: Layout,
    /// The updater's client, which follows redirects only to GitHub's hosts.
    pub http: Arc<dyn Http>,
    pub release_key: [u8; 32],
    /// `STREAMLOOP_TEST_RELEASES`: the release list comes from this file, and assets only from 127.0.0.1.
    pub test_releases: Option<PathBuf>,
    /// The running version, as `streamloop.exe --version` prints it.
    pub version: String,
    /// The root did not come from the exe's folder: nothing is downloaded and the launcher is never held.
    pub dev_mode: bool,
    pub status: SharedRepair,
}

/// The manifest saved for the running version. One saved for another version, which a rollback after a
/// confirmation can leave, counts as none.
fn saved_for_version(deps: &RepairDeps) -> Option<Manifest> {
    saved_manifest(&deps.layout).filter(|m| m.version == deps.version)
}

/// Part paths whose file is missing: the saved manifest's, or the layout's six without one.
fn missing_paths(deps: &RepairDeps) -> Vec<String> {
    match saved_for_version(deps) {
        Some(m) => missing_parts(&m, &deps.layout.root).into_iter().map(|p| p.path.clone()).collect(),
        None => PART_PATHS.iter().filter(|rel| !deps.layout.part(rel).is_file()).map(|rel| rel.to_string()).collect(),
    }
}

/// Whether a part file is missing now, so the stream must not launch before `repair` has put it back. The
/// confirmation or rollback of an update owns the files while `_update\landed` stands.
pub fn holds_launcher(deps: &RepairDeps) -> bool {
    !deps.dev_mode && !deps.layout.landed.exists() && !missing_paths(deps).is_empty()
}

fn set_status(deps: &RepairDeps, status: Option<RepairStatus>) {
    *deps.status.lock().unwrap_or_else(|e| e.into_inner()) = status;
}

/// Downloads each missing part and puts it in place once its size and SHA-256 match the manifest. `Err` always
/// carries `REPAIR_FAILED`, which is also in `status`'s `error`; the reason goes to the log.
pub async fn repair(deps: &RepairDeps) -> Result<(), String> {
    if deps.dev_mode || deps.layout.landed.exists() {
        set_status(deps, None);
        return Ok(());
    }
    let manifest = match saved_for_version(deps) {
        Some(m) => m,
        None => match fetch_manifest(deps).await {
            Ok(m) => m,
            Err(why) => {
                tracing::warn!(version = %deps.version, %why, "The manifest of the running version could not be fetched");
                // With every file in place there is nothing to show: the fetch is only tried again.
                if !missing_paths(deps).is_empty() {
                    set_status(deps, Some(RepairStatus { received_mb: 0, total_mb: 0, error: Some(REPAIR_FAILED.into()) }));
                }
                return Err(REPAIR_FAILED.into());
            }
        },
    };
    let missing: Vec<Part> = missing_parts(&manifest, &deps.layout.root).into_iter().cloned().collect();
    if missing.is_empty() {
        set_status(deps, None);
        return Ok(());
    }
    let total: u64 = missing.iter().map(|p| p.size).sum();
    let total_mb = total.div_ceil(MB);
    set_status(deps, Some(RepairStatus { received_mb: 0, total_mb, error: None }));
    let mut done = 0;
    for part in &missing {
        if let Err(why) = download_part(deps, part, done, total_mb).await {
            tracing::warn!(path = %part.path, %why, "A missing part could not be downloaded");
            let received_mb = deps.status.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |s| s.received_mb);
            set_status(deps, Some(RepairStatus { received_mb, total_mb, error: Some(REPAIR_FAILED.into()) }));
            return Err(REPAIR_FAILED.into());
        }
        tracing::info!(path = %part.path, "A missing part was downloaded");
        done += part.size;
    }
    set_status(deps, None);
    Ok(())
}

/// The release tagged with the running version, its manifest and signature, checked against the release key and
/// saved as `data\manifest.json`.
async fn fetch_manifest(deps: &RepairDeps) -> Result<Manifest, String> {
    let user_agent = format!("streamloop/{}", deps.version);
    let releases = fetch_release_list(deps.http.as_ref(), deps.test_releases.as_deref(), GITHUB_RELEASES_URL, &user_agent)
        .await?
        .ok_or("GitHub lists no releases")?;
    let tag = format!("v{}", deps.version);
    let release = releases.iter().find(|r| !r.draft && r.tag_name == tag).ok_or_else(|| format!("no release is tagged {tag}"))?;
    let assets = select_release_assets(release).ok_or_else(|| format!("{tag} has no manifest and signature"))?;
    let test = deps.test_releases.is_some();
    for url in [&assets.manifest_url, &assets.signature_url] {
        if !url_is_plain(url, test) {
            return Err(format!("not an allowed download: {url}"));
        }
    }
    let signature = fetch_small_asset(deps.http.as_ref(), &assets.signature_url, &user_agent).await?;
    let bytes = fetch_small_asset(deps.http.as_ref(), &assets.manifest_url, &user_agent).await?;
    let manifest = manifest::verify(&bytes, &String::from_utf8_lossy(&signature), &deps.release_key).map_err(|e| e.to_string())?;
    if manifest.version != deps.version {
        return Err(format!("the manifest is for version {}, not {}", manifest.version, deps.version));
    }
    save_manifest(&deps.layout, &bytes).map_err(|e| format!("{} could not be written ({e})", deps.layout.saved_manifest.display()))?;
    Ok(manifest)
}

/// `done` is the bytes of the parts before this one; `total_mb` is the whole repair's size.
async fn download_part(deps: &RepairDeps, part: &Part, done: u64, total_mb: u64) -> Result<(), String> {
    if !url_is_plain(&part.url, deps.test_releases.is_some()) {
        return Err(format!("not an allowed download: {}", part.url));
    }
    if !is_sha256_hex(&part.sha256) {
        return Err("the manifest holds a checksum that cannot be read".into());
    }
    let target = deps.layout.part(&part.path);
    let dir = target.parent().ok_or("a part path has a folder")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{} could not be created ({e})", dir.display()))?;
    let mut staging = target.clone().into_os_string();
    staging.push(".part");
    let staging = PathBuf::from(staging);
    let _ = std::fs::remove_file(&staging);

    let report = |received: u64, _expected: Option<u64>| {
        let received_mb = (done + received) / MB;
        let mut status = deps.status.lock().unwrap_or_else(|e| e.into_inner());
        if status.as_ref().is_some_and(|s| s.received_mb != received_mb) {
            *status = Some(RepairStatus { received_mb, total_mb, error: None });
        }
    };
    let downloaded = match deps.http.download_exact(&part.url, &staging, part.size, &report).await {
        Ok(got) => check_downloaded(&got, part.size, &part.sha256),
        Err(e) => Err(e.message),
    };
    let placed = downloaded.and_then(|()| std::fs::rename(&staging, &target).map_err(|e| format!("{} could not be renamed ({e})", staging.display())));
    if placed.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    placed
}

/// Repairs at once and again every minute until it has succeeded. A missing file holds the launcher from here,
/// before it first polls, until the repair ends; with every file in place the manifest is only fetched in the
/// background and the stream is not held.
pub fn start(deps: Arc<RepairDeps>, launcher: Launcher) -> JoinHandle<()> {
    let held = holds_launcher(&deps);
    if held {
        launcher.hold_for_repair();
    }
    tokio::spawn(async move {
        while repair(&deps).await.is_err() {
            tokio::time::sleep(RETRY_EVERY).await;
        }
        if held {
            launcher.end_repair_hold();
        }
    })
}
