//! `ROOT\data\twitch-auth.json`: the Twitch sign-ins. The refresh token in it is
//! only ever a DPAPI blob; this module does no protecting itself.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSignIn {
    pub login: String,
    pub user_id: String,
    pub refresh_token_protected: String,
    #[serde(default)]
    pub seen_live: bool,
    /// The not-seen-live warning went out for this sign-in.
    #[serde(default)]
    pub not_seen_warned: bool,
    #[serde(default)]
    pub lapsed: bool,
    /// RFC 3339.
    pub saved_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AuthFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<StoredSignIn>,
    /// Roles this version does not know (the chat bot's, later) survive a save.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

/// A missing or unreadable file reads as no sign-in; an unreadable one logs a warning
/// (never its contents).
pub fn load(path: &Path) -> AuthFile {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return AuthFile::default(),
        Err(e) => {
            tracing::warn!("Could not read {}: {e}", path.display());
            return AuthFile::default();
        }
    };
    match serde_json::from_str(&text) {
        Ok(file) => file,
        Err(e) => {
            tracing::warn!("Could not parse {}: {e}", path.display());
            AuthFile::default()
        }
    }
}

/// Creates `data\` when it is missing.
pub fn save(path: &Path, file: &AuthFile) -> io::Result<()> {
    let json = serde_json::to_string_pretty(file).map_err(io::Error::other)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, json)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// A missing file is Ok.
pub fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
