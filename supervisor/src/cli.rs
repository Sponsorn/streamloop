//! The command line the supervisor modes share, and the settings it points them at.

use crate::config::{self, Settings};
use crate::media;
use std::path::PathBuf;
use streamloop_common::paths::Layout as Paths;
#[cfg(test)]
use serde_json::Value;

pub const PORT: u16 = 4417;
pub const TOKEN_PORT: u16 = 4416;

/// Test knobs, honoured only with --debug-faults.
#[derive(Default)]
pub struct Dev {
    pub(crate) url_ttl: Option<u64>,
    pub(crate) refresh_margin: Option<u64>,
    pub(crate) limit_rate: Option<String>,
    pub(crate) start: usize,
    pub(crate) max_videos: usize,
    pub(crate) hours: Option<f64>,
}

pub struct Args {
    pub(crate) paths: Paths,
    pub(crate) config: PathBuf,
    /// Dev override for local MediaMTX: replaces ingest and key.
    pub(crate) target: Option<String>,
    pub(crate) debug_faults: bool,
    /// Test knobs: a second supervisor beside the production one needs other ports.
    pub(crate) api_port: u16,
    pub(crate) token_port: u16,
    pub(crate) dev: Dev,
}

const DEV_FLAGS: [&str; 8] = ["url-ttl-s", "url-refresh-margin-s", "limit-rate", "start", "max-videos", "hours", "api-port", "token-port"];
const FLAGS: [&str; 5] = ["root", "config", "data", "target", "debug-faults"];

pub(crate) fn parse_args(argv: &[String]) -> Result<Args, String> {
    let opt = |name: &str| argv.iter().position(|a| a == &format!("--{name}")).and_then(|i| argv.get(i + 1)).cloned();
    let num = |name: &str| -> Result<Option<f64>, String> { opt(name).map(|v| v.parse::<f64>().map_err(|_| format!("--{name} {v}: not a number"))).transpose() };
    if let Some(a) = argv.iter().filter_map(|a| a.strip_prefix("--")).find(|a| !FLAGS.contains(a) && !DEV_FLAGS.contains(a)) {
        return Err(format!("unknown flag --{a}"));
    }
    let debug_faults = argv.iter().any(|a| a == "--debug-faults");
    if let Some(d) = DEV_FLAGS.iter().find(|d| opt(d).is_some()).filter(|_| !debug_faults) {
        return Err(format!("--{d} is a test flag and needs --debug-faults"));
    }
    let port = |name: &str, default: u16| -> Result<u16, String> { opt(name).map_or(Ok(default), |v| v.parse::<u16>().map_err(|_| format!("--{name} {v}: not a port"))) };
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let root = match opt("root") {
        Some(r) => cwd.join(r),
        // streamloop.exe sits in ROOT
        None => std::env::current_exe().ok().and_then(|e| Some(e.parent()?.to_path_buf())).ok_or("cannot find the install root; pass --root")?,
    };
    let mut paths = Paths::new(&root);
    if let Some(d) = opt("data") {
        paths.data = cwd.join(d);
    }
    Ok(Args {
        config: opt("config").map_or(paths.config.clone(), |c| cwd.join(c)),
        paths,
        target: opt("target"),
        debug_faults,
        api_port: port("api-port", PORT)?,
        token_port: port("token-port", TOKEN_PORT)?,
        dev: Dev {
            url_ttl: num("url-ttl-s")?.map(|v| v as u64),
            refresh_margin: num("url-refresh-margin-s")?.map(|v| v as u64),
            limit_rate: opt("limit-rate"),
            start: num("start")?.unwrap_or(0.0) as usize,
            max_videos: num("max-videos")?.unwrap_or(0.0) as usize,
            hours: num("hours")?,
        },
    })
}

