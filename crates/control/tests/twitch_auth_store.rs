use streamloop_control::twitch_auth_store::{load, remove, save, AuthFile, StoredSignIn};

fn sign_in() -> StoredSignIn {
    StoredSignIn {
        login: "streamer".into(),
        user_id: "123".into(),
        refresh_token_protected: "BLOB".into(),
        seen_live: true,
        not_seen_warned: true,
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
fn a_file_from_before_the_warning_flag_loads_unwarned() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twitch-auth.json");
    let older = r#"{"channel":{"login":"streamer","userId":"123","refreshTokenProtected":"BLOB","seenLive":true,"savedAt":"2026-12-02T10:00:00Z"}}"#;
    std::fs::write(&path, older).unwrap();

    // Act
    let back = load(&path);

    // Assert
    let channel = back.channel.expect("the sign-in loads");
    assert!(channel.seen_live);
    assert!(!channel.not_seen_warned);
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

#[test]
fn a_saved_sign_in_marks_its_folder_as_streamloops_for_the_install() {
    // Arrange: the sign-in beside a held ffmpeg, which alone would make the folder anyone's
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("left");
    std::fs::create_dir_all(root.join("ffmpeg")).unwrap();
    std::fs::write(root.join("ffmpeg").join("ffmpeg.exe"), b"a held ffmpeg").unwrap();
    save(&root.join("data").join("twitch-auth.json"), &AuthFile { channel: Some(sign_in()), ..AuthFile::default() }).unwrap();

    // Act
    let checked = streamloop_install::install::check_folder_with(&root, &[]);

    // Assert
    assert_eq!(checked, Ok(true));
}
