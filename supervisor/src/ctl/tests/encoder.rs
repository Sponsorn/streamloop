use super::*;
use crate::ctl::encoder::{encoder_log_line, encoder_stderr_line};

#[test]
fn an_encoder_restart_right_after_a_switch_to_a_shorter_list_targets_a_video_that_exists() {
    let mut ctl = test_ctl("short-list", &["a", "b"]);
    // the viewer is still on video 5 of the old, longer list
    ctl.seams.push(Seam { offset: BASE, index: 5, source: Source::File, start_pos: 12.0 });
    ctl.enc.child = Some(exited_child());

    ctl.encoder_down("test");

    let t = ctl.target.clone().expect("no target after the encoder went down");
    assert!(t.index < ctl.n(), "target {} on a list of {}", t.index, ctl.n());
}

#[test]
fn an_encoder_restart_keeps_a_pending_control_target() {
    let mut ctl = test_ctl("keep-control", &["a", "b", "c"]);
    ctl.seams.push(Seam { offset: BASE, index: 0, source: Source::File, start_pos: 12.0 });
    ctl.set_target(2, 0.0, "control", false);
    ctl.enc.child = Some(exited_child());

    ctl.encoder_down("test");

    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((2, "control")));
}

/// The encoder went down for the 5th time in a row, so the restart waits out the 60 s step.
fn ingest_ctl(name: &str) -> TestCtl {
    let mut ctl = test_ctl(name, &["a", "b"]);
    ctl.seams.push(Seam { offset: BASE, index: 0, source: Source::File, start_pos: 3.0 });
    (ctl.enc.child, ctl.enc.failures) = (Some(exited_child()), 4);
    ctl.encoder_down("test");
    ctl
}

fn restart_in_s(ctl: &Ctl) -> u64 {
    ctl.enc.restart_at.expect("no restart scheduled").saturating_duration_since(Instant::now()).as_secs()
}

#[test]
fn an_ingest_seen_down_that_answers_again_restarts_the_encoder_at_once() {
    // Arrange
    let mut ctl = ingest_ctl("ingest-back");
    let outage = ctl.enc.outage;
    assert!(restart_in_s(&ctl) > 50, "the test needs the 60 s step");

    // Act
    ctl.handle(Msg::Ingest { outage, up: false });
    ctl.handle(Msg::Ingest { outage, up: true });

    // Assert
    assert_eq!(restart_in_s(&ctl), 0, "the restart still waits out the backoff");
    assert!(ctl.enc.ingest_back);
}

#[test]
fn an_ingest_that_never_went_down_leaves_the_backoff_alone() {
    let mut ctl = ingest_ctl("ingest-always-up");
    let outage = ctl.enc.outage;

    ctl.handle(Msg::Ingest { outage, up: true });

    assert!(restart_in_s(&ctl) > 50, "an encoder that failed with the ingest up restarted early");
}

#[test]
fn a_probe_from_an_earlier_outage_does_not_count_toward_this_one() {
    let mut ctl = ingest_ctl("ingest-stale");
    let outage = ctl.enc.outage;

    ctl.handle(Msg::Ingest { outage: outage - 1, up: false });
    ctl.handle(Msg::Ingest { outage, up: true });

    assert!(restart_in_s(&ctl) > 50, "a down from an earlier outage cut this backoff short");
}

#[test]
fn the_ingest_is_probed_off_the_control_loop_one_probe_at_a_time_every_2_s() {
    // Arrange: nothing listens on the discard port, so the probe answers down
    let mut ctl = ingest_ctl("ingest-probe");
    ctl.settings.ingest_url = "rtmp://127.0.0.1:9/live".into();
    let (tx, rx) = channel();
    ctl.tx = tx;

    // Act
    let started = Instant::now();
    ctl.ingest_work();
    ctl.ingest_work();
    let spawn_s = started.elapsed().as_secs_f64();
    let first = rx.recv_timeout(Duration::from_secs(5)).expect("no probe result");
    let second_in_flight = rx.recv_timeout(Duration::from_millis(300)).is_ok();
    ctl.handle(first);
    ctl.ingest_work();
    let probed_again_at_once = rx.recv_timeout(Duration::from_millis(300)).is_ok();

    // Assert
    assert!(spawn_s < 0.1, "the probe ran on the control loop ({spawn_s:.2} s)");
    assert!(!second_in_flight, "two probes were in flight");
    assert!(!probed_again_at_once, "the next probe did not wait");
    assert!(ctl.enc.ingest_was_down && !ctl.enc.probing);
}

