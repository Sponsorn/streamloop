use super::*;
use crate::*;

/// A `Ctl` whose temp folder is removed when this drops.
struct TestCtl {
    ctl: Ctl,
    _dir: tempfile::TempDir,
}

impl std::ops::Deref for TestCtl {
    type Target = Ctl;
    fn deref(&self) -> &Ctl {
        &self.ctl
    }
}

impl std::ops::DerefMut for TestCtl {
    fn deref_mut(&mut self) -> &mut Ctl {
        &mut self.ctl
    }
}

/// A control loop over `ids` with no encoder, feeder or yt-dlp behind it; logs go to a temp folder.
fn test_ctl(name: &str, ids: &[&str]) -> TestCtl {
    let tmp = tempfile::Builder::new().prefix(&format!("sl-ctl-{name}-")).tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    std::fs::create_dir_all(dir.join("logs")).unwrap();
    let d = dir.to_string_lossy().into_owned();
    let args = parse_args(&["--root".into(), d.clone(), "--data".into(), d]).unwrap();
    let logs = Logs::new(dir.join("logs"), "");
    let yt = Arc::new(Ytdlp::new(&args.paths, "web", None, args.token_port));
    let shared = Arc::new(Shared { q: Mutex::new(Queue::new(1 << 20)), cv: Condvar::new() });
    let token = Arc::new(Mutex::new(TokenState { state: "down", restarts: 0, kill: false, stop: false, server: None }));
    let (tx, _) = channel();
    let (jobs, _) = channel();
    let mut ctl = Ctl::new(args, Settings::default(), logs, tx, shared, yt, dir.join("cache"), jobs, token, Arc::default());
    ctl.playlist_wanted = false;
    ctl.videos = ids.iter().map(|id| Video { entry: Entry { id: id.to_string(), title: id.to_string(), duration: Some(100.0) }, bytes: None, looked_up: false, on_disk: false, disk_bytes: 0, dl_attempts: 0, dl_failed: false, dl_retry_at: None, dl_counted: false, hd_missing: false, below_720p: false, skipped: false, retries: 0 }).collect();
    TestCtl { ctl, _dir: tmp }
}

#[test]
fn a_test_ctl_folder_is_removed_when_its_test_ends() {
    let root = {
        let ctl = test_ctl("ends", &["a"]);
        assert!(ctl.logs.dir.is_dir());
        ctl.args.paths.root.clone()
    };

    assert!(!root.exists(), "{} was left behind", root.display());
}

/// Keeping the previous video's URL fresh asked YouTube every 10 minutes for the whole of a
/// long video and tripped the bot check on the box; a "prev" now resolves when pressed.
#[test]
fn the_cache_never_resolves_the_previous_video_ahead_of_a_prev() {
    let mut ctl = test_ctl("no-prev-resolve", &["a", "b", "c"]);
    let prev = (ctl.view().0 + 2) % 3;

    ctl.cache_work();

    assert!(!ctl.resolving.contains(&(prev, false)), "resolved the previous video ahead of time");
}

#[test]
fn an_unavailable_video_is_skipped_at_once_without_opening_the_breaker() {
    let mut ctl = test_ctl("unavailable", &["a", "b", "c"]);
    ctl.set_target(0, 0.0, "coldstart", false);
    let reason = "ERROR: [youtube] a: Private video. Sign in if you've been granted access to this video";

    ctl.on_resolved(0, "a", Purpose::Play, Err(reason.into()));

    assert_eq!((ctl.breaker.open, ctl.breaker.failures), (false, 0), "a private video counted toward the breaker");
    assert!(ctl.videos[0].skipped);
    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((1, "skip")), "the next video is not up");
}

#[test]
fn a_bot_check_on_a_play_resolve_still_opens_the_breaker_and_skips_nothing() {
    let mut ctl = test_ctl("botcheck", &["a", "b"]);
    ctl.set_target(0, 0.0, "coldstart", false);

    ctl.on_resolved(0, "a", Purpose::Play, Err("ERROR: [youtube] a: Sign in to confirm you're not a bot".into()));

    assert!(ctl.breaker.open);
    assert!(!ctl.videos[0].skipped);
    assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(0), "the target waits for the breaker");
}

#[test]
fn an_unavailable_video_that_is_not_the_target_is_skipped_so_it_is_not_resolved_again() {
    let mut ctl = test_ctl("unavailable-prev", &["a", "b", "c"]);
    ctl.set_target(1, 0.0, "coldstart", false);

    ctl.on_resolved(0, "a", Purpose::Play, Err("ERROR: [youtube] a: Video unavailable. This video has been removed by the uploader".into()));

    assert!(ctl.videos[0].skipped);
    assert_eq!(ctl.breaker.failures, 0);
    assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(1));
}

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

fn exited_child() -> Child {
    procs::command("cmd").args(["/c", "exit 1"]).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap()
}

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

/// A control loop playing PLa whose config.json now names `next`; the fetch of `next` has not landed.
fn reload_ctl(name: &str, next: &str) -> TestCtl {
    let mut ctl = test_ctl(name, &["a", "b"]);
    (ctl.playlist, ctl.settings.playlist_id) = ("PLa".into(), "PLa".into());
    std::fs::create_dir_all(ctl.args.config.parent().unwrap()).unwrap();
    std::fs::write(&ctl.args.config, json!({"playlists": [{"id": next}], "supervisor": {}}).to_string()).unwrap();
    ctl
}

fn entries(ids: &[&str]) -> Result<Vec<Entry>, String> {
    Ok(ids.iter().map(|id| Entry { id: id.to_string(), title: id.to_string(), duration: Some(100.0) }).collect())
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

/// Sends a control through the loop's message handler, as the HTTP API does.
fn send_control(ctl: &mut Ctl, cmd: &str, index: Option<i64>, id: Option<&str>) -> Result<Value, String> {
    let (reply, rx) = channel();
    ctl.handle(Msg::Control { cmd: cmd.into(), index, id: id.map(String::from), reason: None, reply });
    rx.recv().unwrap()
}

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
fn an_encoder_restart_keeps_a_pending_control_target() {
    let mut ctl = test_ctl("keep-control", &["a", "b", "c"]);
    ctl.seams.push(Seam { offset: BASE, index: 0, source: Source::File, start_pos: 12.0 });
    ctl.set_target(2, 0.0, "control", false);
    ctl.enc.child = Some(exited_child());

    ctl.encoder_down("test");

    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.reason)), Some((2, "control")));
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

/// (level, kind) of every event the test control loop logged.
fn events(ctl: &Ctl) -> Vec<(String, String)> {
    let file = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-"));
    file.map_or(String::new(), |f| std::fs::read_to_string(f.path()).unwrap()).lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).map(|v| (v["level"].as_str().unwrap().to_string(), v["kind"].as_str().unwrap().to_string())).collect()
}

#[test]
fn a_failed_download_is_an_event_and_three_in_a_row_are_critical() {
    let mut ctl = test_ctl("dl-failed", &["a", "b", "c", "d"]);
    let fail = |ctl: &mut Ctl, index: usize, id: &str| {
        for _ in 0..2 {
            ctl.handle(Msg::Downloaded { index, id: id.into(), ok: false, cancelled: false, bytes: 0, ms: 10, reason: "ERROR: Postprocessing: ffmpeg not found".into(), client: String::new(), used_token: false, format: String::new(), info: None });
        }
    };

    fail(&mut ctl, 0, "a");
    fail(&mut ctl, 1, "b");
    fail(&mut ctl, 2, "c");
    fail(&mut ctl, 3, "d");

    let ev = events(&ctl);
    let count = |level: &str, kind: &str| ev.iter().filter(|(l, k)| l == level && k == kind).count();
    assert_eq!(count("warn", "download-failed"), 4, "{ev:?}");
    assert_eq!(count("critical", "downloads-failing"), 1, "{ev:?}");
}

/// On the box a video refused with a 403 was cleared as "outside the window" and downloaded again every 35 s.
#[test]
fn a_failed_download_stays_failed_while_it_is_still_ahead_of_the_viewer() {
    let (mut ctl, ahead) = forbidden_ctl("dl-failed-stays");

    fail_round(&mut ctl, ahead);
    ctl.cache_work();

    assert!(ctl.videos[ahead].dl_failed, "a failed video still ahead of the viewer is asked for again");
    assert_ne!(ctl.downloading.as_ref().map(|d| d.0), Some(ahead));
    // 100 s until it airs: a quarter of that is under the 2 min floor.
    let wait = ctl.videos[ahead].dl_retry_at.unwrap() - Instant::now();
    assert!((118..=120).contains(&wait.as_secs()), "{wait:?}");

    ctl.videos[ahead].dl_retry_at = Some(Instant::now() - Duration::from_secs(1));
    ctl.dl_after = Instant::now() - Duration::from_secs(1);
    ctl.cache_work();

    assert_eq!(ctl.downloading.as_ref().map(|d| d.0), Some(ahead), "the scheduled retry never came");
    assert_eq!(ctl.videos[ahead].dl_attempts, 0, "a new round starts with the full client list");
}

