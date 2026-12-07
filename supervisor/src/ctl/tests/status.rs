use super::*;
use crate::ctl::status::status_head;

#[test]
fn status_numbers_a_download_within_its_list() {
    let mut ctl = ring_ctl("ring-status-download");
    ctl.downloading = Some((3, 10.0, Arc::new(AtomicBool::new(false))));

    assert_eq!(ctl.status()["downloading"]["index"], 1);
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

#[test]
fn status_shows_the_key_problem_and_what_it_waits_for() {
    let head = status_head(false, false, Some("cannot decrypt"), None, true, false);
    assert_eq!(head, json!({"state": "playing", "reason": null, "streamKeyProblem": "cannot decrypt"}));
    let head = status_head(false, true, Some("missing"), None, false, true);
    assert_eq!(head, json!({"state": "needs-stream-key", "reason": "missing", "streamKeyProblem": "missing"}));
    let head = status_head(false, false, None, Some("no such playlist"), false, false);
    assert_eq!(head, json!({"state": "waiting-for-playlist", "reason": "no such playlist", "streamKeyProblem": null}));
    assert_eq!(status_head(false, false, None, None, false, false)["state"], "starting");
    assert_eq!(status_head(false, false, None, None, true, true)["state"], "recovering");
    assert_eq!(status_head(true, true, Some("x"), None, true, false)["state"], "stopping");
}