/// Video 1 on air from timeline 0 at position 0; the stretch began at 5 s, the encoder is at `media`.
fn watchdog_ctl(name: &str, freeze: bool, media: f64) -> TestCtl {
    let mut ctl = test_ctl(name, &["a", "b", "c"]);
    ctl.seams.push(Seam { offset: BASE, index: 1, source: Source::File, start_pos: 0.0 });
    ctl.enc.media = media;
    if freeze { ctl.watch.freeze = Some((5.0, false)) } else { ctl.watch.silence = Some((5.0, false)) }
    ctl
}

/// The retry's feeder went on air where the queue ends: its seam is pushed as `start_feeder` would.
fn retry_aired(ctl: &mut Ctl) -> f64 {
    let t = ctl.target.take().expect("no retry target");
    let offset = ctl.queue_end();
    ctl.seams.push(Seam { offset, index: t.index, source: Source::File, start_pos: t.pos });
    secs(offset - BASE)
}

#[test]
fn a_silence_is_reported_as_content_and_never_cuts_the_stream() {
    let mut ctl = watchdog_ctl("wd-silence", false, 40.0);
    ctl.shared.q.lock().unwrap().written_pts = Some(BASE + ticks(50.0));

    ctl.watchdog_work();

    assert_eq!((ctl.watch.last["outcome"].as_str(), ctl.watch.last["verdict"].as_str()), (Some("content"), Some("silence")), "{}", ctl.watch.last);
    assert_eq!(events(&ctl).last(), Some(&("info".into(), "watchdog-silence".into())));
    assert!(ctl.target.is_none(), "a silence changed the target");
    assert!(!ctl.videos[1].skipped);
}

#[test]
fn a_freeze_still_there_after_its_retries_is_skipped() {
    let mut ctl = watchdog_ctl("wd-freeze", true, 30.0);
    ctl.shared.q.lock().unwrap().written_pts = Some(BASE + ticks(40.0));
    let mut outcomes = vec![];

    for _ in 0..3 {
        ctl.watchdog_work();
        outcomes.push(ctl.watch.last["outcome"].as_str().unwrap_or("").to_string());
        if ctl.videos[1].skipped {
            break;
        }
        let aired = retry_aired(&mut ctl);
        ctl.enc.media = aired + 5.0 + 20.0 + 1.0;
        ctl.shared.q.lock().unwrap().written_pts = Some(BASE + ticks(ctl.enc.media + 2.0));
    }

    assert_eq!(outcomes, ["retry", "retry", "skip"]);
    assert!(ctl.videos[1].skipped);
    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((2, "skip")));
}

