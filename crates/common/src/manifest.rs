use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

/// The public half of StreamLoop's release signing key. The private half lives outside the repo.
pub const RELEASE_PUBLIC_KEY: [u8; 32] = [
    0x84, 0x16, 0x2f, 0x4d, 0x17, 0xab, 0x7a, 0xed, 0xa9, 0x12, 0xef, 0x87, 0x0e, 0x3c, 0xe5, 0xa6,
    0x7a, 0xc5, 0xa6, 0xf2, 0x11, 0x2f, 0xa8, 0x88, 0xd9, 0xf4, 0x30, 0x70, 0xa4, 0xdc, 0x77, 0xb6,
];

/// What `streamloop.exe --release-key` prints, for the release build's check of a signature.
pub fn release_public_key_b64() -> String {
    STANDARD.encode(RELEASE_PUBLIC_KEY)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub exe: ExeEntry,
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExeEntry {
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

/// `path` is relative to the install root and uses `/` separators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub path: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub update: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    BadSignature,
    Unreadable(String),
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::BadSignature => write!(f, "the manifest's signature does not match"),
            ManifestError::Unreadable(why) => write!(f, "the manifest cannot be read: {why}"),
        }
    }
}

impl std::error::Error for ManifestError {}

impl Manifest {
    pub fn update_parts(&self) -> impl Iterator<Item = &Part> {
        self.parts.iter().filter(|part| part.update)
    }
}

pub fn manifest_name(version: &str) -> String {
    format!("streamloop-v{version}.json")
}

pub fn signature_name(version: &str) -> String {
    format!("streamloop-v{version}.json.sig")
}

/// Checks the signature over the exact bytes before anything is parsed, then refuses paths that
/// could leave the install root: `Layout::part` joins whatever it is given.
pub fn verify(
    manifest: &[u8],
    signature_b64: &str,
    key: &[u8; 32],
) -> Result<Manifest, ManifestError> {
    let signature = STANDARD
        .decode(signature_b64.trim())
        .ok()
        .and_then(|bytes| Signature::from_slice(&bytes).ok())
        .ok_or(ManifestError::BadSignature)?;
    let key = VerifyingKey::from_bytes(key).map_err(|_| ManifestError::BadSignature)?;
    key.verify_strict(manifest, &signature)
        .map_err(|_| ManifestError::BadSignature)?;

    let parsed: Manifest = serde_json::from_slice(manifest)
        .map_err(|e| ManifestError::Unreadable(e.to_string()))?;
    check_relative(&parsed.exe.name)?;
    for part in &parsed.parts {
        check_relative(&part.path)?;
    }
    Ok(parsed)
}

fn check_relative(path: &str) -> Result<(), ManifestError> {
    let bad = path.is_empty()
        || path.contains('\\')
        || path.contains(':')
        || path.starts_with('/')
        || path.split('/').any(|segment| segment.is_empty() || segment == "." || segment == "..");
    if bad {
        return Err(ManifestError::Unreadable(format!(
            "the path {path:?} does not stay inside the install folder"
        )));
    }
    Ok(())
}

