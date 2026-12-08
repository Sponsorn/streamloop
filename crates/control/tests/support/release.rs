//! Signed releases for the updater's tests: a throwaway key, a manifest naming the exe and its parts, and its signature.
#![allow(dead_code)]

use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

pub fn public_key() -> [u8; 32] {
    signing_key().verifying_key().to_bytes()
}

pub fn public_key_b64() -> String {
    base64::engine::general_purpose::STANDARD.encode(public_key())
}

pub fn sign(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(signing_key().sign(bytes).to_bytes())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// A part as the manifest names it: its path, the bytes the server holds, and whether the updater replaces it.
#[derive(Clone)]
pub struct PartSpec {
    pub path: String,
    pub bytes: Vec<u8>,
    pub update: bool,
    /// What the manifest says; `None` means the real length of `bytes`.
    pub size: Option<u64>,
    /// What the manifest says; `None` means the real hash of `bytes`.
    pub sha256: Option<String>,
    /// What the manifest says; `None` means `url`'s default.
    pub url: Option<String>,
}

impl PartSpec {
    pub fn new(path: &str, bytes: &[u8]) -> PartSpec {
        PartSpec { path: path.into(), bytes: bytes.to_vec(), update: true, size: None, sha256: None, url: None }
    }

    pub fn file_name(&self) -> String {
        self.path.rsplit('/').next().unwrap().to_string()
    }

    pub fn url(&self, base: &str, version: &str) -> String {
        format!("{base}/v{version}/part-{}", self.file_name())
    }
}

/// The manifest's bytes for release `version`, its parts' URLs under `base/v<version>/`.
pub fn manifest_bytes(version: &str, exe: &[u8], base: &str, parts: &[PartSpec]) -> Vec<u8> {
    let parts: Vec<Value> = parts
        .iter()
        .map(|p| {
            json!({
                "path": p.path, "version": "1", "url": p.url.clone().unwrap_or_else(|| p.url(base, version)),
                "sha256": p.sha256.clone().unwrap_or_else(|| sha256_hex(&p.bytes)),
                "size": p.size.unwrap_or(p.bytes.len() as u64), "update": p.update,
            })
        })
        .collect();
    let manifest = json!({
        "version": version,
        "exe": { "name": format!("streamloop-v{version}.exe"), "sha256": sha256_hex(exe), "size": exe.len() },
        "parts": parts,
    });
    serde_json::to_vec_pretty(&manifest).unwrap()
}