/// On the box a size lookup that failed in an outage was never retried, and the cache sat empty while the video aired.
#[test]
fn a_failed_size_lookup_is_asked_for_again_when_its_retry_time_comes() {
    let (mut ctl, ahead) = forbidden_ctl("size-failed");
    ctl.videos[ahead].bytes = None;
    let reason = "ERROR: [youtube] b: Requested format is not available. Use --list-formats for a list of available formats";

    let after = (ahead + 1) % 4;

    let id = ctl.id(ahead);
    ctl.handle(Msg::Resolved { index: ahead, id, purpose: Purpose::Size, result: Err(reason.into()) });
    ctl.cache_work();

    assert!(!ctl.sizing, "a failed size lookup was asked for again at once");
    assert_eq!(ctl.downloading.as_ref().map(|d| d.0), Some(after), "the look-ahead goes on past the failed video");
    let wait = ctl.videos[ahead].dl_retry_at.expect("a failed size lookup has no retry time") - Instant::now();
    assert!((118..=120).contains(&wait.as_secs()), "{wait:?}");

    ctl.videos[ahead].dl_retry_at = Some(Instant::now() - Duration::from_secs(1));
    ctl.cache_work();
    assert!(ctl.downloading.as_ref().is_some_and(|d| d.2.load(Ordering::Relaxed)), "the download past it was not cancelled");
    let id = ctl.id(after);
    ctl.handle(Msg::Downloaded { index: after, id, ok: false, cancelled: true, bytes: 0, ms: 10, reason: String::new(), client: "mweb".into(), used_token: false, format: String::new(), info: None });
    ctl.last_resolve = None;
    ctl.cache_work();

    assert!(ctl.sizing, "the scheduled size lookup never came");
}

#[test]
fn a_video_whose_size_lookup_gives_no_size_is_downloaded_without_asking_again() {
    let (mut ctl, ahead) = forbidden_ctl("size-none");
    ctl.videos[ahead].bytes = None;
    let r = Resolved { video: "v".into(), audio: "a".into(), headers: String::new(), duration: Some(100.0), bytes: None, expire: None, available_at: None };

    let id = ctl.id(ahead);
    ctl.handle(Msg::Resolved { index: ahead, id, purpose: Purpose::Size, result: Ok(r) });
    ctl.last_resolve = None;
    ctl.cache_work();

    assert!(!ctl.sizing, "a size lookup that gave no size was asked again");
    assert_eq!(ctl.downloading.as_ref().map(|d| d.0), Some(ahead));
}

#[test]
fn a_round_tries_each_client_and_one_video_counts_once_toward_the_critical() {
    let (mut ctl, ahead) = forbidden_ctl("dl-failed-once");

    for _ in 0..3 {
        fail_round(&mut ctl, ahead);
    }

    let ev = events(&ctl);
    assert_eq!(ev.iter().filter(|(_, k)| k == "download-failed").count(), 3, "{ev:?}");
    assert!(!ev.iter().any(|(_, k)| k == "downloads-failing"), "one video tripped the critical: {ev:?}");
    assert_eq!(ctl.dl_fail_streak, 1);
    // Rounds 1 and 2 each had an mweb try refused with a token: cleared once, then counting again.
    assert!(ctl.token_cleared_at.is_some(), "two token refusals did not clear the token server's caches");
    assert_eq!(ctl.token_refusals, 1, "round 3's refusal counts toward the next clear");
    let csv = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("downloads-")).unwrap();
    let clients: Vec<String> = std::fs::read_to_string(csv.path()).unwrap().lines().map(|l| l.split(',').nth(7).unwrap().to_string()).collect();
    assert_eq!(clients[..2], ["mweb", "web_embedded"], "each row names the client it tried");
}

/// One round in which each client answers but offers nothing from 720p up.
fn no_hd_round(ctl: &mut Ctl, index: usize) {
    for client in ["mweb", "web_embedded"] {
        ctl.handle(Msg::Downloaded { index, id: ctl.id(index), ok: false, cancelled: false, bytes: 0, ms: 10, reason: "ERROR: [youtube] b: Requested format is not available. Use --list-formats for a list of available formats".into(), client: client.into(), used_token: false, format: String::new(), info: None });
    }
}

/// On the box every download came down at 360p for two days: mweb offered only that, and it "succeeded".
#[test]
fn a_round_with_nothing_from_720p_up_is_followed_by_one_that_takes_the_best_there_is() {
    // Arrange
    let (mut ctl, ahead) = forbidden_ctl("no-hd");

    // Act
    no_hd_round(&mut ctl, ahead);
    ctl.dl_after = Instant::now() - Duration::from_secs(1);
    ctl.cache_work();

    // Assert
    let v = &ctl.videos[ahead];
    assert!(!v.dl_failed, "the video waits for a retry instead of taking what there is");
    assert!(v.below_720p, "the next round still asks for 720p or more");
    assert_eq!(ctl.downloading.as_ref().map(|d| d.0), Some(ahead), "the next round does not start at once");
    assert!(!events(&ctl).iter().any(|(_, k)| k == "download-failed"), "{:?}", events(&ctl));
}

#[test]
fn a_download_below_720p_is_a_warning_and_the_next_round_asks_for_720p_again() {
    // Arrange
    let (mut ctl, ahead) = forbidden_ctl("low-done");
    no_hd_round(&mut ctl, ahead);

    // Act
    let id = ctl.id(ahead);
    ctl.handle(Msg::Downloaded { index: ahead, id, ok: true, cancelled: false, bytes: 1_000, ms: 10, reason: String::new(), client: "mweb".into(), used_token: false, format: String::new(), info: None });

    // Assert
    assert!(events(&ctl).contains(&("warn".into(), "download-low-quality".into())), "{:?}", events(&ctl));
    assert!(!ctl.videos[ahead].below_720p, "a later download of this video takes below 720p without asking for more first");
}

#[test]
fn a_round_that_fails_from_720p_up_and_below_waits_for_its_retry() {
    // Arrange
    let (mut ctl, ahead) = forbidden_ctl("low-fails");
    no_hd_round(&mut ctl, ahead);

    // Act
    fail_round(&mut ctl, ahead);

    // Assert
    let v = &ctl.videos[ahead];
    assert!(v.dl_failed && v.dl_retry_at.is_some());
    assert!(!v.below_720p, "the retry would not ask for 720p first");
    assert_eq!(events(&ctl).iter().filter(|(_, k)| k == "download-failed").count(), 1);
}

#[test]
fn a_refused_download_does_not_lower_the_quality() {
    // Arrange
    let (mut ctl, ahead) = forbidden_ctl("refused-hd");

    // Act
    fail_round(&mut ctl, ahead);

    // Assert
    assert!(ctl.videos[ahead].dl_failed);
    assert!(!ctl.videos[ahead].below_720p);
}

/// Four 100 s videos, sizes known, the one on air on disk, both clients configured; returns the video after it.
fn forbidden_ctl(name: &str) -> (TestCtl, usize) {
    let mut ctl = test_ctl(name, &["a", "b", "c", "d"]);
    ctl.settings.cache_budget_mb = 50;
    ctl.settings.player_client = "mweb,web_embedded".into();
    for v in &mut ctl.videos {
        v.bytes = Some(1_000);
    }
    let view = ctl.view().0;
    (ctl.videos[view].on_disk, ctl.videos[view].disk_bytes) = (true, 1_000);
    (ctl, (view + 1) % 4)
}

/// One round: mweb, then web_embedded, each refused.
fn fail_round(ctl: &mut Ctl, index: usize) {
    for client in ["mweb", "web_embedded"] {
        assert!(ctl.videos[index].dl_attempts < 2);
        ctl.handle(Msg::Downloaded { index, id: ctl.id(index), ok: false, cancelled: false, bytes: 0, ms: 10, reason: "ERROR: unable to download video data: HTTP Error 403: Forbidden".into(), client: client.into(), used_token: client == "mweb", format: String::new(), info: None });
    }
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

/// A process that stands in for a running encoder until the test kills it.
fn running_child() -> Child {
    procs::command("cmd").args(["/c", "ping -n 30 127.0.0.1 >nul"]).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap()
}

fn event_lines(ctl: &Ctl, kind: &str) -> Vec<Value> {
    let file = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-"));
    let text = file.map_or(String::new(), |f| std::fs::read_to_string(f.path()).unwrap());
    text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|v| v["kind"] == kind).collect()
}

#[test]
fn a_resume_with_the_video_on_disk_feeds_the_file_and_asks_youtube_nothing() {
    let mut ctl = test_ctl("resume-on-disk", &[]);
    ctl.playlist_wanted = true;
    ctl.settings.playlist_id = "PLa".into();
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::write(ctl.cache.join("b.mp4"), [0u8; 10]).unwrap();
    ctl.kept = adopt_cache(&ctl.cache);
    std::fs::write(ctl.state_file(), json!({"index": 1, "id": "b", "position": 50.5}).to_string()).unwrap();
    ctl.enc.child = Some(running_child());

    ctl.on_playlist("PLa".into(), entries(&["a", "b", "c"]));
    ctl.playlist_wanted = false;
    ctl.tick();

    let _ = ctl.enc.child.take().map(|mut c| c.kill());
    assert!(ctl.videos[1].on_disk && ctl.videos[1].disk_bytes == 10);
    assert!(ctl.resolving.is_empty(), "a resolve was requested: {:?}", ctl.resolving);
    // test_ctl has no ffmpeg: the attempt shows up as a failed spawn of a file feeder at the resume point
    let spawn = event_lines(&ctl, "feeder-spawn-failed");
    assert_eq!((spawn[0]["index"].as_u64(), spawn[0]["source"].as_str()), (Some(1), Some("file")), "{spawn:?}");
    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos)), Some((1, 50.5)));
}

#[test]
fn kept_bytes_count_toward_the_budget() {
    let mut ctl = test_ctl("kept-budget", &[]);
    ctl.settings.playlist_id = "PLa".into();
    ctl.settings.cache_budget_mb = 50;
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::File::create(ctl.cache.join("b.mp4")).unwrap().set_len(60 * 1_048_576).unwrap();
    ctl.kept = adopt_cache(&ctl.cache);

    ctl.on_playlist("PLa".into(), entries(&["a", "b", "c"]));
    ctl.videos[0].bytes = Some(1);

    assert_eq!((ctl.videos[1].disk_bytes, ctl.videos[1].bytes), (60 * 1_048_576, Some(60 * 1_048_576)));
    assert_eq!(ctl.window(), [0], "a 60 MB kept file fits a 50 MB budget");
}

