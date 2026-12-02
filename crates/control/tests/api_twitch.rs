//! The Twitch sign-in's routes, driven through the router without a socket, against a fake id.twitch.tv.

mod support;

use axum::http::StatusCode;
use serde_json::{json, Value};
use streamloop_control::twitch_auth::ID_URL;
use streamloop_control::twitch_auth_store::{self as store, AuthFile, StoredSignIn};
use support::*;

const UPDATE_RUNNING: &str = "An update is running. Try again when it is done.";
const DEVICE_CODE: &str = "the-device-code";
const USER_CODE: &str = "RDZRQQPW";

/// The four routes that change the sign-in, each with a body it takes.
fn posts() -> [(&'static str, Value); 4] {
    [
        ("/twitch/connect", json!({})),
        ("/twitch/cancel", json!({})),
        ("/twitch/confirm", json!({ "use": true })),
        ("/twitch/disconnect", json!({})),
    ]
}

fn twitch_gives_a_code(rig: &Rig) {
    let reply = json!({
        "device_code": DEVICE_CODE, "expires_in": 1800, "interval": 5, "user_code": USER_CODE,
        "verification_uri": format!("https://www.twitch.tv/activate?device-code={USER_CODE}"),
    });
    rig.twitch_http.respond(&format!("{ID_URL}/oauth2/device"), 200, &reply.to_string());
}

/// `data\twitch-auth.json` with a working sign-in, as an earlier start left it.
fn signed_in_as(rig: &Rig, login: &str) {
    let sign_in = StoredSignIn {
        login: login.into(),
        user_id: "42".into(),
        refresh_token_protected: "sealed:R".into(),
        seen_live: true,
        not_seen_warned: false,
        lapsed: false,
        saved_at: "2026-12-01T10:00:00.000Z".into(),
    };
    std::fs::create_dir_all(&rig.layout.data).unwrap();
    store::save(&rig.layout.twitch_auth, &AuthFile { channel: Some(sign_in), ..AuthFile::default() }).unwrap();
}

#[tokio::test]
async fn auth_answers_signed_out_on_a_fresh_root() {
    // Arrange
    let rig = Rig::new();

    // Act
    let r = get(&rig.app(), "/twitch/auth").await;

    // Assert
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.content_type, "application/json; charset=utf-8");
    let body = r.json();
    assert_eq!(body["state"], "signed-out");
    assert!(body["userCode"].is_null(), "{body}");
}

#[tokio::test]
async fn connect_answers_the_code() {
    // Arrange
    let rig = Rig::new();
    twitch_gives_a_code(&rig);

    // Act
    let r = post(&rig.app(), "/twitch/connect", json!({})).await;

    // Assert
    assert_eq!(r.status, StatusCode::OK);
    let body = r.json();
    assert_eq!(body["state"], "waiting");
    assert_eq!(body["userCode"], USER_CODE);
    assert_eq!(body["verificationUri"], format!("https://www.twitch.tv/activate?device-code={USER_CODE}"));
    assert!(!r.body.contains(DEVICE_CODE), "the device code stays in the control process: {}", r.body);
}

#[tokio::test]
async fn connect_answers_502_when_twitch_does_not_answer() {
    // Arrange
    let rig = Rig::new();

    // Act
    let r = post(&rig.app(), "/twitch/connect", json!({})).await;

    // Assert
    assert_eq!((r.status, r.error()), (StatusCode::BAD_GATEWAY, "Twitch did not answer. Try again.".to_string()));
}

#[tokio::test]
async fn cancel_answers_the_state_before_connect() {
    // Arrange
    let rig = Rig::new();
    signed_in_as(&rig, "mychannel");
    twitch_gives_a_code(&rig);
    let app = rig.app();
    let waiting = post(&app, "/twitch/connect", json!({})).await;

    // Act
    let r = post(&app, "/twitch/cancel", json!({})).await;

    // Assert
    assert_eq!(waiting.json()["state"], "waiting");
    assert_eq!(r.status, StatusCode::OK);
    let body = r.json();
    assert_eq!(body["state"], "signed-in");
    assert_eq!(body["login"], "mychannel");
    assert!(body["userCode"].is_null(), "{body}");
}

#[tokio::test]
async fn confirm_outside_a_confirm_answers_400() {
    // Arrange
    let rig = Rig::new();

    // Act
    let r = post(&rig.app(), "/twitch/confirm", json!({ "use": true })).await;

    // Assert
    assert_eq!((r.status, r.error()), (StatusCode::BAD_REQUEST, "Nothing to confirm.".to_string()));
}

#[tokio::test]
async fn the_posts_answer_409_while_an_update_lands() {
    // Arrange
    let rig = Rig::new();
    signed_in_as(&rig, "mychannel");
    twitch_gives_a_code(&rig);
    rig.updates.set_landing(true);
    let app = rig.app();

    // Act
    let mut replies = Vec::new();
    for (path, body) in posts() {
        replies.push((path, post(&app, path, body).await));
    }

    // Assert
    for (path, r) in replies {
        assert_eq!((path, r.status, r.error()), (path, StatusCode::CONFLICT, UPDATE_RUNNING.to_string()));
    }
    assert!(rig.twitch_http.requests().is_empty(), "nothing reaches Twitch");
    assert_eq!(get(&app, "/twitch/auth").await.json()["state"], "signed-in");
}

#[tokio::test]
async fn the_posts_need_the_api_token() {
    // Arrange
    let rig = Rig::new();
    signed_in_as(&rig, "mychannel");
    twitch_gives_a_code(&rig);
    let app = rig.app();

    // Act
    let mut replies = Vec::new();
    for (path, body) in posts() {
        replies.push((path, post_without_token(&app, path, body).await));
    }

    // Assert
    for (path, r) in replies {
        assert_eq!((path, r.status, r.error()), (path, StatusCode::FORBIDDEN, "Forbidden: invalid API token".to_string()));
    }
    assert!(rig.twitch_http.requests().is_empty(), "nothing reaches Twitch");
    assert_eq!(get(&app, "/twitch/auth").await.json()["state"], "signed-in");
}

#[tokio::test]
async fn the_status_reply_carries_the_sign_in() {
    // Arrange
    let rig = Rig::new();

    // Act
    let body = get(&rig.app(), "/status").await.json();

    // Assert
    assert_eq!(body["twitch"]["signIn"]["state"], "signed-out", "{body}");
}
