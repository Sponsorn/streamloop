//! Quitting an install that runs, as the app's Quit does: `POST /api/quit` with the control process's API token, a
//! wait for its port to close, then the quit signal the install's app listens for.

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use serde_json::Value;
use streamloop_common::instance;

/// How long the control process gets to stop the stream and close its port after the quit.
pub const PORT_CLOSE_WAIT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const POLL_EVERY: Duration = Duration::from_millis(500);
const NO_ANSWER: &str = "It did not answer.";
const REFUSED: &str = "It did not take the request to stop.";
pub const DID_NOT_STOP: &str = "It was still running a minute later.";

/// Quits the control process on `port`, waits up to 60 s for the port to close, then sets the app's quit event if it
/// exists; nothing answering is no error. The `Err` is a plain sentence, the install's own refusal when it gave one.
pub fn quit_running(root: &Path, port: u16) -> Result<(), String> {
    quit_within(root, port, PORT_CLOSE_WAIT)
}

pub(crate) fn quit_within(root: &Path, port: u16, wait: Duration) -> Result<(), String> {
    let client = Client::builder().no_proxy().timeout(REQUEST_TIMEOUT).build().map_err(|_| NO_ANSWER.to_string())?;
    if let Some(token) = token(&client, port)? {
        post_quit(&client, port, &token)?;
        wait_for_close(port, wait)?;
    }
    signal_quit(root);
    Ok(())
}

fn url(port: u16, path: &str) -> String {
    format!("http://127.0.0.1:{port}{path}")
}

/// The API token, `None` when nothing listens on the port.
fn token(client: &Client, port: u16) -> Result<Option<String>, String> {
    let response = match client.get(url(port, "/api/token")).send() {
        Ok(response) => response,
        Err(e) if e.is_connect() => return Ok(None),
        Err(_) => return Err(NO_ANSWER.into()),
    };
    if !response.status().is_success() {
        return Err(REFUSED.into());
    }
    let answer = json_of(response).ok_or_else(|| REFUSED.to_string())?;
    answer.get("token").and_then(Value::as_str).map(|t| Some(t.to_string())).ok_or_else(|| REFUSED.to_string())
}

/// The control process answers 409 with a plain reason while an update or a move runs.
fn post_quit(client: &Client, port: u16, token: &str) -> Result<(), String> {
    let response = client
        .post(url(port, "/api/quit"))
        .header("x-api-token", token)
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .map_err(|_| NO_ANSWER.to_string())?;
    if response.status().is_success() {
        return Ok(());
    }
    let reason = json_of(response).and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string));
    Err(reason.filter(|r| !r.trim().is_empty()).unwrap_or_else(|| REFUSED.to_string()))
}

fn json_of(response: reqwest::blocking::Response) -> Option<Value> {
    serde_json::from_slice(&response.bytes().ok()?).ok()
}

pub(crate) fn port_open(port: u16) -> bool {
    TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), CONNECT_TIMEOUT).is_ok()
}

fn wait_for_close(port: u16, wait: Duration) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    while port_open(port) {
        if Instant::now() >= deadline {
            return Err(DID_NOT_STOP.into());
        }
        std::thread::sleep(POLL_EVERY);
    }
    Ok(())
}

/// Sets the install's quit event when its app made one; a missing event means no app listens, and none is made.
pub fn signal_quit(root: &Path) {
    sys::signal_existing(&instance::names(Some(root)).quit);
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};

    pub fn signal_existing(name: &str) {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: the name is NUL-terminated and outlives the call; a handle that opened is closed after the signal.
        unsafe {
            let event = OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr());
            if !event.is_null() {
                SetEvent(event);
                CloseHandle(event);
            }
        }
    }
}

