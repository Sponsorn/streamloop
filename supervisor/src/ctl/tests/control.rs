use super::*;

#[test]
fn a_jump_by_id_lands_on_that_video_when_the_index_counts_a_video_the_list_left_out() {
    // Node's list had a private video at 1, so "c" is its row 3; here "c" is at 2
    let mut ctl = test_ctl("jump-id", &["a", "b", "c"]);

    let reply = send_control(&mut ctl, "jump", Some(3), Some("c")).unwrap();

    assert_eq!((reply["targetIndex"].clone(), reply["targetId"].clone()), (json!(2), json!("c")));
}

#[test]
fn a_jump_with_an_unknown_id_falls_back_to_the_index() {
    let mut ctl = test_ctl("jump-unknown-id", &["a", "b", "c"]);

    assert_eq!(send_control(&mut ctl, "jump", Some(1), Some("gone")).unwrap()["targetIndex"], json!(1));
    assert!(send_control(&mut ctl, "jump", Some(5), Some("gone")).is_err(), "an out-of-range index still errors");
    assert_eq!(send_control(&mut ctl, "jump", Some(0), None).unwrap()["targetIndex"], json!(0));
}

#[test]
fn restart_encoder_control_takes_the_encoder_down_path() {
    let mut ctl = test_ctl("restart-encoder", &["a", "b", "c"]);
    ctl.seams.push(Seam { offset: BASE, index: 1, source: Source::File, start_pos: 12.0 });
    (ctl.enc.child, ctl.waiting_for_key) = (Some(exited_child()), false);

    let reply = ctl.control("restart-encoder", None, Some("twitch shows the channel offline".into()));

    assert_eq!(reply, Ok(json!({"accepted": true})));
    assert!(ctl.enc.child.is_none() && ctl.enc.restart_at.is_some(), "the encoder is not down with a restart scheduled");
    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 12.0, "encoder-restart")), "does not resume at P_view");
    let ev = events(&ctl);
    assert!(ev.contains(&("info".into(), "encoder-restart-requested".into())) && ev.iter().any(|(_, k)| k == "encoder-exit"), "{ev:?}");
    let log = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-")).unwrap();
    assert!(std::fs::read_to_string(log.path()).unwrap().contains("twitch shows the channel offline"));
    assert_eq!(ctl.control("restart-encoder", None, None), Ok(json!({"accepted": true, "alreadyRestarting": true})), "a restart is already pending");
    ctl.waiting_for_key = true;
    assert!(ctl.control("restart-encoder", None, None).is_err(), "no encoder until a key arrives");
}

#[test]
fn control_replies_round_trip_through_the_common_types() {
    let mut ctl = test_ctl("api-control", &["a", "b", "c"]);
    ctl.waiting_for_key = false;

    let jump = send_control(&mut ctl, "jump", Some(2), None).unwrap();
    let restart_encoder = send_control(&mut ctl, "restart-encoder", None, None).unwrap();

    assert_eq!(through_common::<streamloop_common::api::ControlReply>(&jump), jump);
    assert_eq!(restart_encoder, json!({"accepted": true, "alreadyRestarting": true}));
    assert_eq!(through_common::<streamloop_common::api::ControlReply>(&restart_encoder), restart_encoder);
}