#[test]
fn a_kept_file_for_a_video_not_in_the_playlist_is_deleted_at_load() {
    let mut ctl = test_ctl("kept-stray", &[]);
    ctl.settings.playlist_id = "PLa".into();
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::write(ctl.cache.join("gone.mp4"), [0u8; 4]).unwrap();
    ctl.kept = adopt_cache(&ctl.cache);

    ctl.on_playlist("PLa".into(), entries(&["a", "b"]));

    assert!(!ctl.cache.join("gone.mp4").exists());
    assert!(ctl.kept.is_empty());
}

fn save_playlist(ctl: &Ctl, id: &str, ids: &[&str]) {
    ctl.logs.write("playlist.json", &saved_playlist_json(id, &entries(ids).unwrap()));
}

#[test]
fn a_failed_first_fetch_falls_back_to_the_saved_list_of_the_same_playlist() {
    let mut ctl = test_ctl("from-saved", &[]);
    ctl.settings.playlist_id = "PLa".into();
    save_playlist(&ctl, "PLa", &["a", "b", "c"]);

    ctl.on_playlist("PLa".into(), Err("YouTube bot check: sign in to confirm you're not a bot".into()));

    assert_eq!(ctl.videos.iter().map(|v| v.entry.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
    assert_eq!(ctl.playlist, "PLa");
    assert!(ctl.playlist_wanted, "the fetch is not tried again");
    assert!(ctl.target.is_some(), "nothing to play from the saved list");
    assert_eq!(events(&ctl).iter().filter(|(_, k)| k == "playlist-from-saved").count(), 1, "{:?}", events(&ctl));
}

#[test]
fn a_saved_list_of_another_playlist_is_never_used() {
    let mut ctl = test_ctl("from-saved-other", &[]);
    ctl.settings.playlist_id = "PLa".into();
    save_playlist(&ctl, "PLb", &["x", "y"]);
    // the format before 3.0.2 has no playlist id at all
    let mut old = test_ctl("from-saved-old", &[]);
    old.settings.playlist_id = "PLa".into();
    old.logs.write("playlist.json", r#"[{"id":"x","title":"x","duration":1}]"#);

    ctl.on_playlist("PLa".into(), Err("bot check".into()));
    old.on_playlist("PLa".into(), Err("bot check".into()));

    for c in [&ctl, &old] {
        assert!(c.videos.is_empty() && c.target.is_none());
        assert!(c.playlist_wanted);
        assert!(!events(c).iter().any(|(_, k)| k == "playlist-from-saved"));
    }
}

#[test]
fn the_fetched_list_replaces_the_saved_one_without_cutting_what_plays() {
    let mut ctl = test_ctl("from-saved-back", &[]);
    ctl.settings.playlist_id = "PLa".into();
    save_playlist(&ctl, "PLa", &["a", "b"]);
    ctl.on_playlist("PLa".into(), Err("bot check".into()));
    ctl.playlist_wanted = false;
    let target = ctl.target.clone().map(|t| (t.index, t.pos, t.reason));

    ctl.on_playlist("PLa".into(), Ok(vec![Entry { id: "a".into(), title: "New title".into(), duration: Some(5.0) }, Entry { id: "b".into(), title: "b".into(), duration: None }]));

    assert_eq!(ctl.videos[0].entry.title, "New title");
    assert!(!ctl.playlist_wanted, "fetched again after it worked");
    assert_eq!(ctl.target.clone().map(|t| (t.index, t.pos, t.reason)), target, "the same list cut the stream");
    let saved = std::fs::read_to_string(ctl.logs.dir.join("playlist.json")).unwrap();
    assert!(saved.contains("New title") && saved.contains("PLa"), "{saved}");
}

#[test]
fn a_fetched_list_that_differs_from_the_saved_one_goes_on_with_the_same_video() {
    let mut ctl = test_ctl("from-saved-moved", &[]);
    ctl.settings.playlist_id = "PLa".into();
    save_playlist(&ctl, "PLa", &["a", "b"]);
    ctl.on_playlist("PLa".into(), Err("bot check".into()));
    ctl.seams.push(Seam { offset: BASE, index: 1, source: Source::File, start_pos: 40.0 });
    ctl.enc.media = 2.0;

    ctl.on_playlist("PLa".into(), entries(&["new", "a", "b"]));

    let t = ctl.target.clone().expect("no target");
    assert_eq!(ctl.id(t.index), "b");
    assert!((t.pos - 42.0).abs() < 0.1, "{}", t.pos);
}

#[test]
fn a_cookie_store_failure_never_counts_toward_the_breaker_and_is_critical_once() {
    let mut ctl = test_ctl("cookies", &["a", "b", "c"]);
    ctl.settings.cookies_from_browser = "firefox".into();
    ctl.set_target(0, 0.0, "coldstart", false);
    let reason = "ERROR: could not find firefox cookies database in 'C:\\nope'";

    for (i, id) in ["a", "b", "c"].iter().enumerate() {
        ctl.on_resolved(i, id, Purpose::Play, Err(reason.into()));
    }

    assert_eq!((ctl.breaker.open, ctl.breaker.failures), (false, 0));
    assert!(ctl.videos.iter().all(|v| !v.skipped && v.retries == 0), "a cookie failure moved the ladder");
    let ev = event_lines(&ctl, "cookies-unreadable");
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!((ev[0]["level"].as_str(), ev[0]["browser"].as_str()), (Some("critical"), Some("firefox")));
    assert!(ev[0]["reason"].as_str().unwrap().starts_with("could not find firefox cookies database"), "{}", ev[0]);
    assert!(ctl.youtube_slot().is_none(), "yt-dlp runs again at once with the same broken cookies");
    assert!(ctl.status()["youtube"]["cookieProblem"].as_str().unwrap().contains("firefox"), "{}", ctl.status());
}

#[test]
fn the_status_says_whether_a_bot_check_paused_youtube() {
    let mut failing = test_ctl("status-failing", &["a"]);
    let mut blocked = test_ctl("status-bot", &["a"]);

    for _ in 0..3 {
        failing.breaker_result(false, false, true, false, "ERROR: [youtube] a: Requested format is not available");
    }
    blocked.breaker_result(false, true, true, false, "bot check");

    assert_eq!(failing.status()["youtube"]["bot"], json!(false), "{}", failing.status());
    assert_eq!(blocked.status()["youtube"]["bot"], json!(true), "{}", blocked.status());
}

#[test]
fn a_probe_that_fails_on_cookies_frees_the_probe_and_keeps_the_level() {
    let mut ctl = test_ctl("cookies-probe", &["a"]);
    ctl.breaker_result(false, true, true, false, "bot check");
    ctl.breaker.probing = true;

    ctl.breaker_result(false, false, true, true, "ERROR: Could not copy Chrome cookie database. See  https://github.com/yt-dlp/yt-dlp/issues/7271  for more info");

    assert!(ctl.breaker.open && !ctl.breaker.probing);
    assert_eq!(ctl.breaker.level, 0);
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

#[test]
fn an_on_air_video_missing_from_the_fetched_list_goes_on_at_its_index_and_keeps_its_file() {
    let mut ctl = test_ctl("from-saved-gone", &[]);
    ctl.settings.playlist_id = "PLa".into();
    save_playlist(&ctl, "PLa", &["a", "b", "c", "d"]);
    ctl.on_playlist("PLa".into(), Err("bot check".into()));
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::write(ctl.cache.join("c.mp4"), [0u8; 8]).unwrap();
    (ctl.videos[2].on_disk, ctl.videos[2].disk_bytes) = (true, 8);
    ctl.seams.push(Seam { offset: BASE, index: 2, source: Source::File, start_pos: 40.0 });
    ctl.live = Some(Feeder { seq: 1, child: Arc::new(Mutex::new(running_child())), index: 2, source: Source::File, start_pos: 40.0, offset: BASE, started: Instant::now(), filler: false, expire: None });
    let file_in_use = ctl.cache.join("c.mp4").exists();

    ctl.on_playlist("PLa".into(), entries(&["a", "b", "x", "y", "z"]));

    assert!(file_in_use);
    assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(2), "went back to video 0");
    assert!(ctl.strays.iter().any(|s| s.path == ctl.cache.join("c.mp4")), "the on-air file was not left for the next pass");
}

#[test]
fn a_failed_first_fetch_with_a_saved_list_sends_no_playlist_failed_alert() {
    let mut ctl = test_ctl("from-saved-quiet", &[]);
    ctl.settings.playlist_id = "PLa".into();
    save_playlist(&ctl, "PLa", &["a", "b"]);

    ctl.on_playlist("PLa".into(), Err("bot check".into()));

    assert!(!events(&ctl).iter().any(|(_, k)| k == "playlist-failed"), "{:?}", events(&ctl));
}

#[test]
fn a_playlist_switch_ends_the_saved_list_mode() {
    let mut ctl = reload_ctl("from-saved-switch", "PLb");
    ctl.from_saved = true;

    ctl.reload(None, None, None).unwrap();
    ctl.on_playlist("PLb".into(), entries(&["p", "q"]));

    assert!(!ctl.from_saved);
}

fn write_config(ctl: &Ctl, ids: &[&str]) {
    std::fs::create_dir_all(ctl.args.config.parent().unwrap()).unwrap();
    let lists: Vec<Value> = ids.iter().map(|id| json!({"id": id})).collect();
    std::fs::write(&ctl.args.config, json!({"playlists": lists, "supervisor": {}}).to_string()).unwrap();
}

/// A control loop with `ids` configured and `first` loaded, nothing fed yet.
fn list_ctl(name: &str, ids: &[&str], first: &str, videos: &[&str]) -> TestCtl {
    let mut ctl = test_ctl(name, &[]);
    write_config(&ctl, ids);
    ctl.settings.playlist_id = first.into();
    ctl.settings.playlist_ids = ids.iter().map(|id| id.to_string()).collect();
    ctl.on_playlist(first.into(), entries(videos));
    ctl
}

/// PLa (a, b) loaded first, PLb (p, q, r) after it, config.json naming both.
fn ring_ctl(name: &str) -> TestCtl {
    let mut ctl = list_ctl(name, &["PLa", "PLb"], "PLa", &["a", "b"]);
    ctl.on_extra_list("PLb".into(), entries(&["p", "q", "r"]));
    ctl.target = None;
    ctl
}

fn on_air(ctl: &mut Ctl, index: usize, pos: f64) {
    ctl.seams.clear();
    ctl.seams.push(Seam { offset: BASE, index, source: Source::File, start_pos: pos });
}

fn ring(ctl: &Ctl) -> Vec<String> {
    ctl.videos.iter().map(|v| v.entry.id.clone()).collect()
}

fn event_kinds(ctl: &Ctl, kind: &str) -> Vec<Value> {
    let file = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-"));
    file.map_or(String::new(), |f| std::fs::read_to_string(f.path()).unwrap()).lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|v| v["kind"] == kind).collect()
}

/// Every condition `periodic` asks of a state write, so a test sees only the one it is about.
fn ready_to_save_state(ctl: &mut Ctl) {
    ctl.enc.child = Some(exited_child());
    ctl.target = None;
    ctl.step = "none";
    ctl.last_state = Instant::now() - Duration::from_secs(3);
}

/// The video at `index` has just played to its end.
fn finish_video(ctl: &mut Ctl, index: usize) {
    ctl.feeder_seq = 7;
    ctl.live = Some(Feeder { seq: 7, child: Arc::new(Mutex::new(exited_child())), index, source: Source::File, start_pos: 100.0, offset: BASE, started: Instant::now(), filler: false, expire: None });
    ctl.on_feeder_exit(7, Some(0), 3000);
}

#[test]
fn a_configured_list_joins_the_ring_after_the_loaded_one() {
    let ctl = ring_ctl("ring-joins");

    assert_eq!(ring(&ctl), ["a", "b", "p", "q", "r"]);
    assert_eq!(ctl.spans, [Span { id: "PLa".into(), start: 0, len: 2 }, Span { id: "PLb".into(), start: 2, len: 3 }]);
}

#[test]
fn a_list_that_played_to_its_end_goes_on_to_the_next_list() {
    let mut ctl = ring_ctl("ring-advance");

    finish_video(&mut ctl, 1);

    assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos, t.reason, t.gated)), Some(("p".to_string(), 0.0, "normal", true)));
}

