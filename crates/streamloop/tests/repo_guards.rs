//! Source guards over the whole workspace.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_command_new_outside_procs() {
    // Arrange
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let mut files = vec![];
    rust_files(&root.join("supervisor").join("src"), &mut files);
    for krate in std::fs::read_dir(root.join("crates")).unwrap().flatten() {
        rust_files(&krate.path().join("src"), &mut files);
    }
    let allowed = Path::new("crates").join("common").join("src").join("procs.rs");

    // Act
    let offenders: Vec<String> = files
        .iter()
        .filter(|f| !f.ends_with(&allowed))
        .filter(|f| std::fs::read_to_string(f).unwrap().contains("Command::new("))
        .map(|f| f.strip_prefix(&root).unwrap_or(f).display().to_string())
        .collect();

    // Assert
    assert!(files.len() > 10, "the scan found only {} files", files.len());
    let registration = Path::new("crates").join("install").join("src").join("registration.rs");
    assert!(files.iter().any(|f| f.ends_with(&registration)), "the scan skipped crates/install");
    assert!(offenders.is_empty(), "Command::new outside streamloop_common::procs: {offenders:?}");
}

#[test]
fn the_control_process_never_starts_the_app() {
    // Arrange: the window opens from the app only, so no control process source names the `ui` mode
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let mut files = vec![];
    rust_files(&root.join("crates").join("control").join("src"), &mut files);

    // Act
    let offenders: Vec<String> = files
        .iter()
        .filter(|f| {
            let text = std::fs::read_to_string(f).unwrap();
            text.contains("\"ui\"") || text.contains("\"detach ui")
        })
        .map(|f| f.strip_prefix(&root).unwrap_or(f).display().to_string())
        .collect();

    // Assert
    assert!(files.len() > 10, "the scan found only {} files", files.len());
    assert!(offenders.is_empty(), "the control process builds a `detach ui` command: {offenders:?}");
}
