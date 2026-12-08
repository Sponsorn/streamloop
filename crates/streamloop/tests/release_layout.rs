//! Guards over the release build: the layout it ships against the paths the code resolves.

use std::path::{Path, PathBuf};

use streamloop_common::paths::{Layout, PART_PATHS};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// The quoted paths inside `PART_PATHS = [ ... ];` of build/release-layout.js, and the exe.
fn full_layout() -> Vec<String> {
    let js = read("build/release-layout.js");
    let start = js.find("PART_PATHS = [").expect("PART_PATHS in release-layout.js");
    let body = &js[start..];
    let body = &body[..body.find("];").expect("end of PART_PATHS")];
    let mut paths: Vec<String> = body.split('\'').skip(1).step_by(2).map(str::to_string).collect();
    paths.push("streamloop.exe".to_string());
    paths
}

/// A path is covered when the layout names it, a folder above it, or a file inside it.
fn covered(layout: &[String], rel: &str) -> bool {
    layout.iter().any(|p| p == rel || rel.starts_with(&format!("{p}/")) || p.starts_with(&format!("{rel}/")))
}

/// `app` and `data` are folders the install or the bridge ZIP creates empty; what is inside them is made at run time.
fn is_made_at_run_time(rel: &str) -> bool {
    ["app", "data"].iter().any(|dir| rel == *dir || rel.starts_with(&format!("{dir}/")))
}

#[test]
fn layout_covers_every_path_the_layout_struct_names() {
    // Arrange
    let root = Path::new("ROOT");
    let l = Layout::new(root);
    let named = [
        &l.ffmpeg, &l.ytdlp, &l.deno, &l.plugins, &l.token_server, &l.slate, &l.data, &l.exe,
        &l.app_dir, &l.stopped_marker, &l.rolled_back, &l.setup_report,
        &l.waiting_for_start, &l.update_state, &l.twitch_auth,
    ];
    let layout = full_layout();

    // Act
    let missing: Vec<String> = named
        .iter()
        .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"))
        .filter(|rel| !is_made_at_run_time(rel))
        .filter(|rel| !covered(&layout, rel))
        .collect();

    // Assert
    assert!(layout.len() > 6, "parsed only {layout:?}");
    assert!(missing.is_empty(), "paths in Layout but not in PART_PATHS: {missing:?}");
}

#[test]
fn the_release_ships_no_config_example_and_no_start_bat() {
    // Arrange
    let layout = full_layout();
    let prepare = read("build/prepare-release.js");

    // Assert
    assert!(layout.iter().any(|p| p == "streamloop.exe"));
    for gone in ["app/config.json", "app/config.example.json", "START.bat", "README.txt"] {
        assert!(!layout.iter().any(|p| p == gone), "{gone} is in {layout:?}");
    }
    assert!(
        !prepare.contains("START.bat") && !prepare.contains("README.txt") && !prepare.contains("config.example.json"),
        "the build still copies a legacy file"
    );
}

#[test]
fn there_is_no_update_layout() {
    // Arrange
    let layout = read("build/release-layout.js");
    let verify = read("build/verify-release.mjs");
    let prepare = read("build/prepare-release.js");
    let package = read("package.json");

    // Assert
    assert!(!layout.contains("UPDATE_LAYOUT") && !verify.contains("UPDATE_LAYOUT"));
    assert!(!prepare.contains("--slim") && !package.contains("build:release:slim"));
    assert!(!prepare.contains("components.json"));
    assert!(!full_layout().iter().any(|p| p.starts_with("app/src") || p.starts_with("app/node_modules")));
}

#[test]
fn the_release_build_enables_no_test_feature() {
    // Arrange
    let prepare = read("build/prepare-release.js");
    let manifest = read("crates/streamloop/Cargo.toml");
    let builds: Vec<&str> = prepare.lines().filter(|l| l.contains("cargo build")).collect();
    let defaults: Vec<&str> = manifest.lines().filter(|l| l.trim_start().starts_with("default")).collect();

    // Assert
    assert!(manifest.contains("test-supervisor-fails = []") && manifest.contains("test-control-fails = []"));
    assert!(!builds.is_empty(), "no cargo build in prepare-release.js");
    assert!(builds.iter().all(|l| !l.contains("--features") && !l.contains("--all-features") && !l.contains(" -F")), "{builds:?}");
    assert!(defaults.iter().all(|l| !l.contains("test-")), "{defaults:?}");
}

#[test]
fn cargo_and_package_json_versions_match() {
    // Arrange
    let package: serde_json::Value = serde_json::from_str(&read("package.json")).unwrap();

    // Assert
    assert_eq!(package["version"].as_str().unwrap(), env!("CARGO_PKG_VERSION"));
}

#[test]
fn layout_ships_the_rust_token_server_and_neither_pot_nor_node() {
    // Arrange
    let layout = full_layout();

    // Assert
    assert!(layout.iter().any(|p| p == "supervisor/streamloop-pot.exe"), "{layout:?}");
    assert!(!layout.iter().any(|p| p.starts_with("pot/") || p.starts_with("node/")), "{layout:?}");
}

#[test]
fn the_release_build_ships_no_node_and_writes_no_node_version() {
    // Arrange
    let prepare = read("build/prepare-release.js");

    // Assert
    assert!(!prepare.contains("node-version.txt") && !prepare.contains("nodejs.org"), "the build still handles Node");
    assert!(prepare.contains("streamloop-pot.exe"), "the build never copies the token server");
}

#[test]
fn the_token_server_has_its_own_version() {
    // Arrange
    let manifest = read("tokenserver/Cargo.toml");
    let version = manifest
        .lines()
        .find_map(|l| l.strip_prefix("version = \"").and_then(|v| v.strip_suffix('"')))
        .expect("a version line in tokenserver/Cargo.toml");

    // Assert
    let parts: Vec<&str> = version.split('.').collect();
    assert!(
        parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
        "the token server's version {version:?} is not a plain X.Y.Z"
    );
}

#[test]
fn the_rust_part_paths_equal_the_build_scripts() {
    // Arrange
    let mut from_js = full_layout();
    from_js.retain(|p| p != "streamloop.exe");

    // Act
    let from_rust: Vec<String> = PART_PATHS.iter().map(|p| p.to_string()).collect();

    // Assert
    assert_eq!(from_rust, from_js);
}