#[test]
fn the_last_list_goes_on_to_the_first() {
    let mut ctl = ring_ctl("ring-wrap");

    finish_video(&mut ctl, 4);

    assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("a".to_string()));
}

#[test]
fn a_single_list_goes_back_to_its_first_video() {
    let mut ctl = list_ctl("ring-single", &["PLa"], "PLa", &["a", "b"]);
    ctl.target = None;

    finish_video(&mut ctl, 1);

    assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(0));
}

#[test]
fn the_look_ahead_reaches_into_the_next_list() {
    let mut ctl = ring_ctl("ring-window");
    ctl.settings.cache_budget_mb = 1000;
    ctl.videos.iter_mut().for_each(|v| v.bytes = Some(1_000_000));
    on_air(&mut ctl, 1, 50.0);

    assert!(ctl.window().contains(&2), "{:?}", ctl.window());
}

#[test]
fn status_counts_videos_within_the_list_on_air() {
    let mut ctl = ring_ctl("ring-status");
    on_air(&mut ctl, 3, 12.0);

    let s = ctl.status();

    assert_eq!(s["playing"]["id"], "q");
    assert_eq!(s["playing"]["index"], 1);
    assert_eq!(s["playing"]["playlistId"], "PLb");
    assert_eq!(s["playlistCount"], 3);
}

#[test]
fn status_has_no_list_before_one_loads() {
    let ctl = test_ctl("ring-status-empty", &[]);

    assert_eq!(ctl.status()["playing"]["playlistId"], Value::Null);
}

#[test]
fn a_jump_number_counts_within_the_list_on_air() {
    let mut ctl = ring_ctl("ring-jump");
    on_air(&mut ctl, 3, 12.0);

    send_control(&mut ctl, "jump", Some(2), None).unwrap();

    assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("r".to_string()));
}

#[test]
fn a_jump_number_past_the_end_of_the_list_is_refused() {
    let mut ctl = ring_ctl("ring-jump-past");
    on_air(&mut ctl, 0, 12.0);

    let r = send_control(&mut ctl, "jump", Some(2), None);

    assert_eq!(r.unwrap_err(), "index 2 out of range 0..1");
    assert_eq!(ctl.target.as_ref().map(|t| t.index), None);
}

#[test]
fn a_jump_by_id_prefers_the_list_on_air_when_a_video_is_in_two_lists() {
    let mut ctl = list_ctl("ring-jump-dup", &["PLa", "PLb"], "PLa", &["a", "same"]);
    ctl.on_extra_list("PLb".into(), entries(&["p", "same"]));
    ctl.target = None;
    on_air(&mut ctl, 2, 12.0);

    send_control(&mut ctl, "jump", Some(0), Some("same")).unwrap();

    assert_eq!(ctl.target.as_ref().map(|t| t.index), Some(3));
}

#[test]
fn next_on_the_last_video_of_a_list_goes_to_the_next_list() {
    let mut ctl = ring_ctl("ring-next");
    on_air(&mut ctl, 1, 12.0);

    send_control(&mut ctl, "next", None, None).unwrap();

    assert_eq!(ctl.target.as_ref().map(|t| ctl.id(t.index)), Some("p".to_string()));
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
fn a_rebuilt_ring_waits_for_the_seams_from_before_it_to_leave() {
    let mut ctl = ring_ctl("ring-settling");
    on_air(&mut ctl, 1, 42.0);
    ctl.last_view = Some(1);
    write_config(&ctl, &["PLa"]);

    ctl.reload(None, None, None).unwrap();

    assert_eq!(ctl.last_view, None);
    assert_eq!(ctl.ring_settled_at, ctl.queue_end());
}

#[test]
fn a_list_added_at_the_end_joins_without_touching_the_stream() {
    let mut ctl = ring_ctl("ring-added");
    on_air(&mut ctl, 1, 12.0);
    write_config(&ctl, &["PLa", "PLb", "PLc"]);

    ctl.reload(None, None, None).unwrap();
    ctl.on_extra_list("PLc".into(), entries(&["x"]));

    assert_eq!(ring(&ctl), ["a", "b", "p", "q", "r", "x"]);
    assert_eq!(ctl.control_seq, 0, "adding a list jumped");
}

#[test]
fn a_new_order_keeps_the_video_on_air_at_its_position() {
    let mut ctl = ring_ctl("ring-reorder");
    write_config(&ctl, &["PLa", "PLb", "PLc"]);
    ctl.reload(None, None, None).unwrap();
    ctl.on_extra_list("PLc".into(), entries(&["x"]));
    on_air(&mut ctl, 3, 42.0);
    write_config(&ctl, &["PLa", "PLc", "PLb"]);

    ctl.reload(None, None, None).unwrap();

    assert_eq!(ring(&ctl), ["a", "b", "x", "p", "q", "r"]);
    assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("q".to_string(), 42.0)));
}

#[test]
fn a_list_that_loads_late_takes_its_place_in_the_order() {
    let mut ctl = list_ctl("ring-late", &["PLa", "PLb", "PLc"], "PLa", &["a"]);
    ctl.on_extra_list("PLb".into(), Err("not now".into()));
    ctl.on_extra_list("PLc".into(), entries(&["x", "y"]));
    ctl.target = None;
    on_air(&mut ctl, 2, 42.0);

    ctl.on_extra_list("PLb".into(), entries(&["p"]));

    assert_eq!(ring(&ctl), ["a", "p", "x", "y"]);
    assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("y".to_string(), 42.0)));
}

#[test]
fn the_ring_started_on_a_later_list_keeps_who_follows_whom() {
    let mut ctl = list_ctl("ring-rotated", &["PLa", "PLb", "PLc"], "PLb", &["p"]);

    ctl.on_extra_list("PLc".into(), entries(&["x"]));
    ctl.on_extra_list("PLa".into(), entries(&["a"]));

    assert_eq!(ring(&ctl), ["p", "x", "a"]);
    assert_eq!(ctl.control_seq, 0, "lists joining in order moved no video");
}

#[test]
fn a_file_kept_for_a_later_list_waits_until_that_list_answers() {
    let mut ctl = test_ctl("ring-kept", &[]);
    write_config(&ctl, &["PLa", "PLb"]);
    ctl.settings.playlist_id = "PLa".into();
    ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
    std::fs::create_dir_all(&ctl.cache).unwrap();
    for f in ["p", "stray"] {
        std::fs::write(ctl.cache.join(format!("{f}.mp4")), [0u8; 8]).unwrap();
        ctl.kept.insert(f.to_string(), 8);
    }

    ctl.on_playlist("PLa".into(), entries(&["a"]));
    assert!(ctl.cache.join("p.mp4").exists(), "the later list's file went before that list answered");

    ctl.on_extra_list("PLb".into(), entries(&["p"]));
    assert!(ctl.videos[1].on_disk, "the later list did not claim its file");
    assert!(ctl.cache.join("p.mp4").exists());
    assert!(!ctl.cache.join("stray.mp4").exists(), "a file no list claims is still there");
}