/// The tree-kill run of 2026-10-25: 21 s of slate came out frozen, then the video's bt709 tags
/// rebuilt the filter graph, which resets freezedetect, so no freeze_end ever came.
#[test]
fn a_slate_freeze_cut_off_by_a_filter_graph_rebuild_does_not_carry_into_the_video() {
    let mut ctl = test_ctl("wd-rebuild", &["a", "b"]);
    ctl.seams.push(Seam { offset: BASE, index: 0, source: Source::Slate, start_pos: 0.0 });
    ctl.seams.push(Seam { offset: BASE + ticks(21.0), index: 0, source: Source::Url, start_pos: 0.0 });
    ctl.enc.child = Some(exited_child());
    let generation = ctl.shared.q.lock().unwrap().generation;
    let feed = |ctl: &mut Ctl, line: &str| {
        let (tx, rx) = channel();
        encoder_stderr_line(&ctl.logs, &tx, generation, line, &mut None, &mut String::new());
        rx.try_iter().for_each(|m| ctl.handle(m));
    };
    let play = |ctl: &mut Ctl, from: f64, to: f64| {
        let mut m = from;
        while m < to && ctl.target.is_none() {
            ctl.enc.media = m;
            ctl.shared.q.lock().unwrap().written_pts = Some(BASE + ticks(m + 2.0));
            ctl.watchdog_work();
            m += 0.5;
        }
    };

    feed(&mut ctl, "[freezedetect @ 00000208bbfa5440] lavfi.freezedetect.freeze_start: 0.0100222");
    feed(&mut ctl, "[vf#0:0 @ 00000208bbfbe440] Reconfiguring filter graph because video parameters changed to yuv420p(tv, bt709), 1920x1080");
    play(&mut ctl, 20.0, 65.0);

    assert!(ctl.target.is_none(), "moving video judged frozen: {}", ctl.watch.last);
    assert!(!events(&ctl).iter().any(|(_, k)| k == "watchdog-freeze"), "{:?}", events(&ctl));

    // A real freeze after the rebuild is still caught once it has lasted d. The line is from the
    // offline run: slate, then this video, frozen from 45 s by the freeze-video feeder filter.
    feed(&mut ctl, "[freezedetect @ 0000018d23ae6c00] lavfi.freezedetect.freeze_start: 45.010022");
    play(&mut ctl, 65.0, 90.0);
    assert_eq!(ctl.enc.media, 65.5);
    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((0, "retry")), "{}", ctl.watch.last);
    assert_eq!(ctl.watch.last["verdict"].as_str(), Some("freeze"));
}

fn only_log(dir: &std::path::Path, prefix: &str) -> String {
    let hits: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(prefix) && n.ends_with(".log")).collect();
    assert_eq!(hits.len(), 1, "{hits:?}");
    hits[0].clone()
}

#[test]
fn encoder_log_keeps_the_stream_key_out() {
    let dir = std::env::temp_dir().join(format!("sl-redact-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let settings = Settings { ingest_url: "rtmp://live.twitch.tv/app".into(), stream_key: "live_987654_SeCrEt".into(), ..Settings::default() };
    let logs = Logs::new(dir.clone(), &settings.stream_key);
    let line = format!("[flv @ 000001] {}: I/O error", config::target_url(&settings));

    encoder_log_line(&logs, 3, &line);

    let written = std::fs::read_to_string(dir.join(only_log(&dir, "encoder-"))).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(written.contains("rtmp://live.twitch.tv/app/***: I/O error"), "{written}");
    assert!(!written.contains("SeCrEt"), "{written}");
}

#[test]
fn info_level_encoder_lines_are_logged_redacted_and_detector_lines_reach_the_loop() {
    let dir = std::env::temp_dir().join(format!("sl-redact-info-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let settings = Settings { ingest_url: "rtmp://live.twitch.tv/app".into(), stream_key: "live_987654_SeCrEt".into(), ..Settings::default() };
    let logs = Logs::new(dir.clone(), &settings.stream_key);
    let (tx, rx) = channel();
    let (mut out_us, mut speed) = (None, String::new());
    let lines = [
        format!("Output #0, flv, to '{}':", config::target_url(&settings)),
        "[freezedetect @ 0000029387615f40] lavfi.freezedetect.freeze_start: 12.5".to_string(),
        "out_time_us=2000000".to_string(),
        "progress=continue".to_string(),
    ];

    for l in &lines {
        encoder_stderr_line(&logs, &tx, 4, l, &mut out_us, &mut speed);
    }

    let written = std::fs::read_to_string(dir.join(only_log(&dir, "encoder-"))).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(written.contains("Output #0, flv, to 'rtmp://live.twitch.tv/app/***':"), "{written}");
    assert!(!written.contains("SeCrEt"), "{written}");
    assert!(written.contains("freeze_start: 12.5"));
    assert!(!written.contains("out_time_us"), "progress keys stay out of the log");
    let msgs: Vec<Msg> = rx.try_iter().collect();
    assert!(matches!(msgs[0], Msg::Detect { generation: 4, d: Detect::FreezeStart(t) } if t == 12.5));
    assert!(matches!(msgs[1], Msg::EncProgress { generation: 4, media, .. } if media == 2.0));
}
