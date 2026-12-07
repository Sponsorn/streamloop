use super::*;
use crate::ctl::reload::{KeyReload, key_after_reload};

/// A control loop playing PLa whose config.json now names `next`; the fetch of `next` has not landed.
fn reload_ctl(name: &str, next: &str) -> TestCtl {
    let mut ctl = test_ctl(name, &["a", "b"]);
    (ctl.playlist, ctl.settings.playlist_id) = ("PLa".into(), "PLa".into());
    std::fs::create_dir_all(ctl.args.config.parent().unwrap()).unwrap();
    std::fs::write(&ctl.args.config, json!({"playlists": [{"id": next}], "supervisor": {}}).to_string()).unwrap();
    ctl
}

#[test]
fn a_reload_to_another_playlist_with_an_index_starts_at_that_video() {
    let mut ctl = reload_ctl("reload-index", "PLb");

    ctl.reload(None, Some(3), None).unwrap();
    ctl.on_playlist("PLb".into(), entries(&["p", "q", "r", "s", "t"]));

    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((3, "control")));
}

#[test]
fn a_reload_index_past_the_end_of_the_new_playlist_clamps_to_its_last_video() {
    let mut ctl = reload_ctl("reload-clamp", "PLb");

    ctl.reload(None, Some(9), None).unwrap();
    ctl.on_playlist("PLb".into(), entries(&["p", "q", "r"]));

    assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(2));
}

#[test]
fn a_reload_to_another_playlist_without_an_index_starts_at_video_0() {
    let mut ctl = reload_ctl("reload-no-index", "PLb");

    ctl.reload(None, None, None).unwrap();
    ctl.on_playlist("PLb".into(), entries(&["p", "q", "r", "s"]));

    assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(0));
}

#[test]
fn a_reload_of_the_same_playlist_ignores_the_index() {
    let mut ctl = reload_ctl("reload-same", "PLa");
    ctl.set_target(1, 4.0, "coldstart", false);

    ctl.reload(None, Some(0), Some("b".into())).unwrap();

    assert!(!ctl.playlist_wanted, "the same playlist was fetched again");
    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((1, "coldstart")));
    assert_eq!(ctl.control_seq, 0, "the index jumped");
}

#[test]
fn a_reload_id_found_in_the_new_playlist_wins_over_the_index() {
    let mut ctl = reload_ctl("reload-id", "PLb");

    // Node's row 3 counted a private video the supervisor's list leaves out
    ctl.reload(None, Some(3), Some("s".into())).unwrap();
    ctl.on_playlist("PLb".into(), entries(&["p", "q", "s", "t"]));

    assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(2));
}

#[test]
fn a_reload_id_missing_from_the_new_playlist_falls_back_to_the_index() {
    let mut ctl = reload_ctl("reload-unknown-id", "PLb");

    ctl.reload(None, Some(1), Some("gone".into())).unwrap();
    ctl.on_playlist("PLb".into(), entries(&["p", "q", "r"]));

    assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(1));
}

#[test]
fn a_switch_before_the_first_playlist_loads_starts_at_its_video_not_the_resume_point() {
    let mut ctl = reload_ctl("reload-first", "PLb");
    (ctl.videos, ctl.playlist) = (vec![], String::new());
    std::fs::write(ctl.state_file(), json!({"id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

    ctl.reload(None, Some(3), None).unwrap();
    ctl.on_playlist("PLb".into(), entries(&["p", "q", "r", "s", "t"]));

    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos)), Some((3, 0.0)));
}

#[test]
fn a_reload_applies_the_cookie_browser_to_yt_dlp_at_once() {
    let mut ctl = reload_ctl("reload-cookies", "PLa");
    std::fs::write(&ctl.args.config, json!({"playlists": [{"id": "PLa"}], "supervisor": {}, "ytdlCookiesFromBrowser": "firefox"}).to_string()).unwrap();

    let r = ctl.reload(None, None, None).unwrap();

    assert_eq!(*ctl.yt.cookies.lock().unwrap(), "firefox");
    assert_eq!(r["restartRequired"], false);
}

#[test]
fn a_playlist_switch_ends_the_saved_list_mode() {
    let mut ctl = reload_ctl("from-saved-switch", "PLb");
    ctl.from_saved = true;

    ctl.reload(None, None, None).unwrap();
    ctl.on_playlist("PLb".into(), entries(&["p", "q"]));

    assert!(!ctl.from_saved);
}

#[test]
fn a_reload_naming_a_list_in_the_ring_starts_at_its_video_without_a_fetch() {
    let mut ctl = ring_ctl("ring-named");
    on_air(&mut ctl, 0, 12.0);

    ctl.reload(Some("PLb".into()), Some(1), None).unwrap();

    assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.reason)), Some(("q".to_string(), "control")));
    assert!(!ctl.playlist_wanted, "the list was fetched again");
    assert_eq!(ctl.settings.playlist_ids, ["PLa", "PLb"], "the configured order changed");
}

#[test]
fn a_reload_naming_a_video_id_finds_it_in_that_list() {
    let mut ctl = ring_ctl("ring-named-id");
    on_air(&mut ctl, 0, 12.0);

    ctl.reload(Some("PLb".into()), Some(0), Some("r".into())).unwrap();

    assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("r".to_string()));
}