#[test]
fn a_file_kept_for_a_list_that_cannot_load_goes_once_it_has_answered() {
    let mut ctl = test_ctl("ring-kept-failed", &[]);
    write_config(&ctl, &["PLa", "PLb"]);
    ctl.settings.playlist_id = "PLa".into();
    ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::write(ctl.cache.join("p.mp4"), [0u8; 8]).unwrap();
    ctl.kept.insert("p".to_string(), 8);
    ctl.on_playlist("PLa".into(), entries(&["a"]));

    ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));

    assert!(!ctl.cache.join("p.mp4").exists());
}

#[test]
fn a_list_that_fails_is_reported_once_and_tried_again_later() {
    let mut ctl = list_ctl("ring-failed", &["PLa", "PLb"], "PLa", &["a"]);

    ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
    ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));

    let failed = event_kinds(&ctl, "playlist-failed");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0]["level"], "warn");
    assert_eq!(failed[0]["playlistId"], "PLb");
    assert!(ctl.list_retry.get("PLb").is_some_and(|t| *t > Instant::now()), "no later try is planned");
    assert_eq!(ring(&ctl), ["a"]);
}

#[test]
fn a_list_that_fails_never_opens_the_breaker_on_its_own() {
    let mut ctl = list_ctl("ring-failed-breaker", &["PLa", "PLb"], "PLa", &["a"]);

    for _ in 0..5 {
        ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
    }

    assert!(!ctl.breaker.open);
}

#[test]
fn a_bot_check_on_a_list_opens_the_breaker() {
    let mut ctl = list_ctl("ring-failed-bot", &["PLa", "PLb"], "PLa", &["a"]);

    ctl.on_extra_list("PLb".into(), Err("Sign in to confirm you are not a bot".into()));

    assert!(ctl.breaker.open);
}

#[test]
fn a_list_that_loads_after_failing_is_reported_as_recovered() {
    let mut ctl = list_ctl("ring-recovered", &["PLa", "PLb"], "PLa", &["a"]);
    ctl.on_extra_list("PLb".into(), Err("not now".into()));

    ctl.on_extra_list("PLb".into(), entries(&["p"]));

    assert_eq!(event_kinds(&ctl, "playlist-recovered").len(), 1);
    assert!(ctl.list_retry.is_empty());
}

#[test]
fn a_list_taken_out_of_the_config_while_it_was_fetched_stays_out() {
    let mut ctl = ring_ctl("ring-removed-in-flight");

    ctl.on_extra_list("PLgone".into(), entries(&["z"]));

    assert_eq!(ring(&ctl), ["a", "b", "p", "q", "r"]);
}

/// PLa on air and PLb not in the ring yet.
fn fetch_ctl(name: &str) -> TestCtl {
    let mut ctl = list_ctl(name, &["PLa", "PLb"], "PLa", &["a"]);
    ctl.target = None;
    ctl.ever_played = true;
    ctl
}

#[test]
fn a_missing_list_is_fetched_once_a_video_is_on_air() {
    let mut ctl = fetch_ctl("ring-fetch");

    ctl.fetch_missing_list();

    assert!(ctl.list_fetching);
}

#[test]
fn a_missing_list_waits_while_a_video_waits_for_youtube() {
    let mut ctl = fetch_ctl("ring-fetch-target");
    ctl.set_target(0, 0.0, "coldstart", false);

    ctl.fetch_missing_list();

    assert!(!ctl.list_fetching);
}

#[test]
fn a_missing_list_is_not_asked_for_past_an_open_breaker() {
    let mut ctl = fetch_ctl("ring-fetch-breaker");
    ctl.breaker.open = true;
    ctl.breaker.retry_at = 0.0;

    ctl.fetch_missing_list();

    assert!(!ctl.list_fetching);
    assert!(!ctl.breaker.probing, "the list took the breaker's probe");
}

#[test]
fn a_failed_list_is_not_asked_for_before_its_time() {
    let mut ctl = fetch_ctl("ring-fetch-retry");
    ctl.list_retry.insert("PLb".into(), Instant::now() + Duration::from_secs(60));

    ctl.fetch_missing_list();

    assert!(!ctl.list_fetching);
}

#[test]
fn a_failed_list_does_not_hold_up_the_one_after_it() {
    let mut ctl = fetch_ctl("ring-fetch-next");
    ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into(), "PLc".into()];
    ctl.list_retry.insert("PLb".into(), Instant::now() + Duration::from_secs(60));

    ctl.fetch_missing_list();

    assert!(ctl.list_fetching);
}