/// Startup and POST /reload read the config the same way.
pub(crate) fn read_settings(args: &Args) -> Result<Settings, String> {
    // --target brings its own key; the protected one is not needed.
    let mut s = config::load(&args.config, &|b: &str| if args.target.is_some() { Ok(String::new()) } else { streamloop_common::secret::unprotect(b) })?;
    if let Some(t) = &args.target {
        let (ingest, key) = t.rsplit_once('/').filter(|(_, k)| !k.is_empty()).ok_or("--target must end in /<key>")?;
        (s.ingest_url, s.stream_key) = (ingest.into(), key.into());
    }
    media::encoder_args("rtmp://x/y", &s.encoder, &watchdog_cfg(&s))?;
    Ok(s)
}

pub(crate) fn watchdog_cfg(s: &Settings) -> media::WatchdogCfg {
    media::WatchdogCfg { freeze_s: s.freeze_seconds, silence_s: s.silence_seconds }
}

/// Args for a root in a fresh temp folder whose config.json is `config`. The folder goes when
/// the `TempDir` drops: bind it as `_dir`, since `_` drops it at once.
#[cfg(test)]
pub(crate) fn startup_args(name: &str, config: &Value) -> (tempfile::TempDir, Args) {
    let dir = tempfile::Builder::new().prefix(&format!("sl-startup-{name}-")).tempdir().unwrap();
    let d = dir.path().to_string_lossy().into_owned();
    let args = parse_args(&["--root".into(), d.clone(), "--data".into(), d]).unwrap();
    std::fs::create_dir_all(args.config.parent().unwrap()).unwrap();
    std::fs::write(&args.config, config.to_string()).unwrap();
    (dir, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn root_defaults_to_the_exes_folder() {
        let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();

        let args = parse_args(&[]).unwrap();

        assert_eq!(args.paths.root, exe_dir);
    }

    #[test]
    fn an_explicit_root_wins_over_the_exes_folder() {
        let args = parse_args(&["--root".into(), "R".into()]).unwrap();

        assert_eq!(args.paths.root, std::env::current_dir().unwrap().join("R"));
    }

    #[test]
    fn test_flags_need_debug_faults_and_old_flags_are_gone() {
        let args = |a: &[&str]| parse_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(args(&["--root", "x", "--hours", "1"]).err().unwrap().contains("--debug-faults"));
        assert!(args(&["--root", "x", "--port", "1"]).err().unwrap().contains("--port"));
        let a = args(&["--root", "x", "--debug-faults", "--hours", "0.5", "--data", "d"]).unwrap();
        assert_eq!(a.dev.hours, Some(0.5));
        assert!(a.paths.data.ends_with("d") && a.config.ends_with("app/config.json"));
    }

    #[test]
    fn ports_are_test_knobs_with_the_production_defaults() {
        let args = |a: &[&str]| parse_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let a = args(&["--root", "x"]).unwrap();
        assert_eq!((a.api_port, a.token_port), (4417, 4416));
        assert!(args(&["--root", "x", "--token-port", "4426"]).err().unwrap().contains("--debug-faults"));
        let b = args(&["--root", "x", "--debug-faults", "--api-port", "4427", "--token-port", "4426"]).unwrap();
        assert_eq!((b.api_port, b.token_port), (4427, 4426));
    }

    #[test]
    fn a_startup_root_is_removed_when_its_test_ends() {
        let root = {
            let (_dir, args) = startup_args("ends", &json!({"playlists": []}));
            assert!(args.config.is_file());
            args.paths.root.clone()
        };

        assert!(!root.exists(), "{} was left behind", root.display());
    }

    #[test]
    fn a_startup_root_is_removed_when_its_test_panics() {
        let mut root = std::path::PathBuf::new();

        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (_dir, args) = startup_args("panics", &json!({"playlists": []}));
            root = args.paths.root.clone();
            panic!("the test failed");
        }));

        assert!(r.is_err());
        assert!(!root.as_os_str().is_empty() && !root.exists(), "{} was left behind", root.display());
    }
}