#[test]
fn a_reload_naming_a_list_with_no_video_starts_at_its_first() {
    let mut ctl = ring_ctl("ring-named-first");
    on_air(&mut ctl, 0, 12.0);

    ctl.reload(Some("PLb".into()), None, None).unwrap();

    assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("p".to_string()));
}

#[test]
fn a_reload_naming_a_video_in_the_list_on_air_starts_there() {
    let mut ctl = ring_ctl("ring-named-same");
    on_air(&mut ctl, 2, 12.0);

    ctl.reload(Some("PLb".into()), Some(2), None).unwrap();

    assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("r".to_string()));
}

#[test]
fn a_reload_naming_the_list_on_air_with_no_video_moves_nothing() {
    let mut ctl = ring_ctl("ring-named-same-no-video");
    on_air(&mut ctl, 2, 12.0);

    ctl.reload(Some("PLb".into()), None, None).unwrap();

    assert_eq!(ctl.control_seq, 0);
}

#[test]
fn a_reload_naming_a_list_not_in_the_config_is_refused() {
    let mut ctl = ring_ctl("ring-named-unknown");
    on_air(&mut ctl, 0, 12.0);

    let r = ctl.reload(Some("PLother".into()), None, None);

    assert!(r.is_err());
    assert_eq!(ctl.target.as_ref().map(|t| t.index), None);
}

#[test]
fn a_reload_naming_a_list_that_has_not_loaded_fetches_it_and_starts_there() {
    let mut ctl = ring_ctl("ring-named-fetch");
    on_air(&mut ctl, 0, 12.0);
    write_config(&ctl, &["PLa", "PLb", "PLc"]);

    ctl.reload(Some("PLc".into()), Some(1), None).unwrap();
    assert!(ctl.playlist_wanted);
    ctl.on_playlist("PLc".into(), entries(&["x", "y"]));

    assert_eq!(ring(&ctl), ["a", "b", "p", "q", "r", "x", "y"]);
    assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("y".to_string()));
}

#[test]
fn a_reload_with_no_name_stays_on_the_list_the_ring_moved_on_to() {
    let mut ctl = ring_ctl("ring-settings-save");
    on_air(&mut ctl, 3, 12.0);

    ctl.reload(None, None, None).unwrap();

    assert_eq!(ctl.control_seq, 0, "a settings save moved the stream");
    assert!(!ctl.playlist_wanted);
    assert_eq!(ctl.settings.playlist_id, "PLb");
}

#[test]
fn a_reload_with_no_name_keeps_trying_a_list_played_from_its_saved_copy() {
    let mut ctl = ring_ctl("ring-settings-save-saved");
    on_air(&mut ctl, 0, 12.0);
    (ctl.from_saved, ctl.playlist_wanted) = (true, true);

    ctl.reload(None, None, None).unwrap();

    assert!(ctl.playlist_wanted, "the retry of the real list stopped");
}

#[test]
fn a_reload_dropping_the_list_on_air_goes_to_a_list_that_is_left() {
    let mut ctl = ring_ctl("ring-dropped");
    on_air(&mut ctl, 0, 12.0);
    write_config(&ctl, &["PLb"]);

    ctl.reload(None, None, None).unwrap();

    assert_eq!(ring(&ctl), ["p", "q", "r"]);
    assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("p".to_string(), 0.0)));
}

#[test]
fn a_reload_dropping_another_list_keeps_the_video_on_air() {
    let mut ctl = ring_ctl("ring-dropped-other");
    on_air(&mut ctl, 1, 42.0);
    write_config(&ctl, &["PLa"]);

    ctl.reload(None, None, None).unwrap();

    assert_eq!(ring(&ctl), ["a", "b"]);
    assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("b".to_string(), 42.0)));
}

#[test]
fn reload_reply_round_trips_through_the_common_types() {
    let mut ctl = reload_ctl("api-reload", "PLa");

    let reply = ctl.reload(None, None, None).unwrap();

    assert!(reply["streamKeyProblem"].is_string(), "the fixture has no key: {reply}");
    assert_eq!(through_common::<streamloop_common::api::ReloadReply>(&reply), reply);
}

#[test]
fn a_bad_key_on_reload_while_streaming_warns_once_and_stays_visible() {
    let unreadable = || Err(("stream-key-unreadable", "cannot decrypt".to_string()));
    assert_eq!(
        key_after_reload(false, false, unreadable()),
        KeyReload { problem: Some("cannot decrypt".into()), event: Some(("warn", "stream-key-unreadable")), start_encoder: false }
    );
    assert_eq!(key_after_reload(false, true, unreadable()).event, None, "one warning per streak");
    assert_eq!(key_after_reload(false, true, unreadable()).problem.as_deref(), Some("cannot decrypt"));
    assert_eq!(key_after_reload(false, true, Ok(())), KeyReload { problem: None, event: None, start_encoder: false });
    // needs-stream-key: the startup event was the one; a working key starts the encoder
    assert_eq!(key_after_reload(true, true, Err(("stream-key-missing", "none".into()))).event, None);
    assert_eq!(key_after_reload(true, true, Ok(())), KeyReload { problem: None, event: None, start_encoder: true });
}
