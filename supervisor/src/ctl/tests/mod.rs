use super::*;
use crate::*;
use crate::ctl::ring::saved_playlist_json;
use std::process::Stdio;

mod cache;
mod control;
mod encoder;
mod feeders;
mod reload;
mod ring;
mod status;
mod tick;
mod youtube;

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

fn exited_child() -> Child {
    procs::command("cmd").args(["/c", "exit 1"]).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap()
}

fn entries(ids: &[&str]) -> Result<Vec<Entry>, String> {
    Ok(ids.iter().map(|id| Entry { id: id.to_string(), title: id.to_string(), duration: Some(100.0) }).collect())
}

/// Sends a control through the loop's message handler, as the HTTP API does.
fn send_control(ctl: &mut Ctl, cmd: &str, index: Option<i64>, id: Option<&str>) -> Result<Value, String> {
    let (reply, rx) = channel();
    ctl.handle(Msg::Control { cmd: cmd.into(), index, id: id.map(String::from), reason: None, reply });
    rx.recv().unwrap()
}

/// (level, kind) of every event the test control loop logged.
fn events(ctl: &Ctl) -> Vec<(String, String)> {
    let file = std::fs::read_dir(&ctl.logs.dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("supervisor-events-"));
    file.map_or(String::new(), |f| std::fs::read_to_string(f.path()).unwrap()).lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).map(|v| (v["level"].as_str().unwrap().to_string(), v["kind"].as_str().unwrap().to_string())).collect()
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

fn save_playlist(ctl: &Ctl, id: &str, ids: &[&str]) {
    ctl.logs.write("playlist.json", &saved_playlist_json(id, &entries(ids).unwrap()));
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

/// What the control process would send back after reading `v` through the shared types.
fn through_common<T: serde::de::DeserializeOwned + serde::Serialize>(v: &Value) -> Value {
    serde_json::to_value(serde_json::from_value::<T>(v.clone()).unwrap()).unwrap()
}
