use super::*;

#[test]
fn all_skipped_holds_the_target_off_and_a_control_lifts_the_hold() {
    let mut ctl = test_ctl("all-skipped", &["a", "b"]);
    ctl.videos[0].skipped = true;
    ctl.set_target(1, 0.0, "coldstart", false);
    ctl.videos[1].retries = rules::MAX_RETRIES;

    ctl.fail(1, 0.0, "exit", json!({}));

    let now = ctl.now_s();
    assert!(ctl.hold.holding(now), "no hold after every video was skipped");
    assert!(ctl.status()["hold"]["reason"].is_string(), "{}", ctl.status());
    ctl.control("next", None, None).unwrap();
    assert!(!ctl.hold.holding(now), "a control did not lift the hold");
}

#[test]
fn a_feeder_that_will_not_spawn_logs_once_backs_off_and_keeps_its_target() {
    // test_ctl's root has no ffmpeg
    let mut ctl = test_ctl("spawn-failed", &["a", "b"]);

    for _ in 0..5 {
        ctl.start_feeder(1, Source::File, 30.0, "normal", false);
    }

    let critical = events(&ctl).iter().filter(|(l, k)| l == "critical" && k == "feeder-spawn-failed").count();
    assert_eq!(critical, 1, "one event per failure streak");
    assert!(ctl.feeder_after > Instant::now(), "the respawn is not backed off");
    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "normal")), "the video to feed was lost");
}

#[test]
fn a_file_feeder_that_fails_before_any_frame_drops_the_file_and_retries_from_the_url() {
    let mut ctl = test_ctl("bad-file", &["a", "b"]);
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::write(ctl.cache.join("b.mp4"), [0u8; 64]).unwrap();
    (ctl.videos[1].on_disk, ctl.videos[1].disk_bytes) = (true, 64);
    ctl.feeder_seq = 7;
    ctl.live = Some(Feeder { seq: 7, child: Arc::new(Mutex::new(exited_child())), index: 1, source: Source::File, start_pos: 30.0, offset: BASE, started: Instant::now(), filler: false, expire: None });

    ctl.on_feeder_exit(7, Some(1), 0);

    assert!(!ctl.videos[1].on_disk && ctl.videos[1].disk_bytes == 0);
    assert!(!ctl.cache.join("b.mp4").exists(), "the broken file is still there");
    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "retry")));
}

#[test]
fn a_file_feeder_that_fails_after_frames_keeps_the_file_and_retries_from_it() {
    let mut ctl = test_ctl("crash-mid-file", &["a", "b"]);
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::write(ctl.cache.join("b.mp4"), [0u8; 64]).unwrap();
    (ctl.videos[1].on_disk, ctl.videos[1].disk_bytes) = (true, 64);
    ctl.feeder_seq = 7;
    ctl.live = Some(Feeder { seq: 7, child: Arc::new(Mutex::new(exited_child())), index: 1, source: Source::File, start_pos: 30.0, offset: BASE, started: Instant::now(), filler: false, expire: None });

    ctl.on_feeder_exit(7, Some(1), 500);

    assert!(ctl.videos[1].on_disk && ctl.videos[1].disk_bytes == 64, "a crash mid-file threw away the download");
    assert!(ctl.cache.join("b.mp4").exists());
    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "retry")));
}
