//! A manifest written and signed by build/manifest.mjs (Node) must verify with the Rust checker.
//! The fixture holds a throwaway test key's public half; regenerate it with the helpers in build/manifest.mjs.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use streamloop_common::manifest::{RELEASE_PUBLIC_KEY, verify};

fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/js-signed-manifest").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn test_key() -> [u8; 32] {
    let text = String::from_utf8(fixture("test-release-key.txt")).unwrap();
    STANDARD.decode(text.trim()).unwrap().try_into().unwrap()
}

#[test]
fn a_manifest_signed_by_the_node_build_verifies_with_the_rust_checker() {
    // Arrange
    let bytes = fixture("streamloop-v3.3.0.json");
    let sig = String::from_utf8(fixture("streamloop-v3.3.0.json.sig")).unwrap();

    // Act
    let manifest = verify(&bytes, &sig, &test_key()).expect("verifies");

    // Assert
    assert_eq!(manifest.version, "3.3.0");
    assert_eq!(manifest.parts.len(), 6);
    assert!(manifest.parts.iter().any(|p| p.path == "yt-dlp/yt-dlp.exe" && !p.update));
}

#[test]
fn a_test_signed_manifest_fails_against_the_release_key() {
    // Arrange
    let bytes = fixture("streamloop-v3.3.0.json");
    let sig = String::from_utf8(fixture("streamloop-v3.3.0.json.sig")).unwrap();

    // Act
    let result = verify(&bytes, &sig, &RELEASE_PUBLIC_KEY);

    // Assert
    assert!(result.is_err());
}