#[cfg(not(windows))]
mod sys {
    pub fn signal_existing(_name: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, Server};
    use std::sync::{Arc, Mutex};

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn quit_running_posts_quit_with_the_token_and_waits_for_the_port() {
        // Arrange: a control process that closes its port 1.5 s after the quit
        let quit_at = Arc::new(Mutex::new(None));
        let seen = quit_at.clone();
        let server = Server::start(move |req, closer| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/token") => Reply::ok(r#"{"token":"t0k3n"}"#),
            ("POST", "/api/quit") => {
                *seen.lock().unwrap() = Some(Instant::now());
                closer.close_in(Duration::from_millis(1500));
                Reply::ok(r#"{"ok":true}"#)
            }
            _ => Reply::status(404, ""),
        });
        let root = tempfile::tempdir().unwrap();

        // Act
        let result = quit_within(root.path(), server.port, Duration::from_secs(20));
        let returned = Instant::now();

        // Assert
        assert_eq!(result, Ok(()));
        let quit = server.requests().into_iter().find(|r| r.method == "POST").expect("a POST");
        assert_eq!(quit.path, "/api/quit");
        assert_eq!(quit.header("x-api-token"), Some("t0k3n"));
        assert_eq!(quit.header("host"), Some(format!("127.0.0.1:{}", server.port).as_str()));
        assert_eq!(quit.header("origin"), None, "the control process refuses any Origin");
        let posted = quit_at.lock().unwrap().expect("the quit arrived");
        assert!(returned.duration_since(posted) >= Duration::from_millis(1400), "returned before the port closed");
        assert!(!port_open(server.port));
    }

    #[test]
    fn a_quit_refused_with_409_gives_the_installs_own_reason() {
        // Arrange
        let server = Server::start(|req, _| match req.path.as_str() {
            "/api/token" => Reply::ok(r#"{"token":"t0k3n"}"#),
            _ => Reply::status(409, r#"{"error":"An update is running. Try again when it is done."}"#),
        });
        let root = tempfile::tempdir().unwrap();

        // Act
        let result = quit_within(root.path(), server.port, Duration::from_secs(20));

        // Assert
        assert_eq!(result, Err("An update is running. Try again when it is done.".to_string()));
        assert!(port_open(server.port), "the install still runs");
    }

    #[test]
    fn a_control_process_that_does_not_close_its_port_did_not_stop() {
        // Arrange
        let server = Server::start(|req, _| match req.path.as_str() {
            "/api/token" => Reply::ok(r#"{"token":"t0k3n"}"#),
            _ => Reply::ok(r#"{"ok":true}"#),
        });
        let root = tempfile::tempdir().unwrap();

        // Act
        let result = quit_within(root.path(), server.port, Duration::from_millis(800));

        // Assert
        assert_eq!(result, Err(DID_NOT_STOP.to_string()));
    }

    #[test]
    fn nothing_on_the_port_is_nothing_to_quit() {
        // Arrange
        let (root, port) = (tempfile::tempdir().unwrap(), free_port());

        // Act
        let result = quit_within(root.path(), port, Duration::from_secs(20));

        // Assert
        assert_eq!(result, Ok(()));
    }

    #[cfg(windows)]
    #[test]
    fn the_quit_event_is_signalled_only_when_the_app_made_it() {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{CreateEventW, OpenEventW, WaitForSingleObject, EVENT_MODIFY_STATE};
        let wide = |name: &str| name.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        // Arrange: one install with no app, and one whose app made its event
        let (without_app, with_app) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let absent = wide(&instance::names(Some(without_app.path())).quit);
        let present = wide(&instance::names(Some(with_app.path())).quit);
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, present.as_ptr()) };
        assert!(!event.is_null());

        // Act
        signal_quit(without_app.path());
        signal_quit(with_app.path());

        // Assert
        let made = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, absent.as_ptr()) };
        assert!(made.is_null(), "no event was made for an install with no app");
        assert_eq!(unsafe { WaitForSingleObject(event, 0) }, WAIT_OBJECT_0, "the app's event was set");
        unsafe { CloseHandle(event) };
    }
}
