use super::*;
use std::sync::atomic::Ordering;
use streamloop_common::time::iso;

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