/// A SHA-256 as a manifest writes it: 64 lowercase hex characters.
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The key a release is checked against: the test key only when the test-releases switch is set.
/// A test key that is not base64 or not 32 bytes is ignored, so a test-signed manifest then fails
/// against the release key.
pub fn release_key(test_releases_set: bool, test_key_b64: Option<&str>) -> [u8; 32] {
    if !test_releases_set {
        return RELEASE_PUBLIC_KEY;
    }
    test_key_b64
        .and_then(|b64| STANDARD.decode(b64.trim()).ok())
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .unwrap_or(RELEASE_PUBLIC_KEY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn public(key: &SigningKey) -> [u8; 32] {
        key.verifying_key().to_bytes()
    }

    fn sign(key: &SigningKey, bytes: &[u8]) -> String {
        STANDARD.encode(key.sign(bytes).to_bytes())
    }

    fn sample_json(exe_name: &str, part_path: &str) -> Vec<u8> {
        format!(
            r#"{{"version":"3.3.0","exe":{{"name":"{exe_name}","sha256":"aa","size":10}},"parts":[
            {{"path":"{part_path}","version":"8.0","url":"https://github.com/x/y","sha256":"bb","size":20,"update":true}},
            {{"path":"yt-dlp/yt-dlp.exe","version":"2026.1.1","url":"https://github.com/x/z","sha256":"cc","size":30,"update":false}}]}}"#
        )
        .into_bytes()
    }

    fn good_json() -> Vec<u8> {
        sample_json("streamloop-v3.3.0.exe", "ffmpeg/ffmpeg.exe")
    }

    #[test]
    fn a_manifest_signed_by_the_key_verifies() {
        // Arrange
        let key = signing_key(1);
        let bytes = good_json();
        let signature = sign(&key, &bytes);

        // Act
        let manifest = verify(&bytes, &signature, &public(&key)).unwrap();

        // Assert
        assert_eq!(manifest.version, "3.3.0");
        assert_eq!(manifest.exe.name, "streamloop-v3.3.0.exe");
        assert_eq!(manifest.parts.len(), 2);
        assert_eq!(manifest.parts[0].path, "ffmpeg/ffmpeg.exe");
    }

    #[test]
    fn a_signature_with_a_trailing_newline_verifies() {
        // Arrange
        let key = signing_key(1);
        let bytes = good_json();
        let signature = format!("{}\r\n", sign(&key, &bytes));

        // Act
        let result = verify(&bytes, &signature, &public(&key));

        // Assert
        assert!(result.is_ok());
    }

    #[test]
    fn one_changed_byte_fails_the_signature() {
        // Arrange
        let key = signing_key(1);
        let bytes = good_json();
        let signature = sign(&key, &bytes);
        let mut changed = bytes.clone();
        let at = changed.iter().position(|b| *b == b'8').unwrap();
        changed[at] = b'9';

        // Act
        let result = verify(&changed, &signature, &public(&key));

        // Assert
        assert_eq!(result, Err(ManifestError::BadSignature));
    }

    #[test]
    fn another_key_fails_the_signature() {
        // Arrange
        let bytes = good_json();
        let signature = sign(&signing_key(2), &bytes);

        // Act
        let result = verify(&bytes, &signature, &public(&signing_key(1)));

        // Assert
        assert_eq!(result, Err(ManifestError::BadSignature));
    }

    #[test]
    fn a_signature_that_is_not_base64_or_the_wrong_length_fails_the_signature() {
        // Arrange
        let key = signing_key(1);
        let bytes = good_json();
        let short = STANDARD.encode([1u8; 10]);

        // Act
        let garbage = verify(&bytes, "not base64 !!", &public(&key));
        let wrong_length = verify(&bytes, &short, &public(&key));
        let empty = verify(&bytes, "", &public(&key));

        // Assert
        assert_eq!(garbage, Err(ManifestError::BadSignature));
        assert_eq!(wrong_length, Err(ManifestError::BadSignature));
        assert_eq!(empty, Err(ManifestError::BadSignature));
    }

    #[test]
    fn the_signature_is_checked_before_the_bytes_are_parsed() {
        // Arrange
        let key = signing_key(1);
        let not_json = b"this is not json at all";
        let signature = sign(&signing_key(2), not_json);

        // Act
        let result = verify(not_json, &signature, &public(&key));

        // Assert
        assert_eq!(result, Err(ManifestError::BadSignature));
    }

    #[test]
    fn a_signed_manifest_that_is_not_json_is_unreadable() {
        // Arrange
        let key = signing_key(1);
        let not_json = b"this is not json at all";
        let signature = sign(&key, not_json);

        // Act
        let result = verify(not_json, &signature, &public(&key));

        // Assert
        assert!(matches!(result, Err(ManifestError::Unreadable(_))));
    }

    #[test]
    fn a_signed_manifest_with_an_unsafe_part_path_is_unreadable() {
        // Arrange
        let key = signing_key(1);
        let unsafe_paths = [
            "",
            "/ffmpeg/ffmpeg.exe",
            "C:/Windows/evil.exe",
            "C:evil.exe",
            "ffmpeg\\\\ffmpeg.exe",
            "../evil.exe",
            "ffmpeg/../../evil.exe",
            "ffmpeg//ffmpeg.exe",
            "ffmpeg/./ffmpeg.exe",
        ];

        for path in unsafe_paths {
            let bytes = sample_json("streamloop-v3.3.0.exe", path);
            let signature = sign(&key, &bytes);

            // Act
            let result = verify(&bytes, &signature, &public(&key));

            // Assert
            assert!(
                matches!(result, Err(ManifestError::Unreadable(_))),
                "path {path:?} was accepted"
            );
        }
    }

    #[test]
    fn a_signed_manifest_with_an_unsafe_exe_name_is_unreadable() {
        // Arrange
        let key = signing_key(1);
        let unsafe_names = ["", "..", "../streamloop.exe", "C:/streamloop.exe", "a\\\\b.exe", "/x.exe"];

        for name in unsafe_names {
            let bytes = sample_json(name, "ffmpeg/ffmpeg.exe");
            let signature = sign(&key, &bytes);

            // Act
            let result = verify(&bytes, &signature, &public(&key));

            // Assert
            assert!(
                matches!(result, Err(ManifestError::Unreadable(_))),
                "name {name:?} was accepted"
            );
        }
    }

    #[test]
    fn the_test_key_is_ignored_without_test_releases() {
        // Arrange
        let test_key = STANDARD.encode(public(&signing_key(3)));

        // Act
        let key = release_key(false, Some(&test_key));

        // Assert
        assert_eq!(key, RELEASE_PUBLIC_KEY);
    }

    #[test]
    fn the_test_key_is_used_with_test_releases() {
        // Arrange
        let test = signing_key(3);
        let test_key = STANDARD.encode(public(&test));

        // Act
        let key = release_key(true, Some(&test_key));

        // Assert
        assert_eq!(key, public(&test));
    }

    #[test]
    fn test_releases_without_a_test_key_use_the_release_key() {
        // Act
        let key = release_key(true, None);

        // Assert
        assert_eq!(key, RELEASE_PUBLIC_KEY);
    }

    #[test]
    fn an_unusable_test_key_falls_back_to_the_release_key() {
        // Arrange
        let wrong_length = STANDARD.encode([5u8; 16]);

        // Act
        let not_base64 = release_key(true, Some("%%% not base64"));
        let short = release_key(true, Some(&wrong_length));
        let empty = release_key(true, Some(""));

        // Assert
        assert_eq!(not_base64, RELEASE_PUBLIC_KEY);
        assert_eq!(short, RELEASE_PUBLIC_KEY);
        assert_eq!(empty, RELEASE_PUBLIC_KEY);
    }

    #[test]
    fn a_manifest_signed_by_the_test_key_fails_against_the_release_key() {
        // Arrange
        let test = signing_key(3);
        let bytes = good_json();
        let signature = sign(&test, &bytes);
        let key = release_key(true, Some("%%% not base64"));

        // Act
        let result = verify(&bytes, &signature, &key);

        // Assert
        assert_eq!(result, Err(ManifestError::BadSignature));
    }

    #[test]
    fn update_parts_leaves_out_install_only_parts() {
        // Arrange
        let key = signing_key(1);
        let bytes = good_json();
        let manifest = verify(&bytes, &sign(&key, &bytes), &public(&key)).unwrap();

        // Act
        let paths: Vec<&str> = manifest.update_parts().map(|p| p.path.as_str()).collect();

        // Assert
        assert_eq!(paths, vec!["ffmpeg/ffmpeg.exe"]);
    }

    #[test]
    fn a_sha256_is_64_lowercase_hex_characters() {
        // Arrange
        let good = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

        // Act, assert
        assert!(is_sha256_hex(good));
        assert!(!is_sha256_hex(&good.to_uppercase()));
        assert!(!is_sha256_hex(&good[1..]));
        assert!(!is_sha256_hex(&format!("{good}0")));
        assert!(!is_sha256_hex(&good.replace('a', "g")));
        assert!(!is_sha256_hex(""));
    }

    #[test]
    fn the_release_assets_are_named_after_the_version() {
        // Act
        let manifest = manifest_name("3.3.0");
        let signature = signature_name("3.3.0");

        // Assert
        assert_eq!(manifest, "streamloop-v3.3.0.json");
        assert_eq!(signature, "streamloop-v3.3.0.json.sig");
    }
}
