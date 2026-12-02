use streamloop_control::twitch_auth_store::{load, remove, save, AuthFile, StoredSignIn};

fn sign_in() -> StoredSignIn {
    StoredSignIn {
        login: "streamer".into(),
        user_id: "123".into(),
        refresh_token_protected: "BLOB".into(),
        seen_live: true,
        lapsed: false,
        saved_at: "2026-12-02T10:00:00Z".into(),
    }
}

#[test]
fn a_saved_sign_in_reads_back_the_same() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twitch-auth.json");
    let file = AuthFile { channel: Some(sign_in()), ..AuthFile::default() };

    // Act
    save(&path, &file).unwrap();
    let back = load(&path);

    // Assert
    assert_eq!(back, file);
}

#[test]
fn a_missing_file_reads_as_no_sign_in() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();

    // Act
    let back = load(&dir.path().join("none.json"));

    // Assert
    assert_eq!(back, AuthFile::default());
}

#[test]
fn an_unreadable_file_reads_as_no_sign_in() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twitch-auth.json");
    std::fs::write(&path, "not json").unwrap();

    // Act
    let back = load(&path);

    // Assert
    assert_eq!(back, AuthFile::default());
}

#[test]
fn a_save_keeps_roles_it_does_not_know() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twitch-auth.json");
    std::fs::write(&path, r#"{"bot":{"login":"b"}}"#).unwrap();

    // Act
    let mut file = load(&path);
    file.channel = Some(sign_in());
    save(&path, &file).unwrap();

    // Assert
    let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(json["bot"]["login"], "b");
    assert_eq!(json["channel"]["login"], "streamer");
}

#[test]
fn a_save_creates_a_missing_data_folder() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data").join("twitch-auth.json");
    let file = AuthFile { channel: Some(sign_in()), ..AuthFile::default() };

    // Act
    let saved = save(&path, &file);

    // Assert
    assert!(saved.is_ok(), "{saved:?}");
    assert_eq!(load(&path), file);
}

#[test]
fn a_save_leaves_no_tmp_file() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twitch-auth.json");

    // Act
    save(&path, &AuthFile::default()).unwrap();

    // Assert
    assert!(path.exists());
    assert!(!dir.path().join("twitch-auth.json.tmp").exists());
}

#[test]
fn removing_a_missing_file_is_ok() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();

    // Act
    let result = remove(&dir.path().join("none.json"));

    // Assert
    assert!(result.is_ok());
}