#[test]
fn a_start_goes_back_to_the_list_in_state_json() {
    let mut ctl = test_ctl("ring-start", &[]);
    ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
    std::fs::write(ctl.state_file(), json!({"playlistId": "PLb", "id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

    assert_eq!(ctl.start_list(), Some("PLb".to_string()));
}

#[test]
fn a_start_with_a_list_no_longer_configured_takes_the_first() {
    let mut ctl = test_ctl("ring-start-gone", &[]);
    ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
    std::fs::write(ctl.state_file(), json!({"playlistId": "PLgone", "id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

    assert_eq!(ctl.start_list(), Some("PLa".to_string()));
}

#[test]
fn a_start_from_a_state_file_with_no_list_takes_the_first() {
    let mut ctl = test_ctl("ring-start-old", &[]);
    ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
    std::fs::write(ctl.state_file(), json!({"id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

    assert_eq!(ctl.start_list(), Some("PLa".to_string()));
}

#[test]
fn a_resume_in_the_later_list_goes_to_its_video_and_position() {
    let mut ctl = test_ctl("ring-resume", &[]);
    ctl.settings.playlist_id = "PLb".into();
    ctl.settings.playlist_ids = vec!["PLa".into(), "PLb".into()];
    std::fs::write(ctl.state_file(), json!({"playlistId": "PLb", "id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

    ctl.on_playlist("PLb".into(), entries(&["p", "q", "r"]));

    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "resume")));
}

#[test]
fn a_state_file_with_no_list_still_resumes_its_video() {
    let mut ctl = test_ctl("ring-resume-old", &[]);
    ctl.settings.playlist_id = "PLa".into();
    ctl.settings.playlist_ids = vec!["PLa".into()];
    std::fs::write(ctl.state_file(), json!({"id": "b", "index": 1, "position": 30.0}).to_string()).unwrap();

    ctl.on_playlist("PLa".into(), entries(&["a", "b", "c"]));

    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((1, 30.0, "resume")));
}

#[test]
fn a_state_file_from_another_list_does_not_place_the_start() {
    let mut ctl = test_ctl("ring-resume-other", &[]);
    ctl.settings.playlist_id = "PLa".into();
    ctl.settings.playlist_ids = vec!["PLa".into()];
    std::fs::write(ctl.state_file(), json!({"playlistId": "PLgone", "id": "q", "index": 1, "position": 30.0}).to_string()).unwrap();

    ctl.on_playlist("PLa".into(), entries(&["a", "b", "c"]));

    assert_eq!(ctl.target.as_ref().map(|t| (t.index, t.pos, t.reason)), Some((0, 0.0, "coldstart")));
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

#[test]
fn a_list_ending_is_logged_once_and_names_the_next_one() {
    let mut ctl = ring_ctl("ring-event");
    on_air(&mut ctl, 1, 90.0);
    ctl.periodic();

    on_air(&mut ctl, 2, 0.0);
    ctl.periodic();
    ctl.periodic();

    let advances = event_kinds(&ctl, "playlist-advance");
    assert_eq!(advances.len(), 1, "{advances:?}");
    assert_eq!((advances[0]["from"].as_str(), advances[0]["to"].as_str(), advances[0]["count"].as_u64(), advances[0]["finished"].as_bool()), (Some("PLa"), Some("PLb"), Some(3), Some(true)));
}

#[test]
fn a_jump_to_another_list_is_logged_as_not_finished() {
    let mut ctl = ring_ctl("ring-event-jump");
    on_air(&mut ctl, 0, 90.0);
    ctl.periodic();

    on_air(&mut ctl, 3, 0.0);
    ctl.periodic();

    assert_eq!(event_kinds(&ctl, "playlist-advance")[0]["finished"], false);
}

#[test]
fn a_single_list_going_round_is_logged() {
    let mut ctl = list_ctl("ring-event-restart", &["PLa"], "PLa", &["a", "b"]);
    ctl.target = None;
    on_air(&mut ctl, 1, 90.0);
    ctl.periodic();

    on_air(&mut ctl, 0, 0.0);
    ctl.periodic();

    let restarts = event_kinds(&ctl, "playlist-restart");
    assert_eq!(restarts.len(), 1, "{restarts:?}");
    assert_eq!((restarts[0]["playlistId"].as_str(), restarts[0]["count"].as_u64()), (Some("PLa"), Some(2)));
}

#[test]
fn the_slate_between_two_videos_does_not_hide_a_list_ending() {
    let mut ctl = ring_ctl("ring-event-slate");
    on_air(&mut ctl, 1, 90.0);
    ctl.periodic();

    ctl.seams.clear();
    ctl.seams.push(Seam { offset: BASE, index: 2, source: Source::Slate, start_pos: 0.0 });
    ctl.periodic();
    on_air(&mut ctl, 2, 0.0);
    ctl.periodic();

    assert_eq!(event_kinds(&ctl, "playlist-advance").len(), 1);
}

#[test]
fn nothing_is_logged_for_a_view_still_on_seams_from_before_a_rebuilt_ring() {
    let mut ctl = ring_ctl("ring-event-settling");
    on_air(&mut ctl, 1, 90.0);
    ctl.periodic();
    ctl.ring_settled_at = BASE + ticks(5.0);

    on_air(&mut ctl, 3, 90.0);
    ctl.periodic();

    assert!(event_kinds(&ctl, "playlist-advance").is_empty());
}

#[test]
fn the_saved_list_follows_the_list_on_air() {
    let mut ctl = ring_ctl("ring-saved");
    on_air(&mut ctl, 1, 90.0);
    ctl.periodic();

    on_air(&mut ctl, 2, 0.0);
    ctl.periodic();

    let text = std::fs::read_to_string(ctl.logs.dir.join("playlist.json")).unwrap();
    let saved = saved_playlist(&text, "PLb").expect("playlist.json does not hold the list on air");
    assert_eq!(saved.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["p", "q", "r"]);
}

#[test]
fn a_later_list_does_not_take_over_the_saved_list() {
    let ctl = ring_ctl("ring-saved-first");

    let text = std::fs::read_to_string(ctl.logs.dir.join("playlist.json")).unwrap();

    assert!(saved_playlist(&text, "PLa").is_some());
}

#[test]
fn a_fetch_replacing_a_saved_list_leaves_the_other_list_in_the_ring() {
    let mut ctl = ring_ctl("ring-refresh");
    ctl.from_saved = true;
    on_air(&mut ctl, 1, 42.0);

    ctl.on_playlist("PLa".into(), entries(&["a", "new", "b"]));

    assert_eq!(ring(&ctl), ["a", "new", "b", "p", "q", "r"]);
    assert_eq!(ctl.target.as_ref().map(|t| (ctl.id(t.index), t.pos)), Some(("b".to_string(), 42.0)));
}

#[test]
fn a_fetch_matching_a_saved_list_moves_nothing() {
    let mut ctl = ring_ctl("ring-refresh-same");
    ctl.from_saved = true;
    on_air(&mut ctl, 1, 42.0);

    ctl.on_playlist("PLa".into(), entries(&["a", "b"]));

    assert_eq!(ctl.control_seq, 0);
    assert!(!ctl.from_saved);
}

#[test]
fn events_number_videos_within_their_list() {
    let mut ctl = ring_ctl("ring-event-index");

    ctl.fail(3, 10.0, "stall", json!({}));

    assert_eq!(event_kinds(&ctl, "retry")[0]["index"], 1);
}

#[test]
fn a_list_going_round_because_the_next_would_not_load_is_critical() {
    let mut ctl = list_ctl("ring-missing-round", &["PLa", "PLb"], "PLa", &["a", "b"]);
    ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
    ctl.target = None;
    on_air(&mut ctl, 1, 90.0);
    ctl.periodic();

    on_air(&mut ctl, 0, 0.0);
    ctl.periodic();

    let restart = &event_kinds(&ctl, "playlist-restart")[0];
    assert_eq!(restart["level"], "critical");
    assert_eq!(restart["missing"], json!(["PLb"]));
}

#[test]
fn a_list_moving_on_past_one_that_would_not_load_is_critical() {
    let mut ctl = list_ctl("ring-missing-advance", &["PLa", "PLb", "PLc"], "PLa", &["a"]);
    ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
    ctl.on_extra_list("PLc".into(), entries(&["x"]));
    ctl.target = None;
    on_air(&mut ctl, 0, 90.0);
    ctl.periodic();

    on_air(&mut ctl, 1, 0.0);
    ctl.periodic();

    let advance = &event_kinds(&ctl, "playlist-advance")[0];
    assert_eq!(advance["level"], "critical");
    assert_eq!(advance["missing"], json!(["PLb"]));
}

#[test]
fn a_list_ending_with_every_list_loaded_names_none_as_missing() {
    let mut ctl = ring_ctl("ring-missing-none");
    on_air(&mut ctl, 1, 90.0);
    ctl.periodic();

    on_air(&mut ctl, 2, 0.0);
    ctl.periodic();

    let advance = &event_kinds(&ctl, "playlist-advance")[0];
    assert_eq!(advance["level"], "info");
    assert_eq!(advance["missing"], Value::Null);
}

#[test]
fn a_jump_away_while_a_list_would_not_load_is_no_alert() {
    let mut ctl = list_ctl("ring-missing-jump", &["PLa", "PLb", "PLc"], "PLa", &["a", "b"]);
    ctl.on_extra_list("PLb".into(), Err("This playlist does not exist".into()));
    ctl.on_extra_list("PLc".into(), entries(&["x"]));
    ctl.target = None;
    on_air(&mut ctl, 0, 90.0);
    ctl.periodic();

    on_air(&mut ctl, 2, 0.0);
    ctl.periodic();

    assert_eq!(event_kinds(&ctl, "playlist-advance")[0]["level"], "info");
}

#[test]
fn status_numbers_a_download_within_its_list() {
    let mut ctl = ring_ctl("ring-status-download");
    ctl.downloading = Some((3, 10.0, Arc::new(AtomicBool::new(false))));

    assert_eq!(ctl.status()["downloading"]["index"], 1);
}

#[test]
fn download_progress_keeps_speed_time_left_and_part_for_the_download_running() {
    let mut ctl = test_ctl("dl-progress", &["a", "b"]);
    ctl.downloading = Some((1, 0.0, Arc::new(AtomicBool::new(false))));

    ctl.handle(Msg::DlProgress { index: 1, percent: 40.0, speed_bps: Some(1e6), eta_s: Some(60), part: 1, parts: 2 });

    assert_eq!(ctl.downloading.as_ref().map(|d| d.1), Some(40.0));
    assert_eq!(ctl.dl_track.progress.and_then(|p| p.speed_bps), Some(1e6));
    assert_eq!(ctl.dl_track.progress.and_then(|p| p.eta_s), Some(60));
    assert_eq!((ctl.dl_track.part, ctl.dl_track.parts), (1, 2));
}

/// Today's rows of the daily CSV `base`.
fn csv_rows(ctl: &Ctl, base: &str) -> Vec<String> {
    let file = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with(&format!("{base}-")));
    file.map_or(String::new(), |f| std::fs::read_to_string(f.path()).unwrap()).lines().map(String::from).collect()
}

fn hd_info() -> cache_info::FileInfo {
    cache_info::FileInfo { width: Some(1920), height: Some(1080), fps: Some(30.0), vcodec: Some("h264".into()), acodec: Some("aac".into()) }
}

#[test]
fn a_finished_download_records_its_format_client_and_resolution() {
    let mut ctl = test_ctl("dl-record", &["a", "b"]);

    ctl.handle(Msg::Downloaded { index: 1, id: "b".into(), ok: true, cancelled: false, bytes: 100, ms: 10, reason: String::new(), client: "mweb".into(), used_token: false, format: "137+140".into(), info: Some(hd_info()) });

    let r = ctl.records.get("b").expect("the download left no record");
    assert_eq!((r.format.as_deref(), r.client.as_deref(), r.info.as_ref().and_then(|i| i.height)), (Some("137+140"), Some("mweb"), Some(1080)));
    assert!(r.finished_at.is_some(), "no finish time");
    let row = csv_rows(&ctl, "downloads").pop().unwrap();
    assert!(row.ends_with(",done,0,100,10,,mweb,137+140,1920x1080"), "{row}");
    assert!(cache_info::Records::load(ctl.args.paths.data.join("cache.json")).get("b").is_some(), "the record was not saved");
}

#[test]
fn a_failed_download_writes_empty_format_and_resolution_cells() {
    let mut ctl = test_ctl("dl-record-failed", &["a", "b"]);

    ctl.handle(Msg::Downloaded { index: 1, id: "b".into(), ok: false, cancelled: false, bytes: 0, ms: 10, reason: "ERROR: x".into(), client: "mweb".into(), used_token: false, format: "137+140".into(), info: None });

    let row = csv_rows(&ctl, "downloads").pop().unwrap();
    assert!(row.ends_with(",ERROR: x,mweb,,"), "{row}");
    assert_eq!(ctl.records.get("b"), None);
}

#[test]
fn a_probe_of_an_adopted_file_fills_in_its_record() {
    let mut ctl = test_ctl("probe-adopted", &["a"]);
    ctl.kept.insert("zz".into(), 5);

    ctl.handle(Msg::Probed { id: "zz".into(), info: Some(hd_info()) });

    let r = ctl.records.get("zz").expect("the probe left no record");
    assert_eq!((r.info.as_ref().and_then(|i| i.height), r.client.as_deref()), (Some(1080), None));
}

/// Four 10 MiB videos on disk, each with a small file in the cache folder, a 25 MB budget, on air at `view`.
fn full_cache_ctl(name: &str, view: usize) -> TestCtl {
    let mut ctl = test_ctl(name, &["a", "b", "c", "d"]);
    ctl.settings.cache_budget_mb = 25;
    std::fs::create_dir_all(&ctl.cache).unwrap();
    for i in 0..4 {
        std::fs::write(ctl.file_of(i), [0u8; 8]).unwrap();
        let v = &mut ctl.videos[i];
        (v.on_disk, v.disk_bytes, v.bytes) = (true, 10 * 1_048_576, Some(10 * 1_048_576));
    }
    on_air(&mut ctl, view, 0.0);
    ctl
}

fn deletion_of<'a>(ctl: &'a Ctl, id: &str) -> &'a Deletion {
    ctl.deletions.iter().find(|d| d.id == id).unwrap_or_else(|| panic!("no deletion of {id}"))
}

#[test]
fn a_played_video_is_deleted_as_played() {
    let mut ctl = full_cache_ctl("del-played", 1);

    ctl.cache_work();

    assert_eq!(deletion_of(&ctl, "a").reason, "played");
    let row = csv_rows(&ctl, "deletes").into_iter().find(|r| r.contains(",a,")).unwrap();
    assert!(row.ends_with(",played"), "{row}");
}

#[test]
fn a_file_outside_the_look_ahead_that_did_not_air_is_deleted_as_outside_the_look_ahead() {
    let mut ctl = full_cache_ctl("del-outside", 1);

    ctl.cache_work();

    let d = deletion_of(&ctl, "d");
    assert_eq!((d.reason, d.bytes, d.title.as_str()), ("outside-look-ahead", 10 * 1_048_576, "d"));
}

#[test]
fn a_cached_file_past_a_video_whose_size_is_unknown_is_not_deleted() {
    // b's size lookup has not answered yet; c and d fit the budget behind it.
    let mut ctl = test_ctl("keep-past-unknown", &["a", "b", "c", "d", "e"]);
    ctl.settings.cache_budget_mb = 45;
    std::fs::create_dir_all(&ctl.cache).unwrap();
    for i in [0, 2, 3] {
        std::fs::write(ctl.file_of(i), [0u8; 8]).unwrap();
        (ctl.videos[i].on_disk, ctl.videos[i].disk_bytes) = (true, MB10);
    }
    on_air(&mut ctl, 0, 0.0);

    ctl.cache_work();

    assert!(ctl.file_of(2).exists() && ctl.file_of(3).exists());
    assert!(ctl.deletions.is_empty(), "{:?}", ctl.deletions.iter().map(|d| (&d.id, d.reason)).collect::<Vec<_>>());
}

#[test]
fn a_video_youtube_gives_no_size_for_is_not_downloaded_when_its_estimate_does_not_fit() {
    // a, b and c (10 MiB for 100 s each) fill 30 of the 35 MB budget; d's lookup gave no size, as for HLS.
    let mut ctl = test_ctl("estimate-no-room", &["a", "b", "c", "d", "e"]);
    ctl.settings.cache_budget_mb = 35;
    std::fs::create_dir_all(&ctl.cache).unwrap();
    for i in [0, 1, 2] {
        std::fs::write(ctl.file_of(i), [0u8; 8]).unwrap();
        (ctl.videos[i].on_disk, ctl.videos[i].disk_bytes) = (true, MB10);
    }
    ctl.videos[3].looked_up = true;
    on_air(&mut ctl, 0, 0.0);

    ctl.cache_work();

    assert_eq!(ctl.downloading.as_ref().map(|d| d.0), None);
    assert_eq!(states(&ctl.cache_report())[3], ("d".to_string(), "waiting-for-room".to_string()));
}

#[test]
fn a_resume_from_a_cached_file_keeps_the_files_ahead_of_it_while_the_slate_airs() {
    // The cold-start slate (index 0) is still on air; e resumes from its file, f and g are cached behind it.
    let mut ctl = test_ctl("resume-keeps-ahead", &["a", "b", "c", "d", "e", "f", "g"]);
    ctl.settings.cache_budget_mb = 45;
    std::fs::create_dir_all(&ctl.cache).unwrap();
    for i in [4, 5, 6] {
        std::fs::write(ctl.file_of(i), [0u8; 8]).unwrap();
        let v = &mut ctl.videos[i];
        (v.on_disk, v.disk_bytes, v.bytes) = (true, MB10, Some(MB10));
    }
    let resumed_at = BASE + ticks(20.0);
    ctl.seams = vec![Seam { offset: BASE, index: 0, source: Source::Slate, start_pos: 0.0 }, Seam { offset: resumed_at, index: 4, source: Source::File, start_pos: 30.0 }];
    ctl.live = Some(Feeder { seq: 1, child: Arc::new(Mutex::new(exited_child())), index: 4, source: Source::File, start_pos: 30.0, offset: resumed_at, started: Instant::now(), filler: false, expire: None });

    ctl.cache_work();

    assert!(ctl.file_of(5).exists() && ctl.file_of(6).exists());
    assert!(ctl.deletions.is_empty(), "{:?}", ctl.deletions.iter().map(|d| (&d.id, d.reason)).collect::<Vec<_>>());
    assert_eq!(ctl.window().first(), Some(&4));
}

#[test]
fn a_file_a_switch_drops_is_deleted_as_no_longer_in_a_playlist() {
    let mut ctl = test_ctl("del-switch", &[]);
    ctl.settings.playlist_id = "PLa".into();
    save_playlist(&ctl, "PLa", &["a", "b", "c"]);
    ctl.on_playlist("PLa".into(), Err("bot check".into()));
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::write(ctl.cache.join("b.mp4"), [0u8; 8]).unwrap();
    (ctl.videos[1].on_disk, ctl.videos[1].disk_bytes) = (true, 8);

    ctl.on_playlist("PLa".into(), entries(&["a", "x", "c"]));

    assert!(!ctl.cache.join("b.mp4").exists());
    assert_eq!((deletion_of(&ctl, "b").reason, deletion_of(&ctl, "b").bytes), ("not-in-playlist", 8));
}

#[test]
fn an_unclaimed_kept_file_is_deleted_as_no_longer_in_a_playlist() {
    let mut ctl = test_ctl("del-kept", &[]);
    write_config(&ctl, &["PLa"]);
    (ctl.settings.playlist_id, ctl.settings.playlist_ids) = ("PLa".into(), vec!["PLa".into()]);
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::write(ctl.cache.join("zz.mp4"), [0u8; 8]).unwrap();
    ctl.kept.insert("zz".into(), 8);

    ctl.on_playlist("PLa".into(), entries(&["a"]));

    assert!(!ctl.cache.join("zz.mp4").exists());
    assert_eq!((deletion_of(&ctl, "zz").reason, deletion_of(&ctl, "zz").bytes), ("not-in-playlist", 8));
}

#[test]
fn a_file_that_fails_before_its_first_frame_is_deleted_as_unreadable() {
    let mut ctl = test_ctl("del-unreadable", &["a", "b"]);
    std::fs::create_dir_all(&ctl.cache).unwrap();
    std::fs::write(ctl.cache.join("b.mp4"), [0u8; 64]).unwrap();
    (ctl.videos[1].on_disk, ctl.videos[1].disk_bytes) = (true, 64);
    ctl.feeder_seq = 7;
    ctl.live = Some(Feeder { seq: 7, child: Arc::new(Mutex::new(exited_child())), index: 1, source: Source::File, start_pos: 30.0, offset: BASE, started: Instant::now(), filler: false, expire: None });

    ctl.on_feeder_exit(7, Some(1), 0);

    assert_eq!((deletion_of(&ctl, "b").reason, deletion_of(&ctl, "b").bytes), ("unreadable", 64));
}

#[test]
fn only_the_last_20_deletions_are_kept_newest_first() {
    let mut ctl = test_ctl("del-cap", &["a"]);

    for n in 0..25 {
        ctl.note_deletion(&format!("v{n}"), "t", 1, String::new(), "played");
    }

    assert_eq!(ctl.deletions.len(), 20);
    assert_eq!(ctl.deletions[0].id, "v24");
    assert_eq!(csv_rows(&ctl, "deletes").len(), 25, "the CSV keeps every deletion");
}

const MB10: u64 = 10 * 1_048_576;

/// Seven 10 MiB videos and a 45 MB budget, on air at 0 from its file: b cached, c downloading at
/// 40 %, d failed, e not on disk yet and f past the budget.
fn look_ahead_ctl(name: &str) -> TestCtl {
    let mut ctl = test_ctl(name, &["a", "b", "c", "d", "e", "f", "g"]);
    ctl.settings.cache_budget_mb = 45;
    for v in &mut ctl.ctl.videos {
        v.bytes = Some(MB10);
    }
    for i in [0, 1] {
        (ctl.videos[i].on_disk, ctl.videos[i].disk_bytes) = (true, MB10);
    }
    ctl.downloading = Some((2, 40.0, Arc::new(AtomicBool::new(false))));
    ctl.dl_track.progress = Some(ytdlp::Progress { percent: 40.0, speed_bps: Some(1e6), eta_s: Some(60) });
    (ctl.videos[3].dl_failed, ctl.videos[3].dl_retry_at) = (true, Some(Instant::now() + Duration::from_secs(120)));
    ctl.records.set("b", cache_info::Record { info: Some(hd_info()), format: Some("137+140".into()), client: Some("mweb".into()), finished_at: Some("2026-11-28T09:14:02.000Z".into()) });
    on_air(&mut ctl, 0, 0.0);
    ctl
}

fn states(report: &Value) -> Vec<(String, String)> {
    report["videos"].as_array().unwrap().iter().map(|v| (v["id"].as_str().unwrap().to_string(), v["state"].as_str().unwrap().to_string())).collect()
}

#[test]
fn cache_report_lists_the_look_ahead_with_each_videos_state() {
    let ctl = look_ahead_ctl("report-rows");

    let report = ctl.cache_report();

    let want = [("a", "on-air"), ("b", "cached"), ("c", "downloading"), ("d", "failed"), ("e", "queued"), ("f", "waiting-for-room")];
    assert_eq!(states(&report), want.map(|(i, s)| (i.to_string(), s.to_string())));
    let rows = report["videos"].as_array().unwrap();
    assert_eq!((rows[0]["source"].as_str(), rows[2]["download"]["percent"].as_f64(), rows[2]["download"]["speedBps"].as_f64()), (Some("file"), Some(40.0), Some(1e6)));
    assert!(rows[3]["retryAt"].is_string() && rows[5]["roomAt"].is_string(), "{report}");
    assert_eq!((rows[1]["file"]["height"].as_u64(), rows[1]["file"]["client"].as_str(), rows[1]["file"]["format"].as_str()), (Some(1080), Some("mweb"), Some("137+140")));
    assert_eq!((report["cacheBytes"].as_u64(), report["budgetBytes"].as_u64()), (Some(0), Some(45 * 1_048_576)));
}

#[test]
fn cache_report_names_the_next_download_and_when() {
    let downloading = look_ahead_ctl("report-next-downloading");
    let mut idle = look_ahead_ctl("report-next-now");
    idle.downloading = None;
    let mut paused = look_ahead_ctl("report-next-paused");
    paused.downloading = None;
    (paused.breaker.open, paused.breaker.retry_at) = (true, paused.now_s() + 600.0);
    let mut done = test_ctl("report-next-nothing", &["a", "b", "c"]);
    done.settings.cache_budget_mb = 1000;
    for v in &mut done.ctl.videos {
        (v.on_disk, v.disk_bytes, v.bytes) = (true, MB10, Some(MB10));
    }
    on_air(&mut done, 0, 0.0);

    let next = |ctl: &Ctl| ctl.cache_report()["next"].clone();

    assert_eq!((next(&downloading)["when"].as_str(), next(&downloading)["id"].as_str()), (Some("downloading"), Some("c")));
    assert_eq!((next(&idle)["when"].as_str(), next(&idle)["id"].as_str()), (Some("now"), Some("c")));
    assert_eq!(next(&paused)["when"].as_str(), Some("youtube-paused"));
    // The breaker's retry time, 10 min from now; ISO strings of one shape sort as times do.
    let at = next(&paused)["at"].as_str().unwrap().to_string();
    assert!(at > iso(unix_ms() + 590_000) && at < iso(unix_ms() + 610_000), "{at}");
    assert_eq!(next(&done)["when"].as_str(), Some("nothing"));
}

#[test]
fn cache_report_says_retry_when_only_failed_videos_are_left_to_fetch() {
    let mut ctl = test_ctl("report-next-retry", &["a", "b", "c", "d"]);
    ctl.settings.cache_budget_mb = 1000;
    for v in &mut ctl.ctl.videos {
        (v.on_disk, v.disk_bytes, v.bytes) = (true, MB10, Some(MB10));
    }
    (ctl.videos[2].on_disk, ctl.videos[2].dl_failed, ctl.videos[2].dl_retry_at) = (false, true, Some(Instant::now() + Duration::from_secs(120)));
    on_air(&mut ctl, 0, 0.0);

    let report = ctl.cache_report();

    assert_eq!((report["next"]["when"].as_str(), report["next"]["id"].as_str()), (Some("retry"), Some("c")));
    assert_eq!(report["next"]["at"], report["videos"][2]["retryAt"]);
}

#[test]
fn cache_report_names_no_video_for_a_download_past_a_ring_that_shrank() {
    // A reload dropped the list whose video downloads; the job ends a moment later.
    let mut ctl = look_ahead_ctl("report-shrunk");
    ctl.downloading = Some((6, 10.0, Arc::new(AtomicBool::new(true))));
    ctl.videos.truncate(3);

    let report = ctl.cache_report();

    assert_eq!((report["next"]["when"].as_str(), report["next"]["id"].clone()), (Some("downloading"), Value::Null));
}

#[test]
fn cache_report_names_the_failed_video_while_youtube_is_paused() {
    let mut ctl = test_ctl("report-paused-failed", &["a", "b", "c", "d"]);
    ctl.settings.cache_budget_mb = 1000;
    for v in &mut ctl.ctl.videos {
        (v.on_disk, v.disk_bytes, v.bytes) = (true, MB10, Some(MB10));
    }
    (ctl.videos[2].on_disk, ctl.videos[2].dl_failed, ctl.videos[2].dl_retry_at) = (false, true, Some(Instant::now() + Duration::from_secs(120)));
    (ctl.breaker.open, ctl.breaker.retry_at) = (true, ctl.now_s() + 600.0);
    on_air(&mut ctl, 0, 0.0);

    let report = ctl.cache_report();

    assert_eq!((report["next"]["when"].as_str(), report["next"]["id"].as_str()), (Some("youtube-paused"), Some("c")));
}

#[test]
fn cache_report_lists_the_files_kept_past_a_size_still_to_look_up_and_looks_it_up_next() {
    let mut ctl = test_ctl("report-past-unknown", &["a", "b", "c", "d", "e"]);
    ctl.settings.cache_budget_mb = 45;
    for i in [0, 2, 3] {
        (ctl.videos[i].on_disk, ctl.videos[i].disk_bytes) = (true, MB10);
    }
    on_air(&mut ctl, 0, 0.0);

    let report = ctl.cache_report();

    let want = [("a", "on-air"), ("b", "size-unknown"), ("c", "cached"), ("d", "cached")];
    assert_eq!(states(&report), want.map(|(i, s)| (i.to_string(), s.to_string())));
    assert_eq!((report["next"]["when"].as_str(), report["next"]["id"].as_str()), (Some("now"), Some("b")));
}

#[test]
fn cache_report_shows_a_video_downloading_past_the_budget_as_downloading() {
    // The video on air from its URL is fetched first, whether it fits or not.
    let mut ctl = look_ahead_ctl("report-downloading-no-room");
    ctl.downloading = Some((5, 10.0, Arc::new(AtomicBool::new(false))));

    let report = ctl.cache_report();

    assert_eq!(states(&report)[5], ("f".to_string(), "downloading".to_string()));
}

#[test]
fn the_cache_report_is_refreshed_while_no_encoder_runs() {
    let mut ctl = look_ahead_ctl("report-no-encoder");
    ctl.last_scan = Instant::now() - Duration::from_secs(2);

    ctl.tick();

    assert_eq!(ctl.cache_snapshot.lock().unwrap()["videos"].as_array().map(Vec::len), Some(6));
}

#[test]
fn cache_report_of_an_empty_ring_has_no_rows() {
    let ctl = test_ctl("report-empty", &[]);

    let report = ctl.cache_report();

    assert_eq!(report["videos"], json!([]));
    assert_eq!(report["next"]["when"], "nothing");
}

#[test]
fn cache_report_round_trips_through_the_common_types() {
    let mut full = look_ahead_ctl("report-round-trip");
    full.note_deletion("z", "Zed", 5, String::new(), "played");
    let empty = test_ctl("report-round-trip-empty", &[]);

    for ctl in [&full, &empty] {
        let report = ctl.cache_report();

        assert_eq!(through_common::<streamloop_common::api::CacheReport>(&report), report);
    }
}

/// What the control process would send back after reading `v` through the shared types.
fn through_common<T: serde::de::DeserializeOwned + serde::Serialize>(v: &Value) -> Value {
    serde_json::to_value(serde_json::from_value::<T>(v.clone()).unwrap()).unwrap()
}

#[test]
fn status_round_trips_through_the_common_types() {
    let mut on_list = ring_ctl("api-status-list");
    on_air(&mut on_list, 3, 12.0);
    on_list.downloading = Some((3, 10.0, Arc::new(AtomicBool::new(false))));
    let empty = test_ctl("api-status-empty", &[]);

    for ctl in [&on_list, &empty] {
        let status = ctl.status();

        assert_eq!(through_common::<streamloop_common::api::SupervisorStatus>(&status), status);
    }
}

#[test]
fn status_names_the_token_server_and_it_round_trips_through_the_common_types() {
    // Arrange
    let ctl = test_ctl("api-status-token", &["a"]);
    ctl.token.lock().unwrap().server = Some("streamloop-pot 0.1.0".into());
    // Act
    let status = ctl.status();
    // Assert
    assert_eq!(status["tokenServer"]["server"], "streamloop-pot 0.1.0");
    assert_eq!(through_common::<streamloop_common::api::SupervisorStatus>(&status), status);
}

#[test]
fn status_round_trips_through_the_common_types_with_an_encoder_running() {
    let mut ctl = ring_ctl("api-status-encoder");
    on_air(&mut ctl, 3, 12.0);
    ctl.enc.child = Some(running_child());
    ctl.enc.speed = Some(1.01);

    let status = ctl.status();

    ctl.enc.child.take().unwrap().kill().unwrap();
    assert_eq!(through_common::<streamloop_common::api::SupervisorStatus>(&status), status);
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

#[test]
fn reload_reply_round_trips_through_the_common_types() {
    let mut ctl = reload_ctl("api-reload", "PLa");

    let reply = ctl.reload(None, None, None).unwrap();

    assert!(reply["streamKeyProblem"].is_string(), "the fixture has no key: {reply}");
    assert_eq!(through_common::<streamloop_common::api::ReloadReply>(&reply), reply);
}

#[test]
fn status_reports_the_exe_version() {
    let ctl = test_ctl("api-version", &["a"]);

    assert_eq!(ctl.status()["version"], streamloop_common::version::VERSION);
}

#[test]
fn encoder_uptime_counts_from_the_encoder_start() {
    let mut ctl = test_ctl("api-uptime", &["a"]);
    ctl.enc.child = Some(running_child());
    ctl.enc.started = Instant::now() - Duration::from_secs(90);

    let status = ctl.status();

    ctl.enc.child.take().unwrap().kill().unwrap();
    assert_eq!(status["encoder"]["uptimeS"], json!(90));
}

#[test]
fn encoder_uptime_is_null_without_an_encoder() {
    let mut ctl = test_ctl("api-no-uptime", &["a"]);
    ctl.enc.started = Instant::now() - Duration::from_secs(90);

    assert_eq!(ctl.status()["encoder"]["uptimeS"], Value::Null);
}
