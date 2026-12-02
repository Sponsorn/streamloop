//! `/twitch/auth`, `/twitch/connect`, `/twitch/cancel`, `/twitch/confirm` and `/twitch/disconnect`: the Twitch
//! sign-in. Each answers the sign-in's view, which holds no token and no device code.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Extension;
use serde_json::Value;

use super::update::refuse_during_update;
use super::{error_reply, typed_reply, AppState, JsonBody};
use crate::twitch_auth::{SignInView, NOTHING_TO_CONFIRM};

fn view_reply(view: &SignInView) -> Response {
    typed_reply(StatusCode::OK, view)
}

pub(super) async fn read(State(state): State<Arc<AppState>>) -> Response {
    view_reply(&state.twitch_auth.view())
}

/// The only failure is Twitch not answering the request for a code.
pub(super) async fn connect(State(state): State<Arc<AppState>>) -> Response {
    if let Some(refused) = refuse_during_update(&state) {
        return refused;
    }
    match state.twitch_auth.connect().await {
        Ok(view) => view_reply(&view),
        Err(why) => error_reply(StatusCode::BAD_GATEWAY, &why),
    }
}

/// Back to the state before Connect: a stored sign-in stays.
pub(super) async fn cancel(State(state): State<Arc<AppState>>) -> Response {
    if let Some(refused) = refuse_during_update(&state) {
        return refused;
    }
    state.twitch_auth.cancel();
    view_reply(&state.twitch_auth.view())
}

/// `{"use": true}` keeps the sign-in held for a confirm; anything else drops it.
pub(super) async fn confirm(State(state): State<Arc<AppState>>, Extension(JsonBody(body)): Extension<JsonBody>) -> Response {
    if let Some(refused) = refuse_during_update(&state) {
        return refused;
    }
    let use_it = body.get("use") == Some(&Value::Bool(true));
    match state.twitch_auth.confirm(use_it).await {
        Ok(view) => view_reply(&view),
        Err(why) if why == NOTHING_TO_CONFIRM => error_reply(StatusCode::BAD_REQUEST, &why),
        Err(why) => error_reply(StatusCode::INTERNAL_SERVER_ERROR, &why),
    }
}

pub(super) async fn disconnect(State(state): State<Arc<AppState>>) -> Response {
    if let Some(refused) = refuse_during_update(&state) {
        return refused;
    }
    match state.twitch_auth.disconnect().await {
        Ok(view) => view_reply(&view),
        Err(why) => error_reply(StatusCode::INTERNAL_SERVER_ERROR, &why),
    }
}
