use super::*;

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
