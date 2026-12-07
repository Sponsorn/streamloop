use super::*;

#[test]
fn cookies_yt_dlp_went_on_without_are_a_warning_once_per_streak() {
    let mut ctl = test_ctl("cookies-skipped", &["a"]);
    ctl.settings.cookies_from_browser = "chrome".into();
    let dpapi = "Failed to decrypt with DPAPI. See  https://github.com/yt-dlp/yt-dlp/issues/10927  for more info";

    ctl.yt.note_cookies(Some(dpapi.into()));
    ctl.yt.note_cookies(Some(dpapi.into()));
    ctl.tick();
    ctl.yt.note_cookies(None);
    ctl.yt.note_cookies(Some(dpapi.into()));
    ctl.tick();

    let ev = event_lines(&ctl, "cookies-unreadable");
    assert_eq!(ev.len(), 2, "{ev:?}");
    assert!(ev.iter().all(|e| e["level"] == "warn" && e["browser"] == "chrome"), "{ev:?}");
    assert!(ev[0]["reason"].as_str().unwrap().starts_with("Failed to decrypt with DPAPI"), "{}", ev[0]);
}

/// Every condition `periodic` asks of a state write, so a test sees only the one it is about.
fn ready_to_save_state(ctl: &mut Ctl) {
    ctl.enc.child = Some(exited_child());
    ctl.target = None;
    ctl.step = "none";
    ctl.last_state = Instant::now() - Duration::from_secs(3);
}

#[test]
fn the_state_file_names_the_list_and_counts_within_it() {
    let mut ctl = ring_ctl("ring-state");
    on_air(&mut ctl, 3, 12.0);
    ready_to_save_state(&mut ctl);

    ctl.periodic();

    let s: Value = serde_json::from_str(&std::fs::read_to_string(ctl.state_file()).unwrap()).unwrap();
    assert_eq!((s["playlistId"].as_str(), s["id"].as_str(), s["index"].as_u64()), (Some("PLb"), Some("q"), Some(1)));
}

#[test]
fn no_state_is_saved_while_seams_from_before_a_rebuilt_ring_are_on_air() {
    let mut ctl = ring_ctl("ring-state-settling");
    on_air(&mut ctl, 3, 12.0);
    ready_to_save_state(&mut ctl);
    ctl.ring_settled_at = BASE + ticks(5.0);

    ctl.periodic();

    assert!(!ctl.state_file().exists());
}

#[test]
fn an_encoder_restart_ends_the_wait_for_a_rebuilt_ring_to_settle() {
    let mut ctl = ring_ctl("ring-settle-restart");
    on_air(&mut ctl, 3, 12.0);
    ctl.enc.child = Some(exited_child());
    ctl.ring_settled_at = BASE + ticks(99999.0);

    ctl.encoder_down("test");

    assert_eq!(ctl.ring_settled_at, 0);
}
