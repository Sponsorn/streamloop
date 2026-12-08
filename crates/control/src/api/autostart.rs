//! `/autostart`: the `StreamLoop` value under the registry's Run key, which starts one install's
//! `streamloop.exe ui --tray` at logon (see `streamloop_install::autostart`). Turning it on in one install moves it there;
//! turning it off leaves another install's alone.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Extension;
use serde::Serialize;
use serde_json::Value;

use super::{error_reply, js_truthy, text_reply, typed_reply, AppState, JsonBody};
use streamloop_common::paths::same_path;
use streamloop_install::autostart::{disabled, run_command, run_target};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Autostart {
    enabled: bool,
    target: Option<String>,
    this_install: bool,
}

fn read_entry(state: &AppState) -> std::io::Result<Autostart> {
    let value = state.autostart.run_value()?;
    let approved = state.autostart.approved()?;
    let target = value.as_deref().and_then(run_target);
    let this_install = target.as_deref().is_some_and(|t| same_path(t, &state.layout.exe));
    Ok(Autostart { enabled: value.is_some() && !disabled(approved.as_deref()), target: target.map(|t| t.to_string_lossy().into_owned()), this_install })
}

pub(super) async fn read(State(state): State<Arc<AppState>>) -> Response {
    match read_entry(&state) {
        Ok(entry) => typed_reply(StatusCode::OK, &entry),
        Err(err) => {
            tracing::error!(%err, "Failed to read autostart");
            error_reply(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
        }
    }
}

/// What turning autostart off found that it must not touch.
enum Refusal {
    Conflict(String),
    Failed(std::io::Error),
}

impl From<std::io::Error> for Refusal {
    fn from(err: std::io::Error) -> Self {
        Refusal::Failed(err)
    }
}

fn turn_on(state: &AppState) -> std::io::Result<()> {
    state.autostart.set_run_value(&run_command(&state.layout))?;
    state.autostart.clear_approved()?;
    tracing::info!("Autostart entry written");
    Ok(())
}

fn turn_off(state: &AppState) -> Result<(), Refusal> {
    let value = state.autostart.run_value()?;
    if let Some(value) = &value {
        if let Some(target) = run_target(value) {
            if !same_path(&target, &state.layout.exe) {
                return Err(Refusal::Conflict(format!("Autostart points to another StreamLoop install: {}.", target.to_string_lossy())));
            }
        }
        state.autostart.delete_run_value()?;
        tracing::info!("Autostart entry removed");
    }
    Ok(())
}

pub(super) async fn set(State(state): State<Arc<AppState>>, Extension(JsonBody(body)): Extension<JsonBody>) -> Response {
    let enabled = body.get("enabled");
    let result = if enabled.is_some_and(js_truthy) { turn_on(&state).map_err(Refusal::Failed) } else { turn_off(&state) };
    match result {
        // `enabled` goes back as it came, and is left out when it was missing, as `res.json` does with undefined.
        Ok(()) => match enabled {
            Some(v) => text_reply(StatusCode::OK, format!("{{\"ok\":true,\"enabled\":{}}}", Value::to_string(v))),
            None => text_reply(StatusCode::OK, "{\"ok\":true}".into()),
        },
        Err(Refusal::Conflict(text)) => error_reply(StatusCode::CONFLICT, &text),
        Err(Refusal::Failed(err)) => {
            tracing::error!(%err, "Failed to set autostart");
            error_reply(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
        }
    }
}
