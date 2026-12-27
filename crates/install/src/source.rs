//! Where an install gets its release: the signed manifest with its signature, and each part's bytes. `GithubSource`
//! asks GitHub for the release tagged with the exe's own version. `TestSource`, for test runs only, reads the release
//! list `STREAMLOOP_TEST_RELEASES` names and downloads only from `http://127.0.0.1:<port>/`. A source never names the
//! key the manifest is checked against: the install picks it.

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use reqwest::blocking::{Client, Response};
use serde::Deserialize;
use streamloop_common::github::{self, url_is_plain};
use streamloop_common::manifest;
use streamloop_common::version::VERSION;

/// Test runs only: a JSON file in GitHub's release-list shape that replaces GitHub.
pub const TEST_RELEASES_VAR: &str = "STREAMLOOP_TEST_RELEASES";
/// Test runs only: the public key (base64) a test release is signed with, read only beside `TEST_RELEASES_VAR`.
pub const TEST_RELEASE_KEY_VAR: &str = "STREAMLOOP_TEST_RELEASE_KEY";
const RELEASE_BY_TAG: &str = "https://api.github.com/repos/Sponsorn/streamloop/releases/tags/v";
const API_TIMEOUT: Duration = Duration::from_secs(10);
/// A download that gets nothing from the server for this long has stopped.
const DOWNLOAD_STALL: Duration = Duration::from_secs(60);
/// A manifest or a signature is a few KB, and a release's own description not much more.
const SMALL_MAX: u64 = 1024 * 1024;
const CHUNK: usize = 64 * 1024;

#[derive(Debug)]
pub enum SourceError {
    /// No answer, a timeout, an HTTP error or a connection that broke off: a later try may work.
    Stopped(String),
    /// The release, or an asset it must carry, is not there, or a URL is not one a download may come from.
    Refused(String),
    /// What arrived could not be written.
    Write(io::Error),
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceError::Stopped(why) => write!(f, "the download stopped: {why}"),
            SourceError::Refused(why) => write!(f, "refused: {why}"),
            SourceError::Write(e) => write!(f, "could not write what arrived: {e}"),
        }
    }
}

pub trait ReleaseSource {
    /// The manifest of the release tagged `v{version}`, as its exact bytes, and its signature as text.
    fn manifest(&self, version: &str) -> Result<(Vec<u8>, String), SourceError>;
    /// Streams the file at `url` into `to`, calling `progress` with the bytes received so far; returns their count.
    fn download(&self, url: &str, to: &mut dyn Write, progress: &mut dyn FnMut(u64)) -> Result<u64, SourceError>;
}

/// The release list `STREAMLOOP_TEST_RELEASES` names, which makes a run a test run.
pub(crate) fn test_release_list() -> Option<PathBuf> {
    std::env::var_os(TEST_RELEASES_VAR).filter(|v| !v.is_empty()).map(PathBuf::from)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Release {
    tag_name: String,
    draft: bool,
    assets: Vec<Asset>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// The URLs of the manifest and of its signature in `release`, each one a download may come from.
fn manifest_urls(release: &Release, version: &str, test: bool) -> Result<(String, String), SourceError> {
    let find = |name: String| {
        let url = release.assets.iter().find(|a| a.name == name).map(|a| a.browser_download_url.clone());
        url.ok_or_else(|| SourceError::Refused(format!("v{version} has no {name}")))
    };
    let urls = (find(manifest::manifest_name(version))?, find(manifest::signature_name(version))?);
    for url in [&urls.0, &urls.1] {
        if !url_is_plain(url, test) {
            return Err(SourceError::Refused(format!("not an allowed download: {url}")));
        }
    }
    Ok(urls)
}

/// The HTTP side both sources share. A redirect is followed only to a host `github::redirect_allowed` takes.
struct Fetcher {
    /// The API's client and the downloads' client, or why they could not be made.
    clients: Result<(Client, Client), String>,
    test: bool,
}

impl Fetcher {
    fn new(test: bool) -> Fetcher {
        // reqwest's blocking client applies its timeout to the answer's head and to each read of the body, so the
        // downloads' one ends a stalled connection without cutting a long download short.
        let build = |timeout: Duration| {
            let policy = reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 10 {
                    attempt.error("too many redirects")
                } else if github::redirect_allowed(attempt.url().as_str(), test) {
                    attempt.follow()
                } else {
                    let refused = format!("refused a redirect to {}", attempt.url());
                    attempt.error(refused)
                }
            });
            let builder = Client::builder().user_agent(format!("streamloop/{VERSION}")).timeout(timeout).redirect(policy);
            let builder = if test { builder.no_proxy() } else { builder };
            builder.build()
        };
        let clients = build(API_TIMEOUT).and_then(|api| Ok((api, build(DOWNLOAD_STALL)?))).map_err(|e| full_cause(&e));
        Fetcher { clients, test }
    }

    /// A client that could not be made, such as a TLS setup that failed, is a download that did not start.
    fn clients(&self) -> Result<&(Client, Client), SourceError> {
        self.clients.as_ref().map_err(|e| SourceError::Stopped(format!("the connection could not be set up: {e}")))
    }

    /// A body of at most 1 MiB.
    fn small(&self, url: &str, accept: Option<&str>) -> Result<Vec<u8>, SourceError> {
        let mut request = self.clients()?.0.get(url);
        if let Some(accept) = accept {
            request = request.header("Accept", accept);
        }
        let response = checked(request.send().map_err(send_error)?)?;
        let too_large = || SourceError::Refused(format!("{url} is larger than 1 MiB"));
        if response.content_length().is_some_and(|n| n > SMALL_MAX) {
            return Err(too_large());
        }
        let mut body = Vec::new();
        response.take(SMALL_MAX + 1).read_to_end(&mut body).map_err(|e| SourceError::Stopped(full_cause(&e)))?;
        if body.len() as u64 > SMALL_MAX {
            return Err(too_large());
        }
        Ok(body)
    }

    fn manifest_at(&self, manifest_url: &str, signature_url: &str) -> Result<(Vec<u8>, String), SourceError> {
        let signature = self.small(signature_url, None)?;
        let bytes = self.small(manifest_url, None)?;
        Ok((bytes, String::from_utf8_lossy(&signature).into_owned()))
    }

    fn download(&self, url: &str, to: &mut dyn Write, progress: &mut dyn FnMut(u64)) -> Result<u64, SourceError> {
        if !url_is_plain(url, self.test) {
            return Err(SourceError::Refused(format!("not an allowed download: {url}")));
        }
        let mut response = checked(self.clients()?.1.get(url).send().map_err(send_error)?)?;
        let mut buf = vec![0; CHUNK];
        let mut total = 0u64;
        loop {
            let n = match response.read(&mut buf) {
                Ok(0) => return Ok(total),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(SourceError::Stopped(full_cause(&e))),
            };
            to.write_all(&buf[..n]).map_err(SourceError::Write)?;
            total += n as u64;
            progress(total);
        }
    }
}

/// A 404 says the file is not there; any other answer but 2xx is a download that did not go through.
fn checked(response: Response) -> Result<Response, SourceError> {
    let status = response.status();
    let url = without_queries(response.url().as_str());
    if status.is_success() {
        Ok(response)
    } else if status.as_u16() == 404 {
        Err(SourceError::Refused(format!("{url} is not there (HTTP 404)")))
    } else {
        Err(SourceError::Stopped(format!("HTTP {} from {url}", status.as_u16())))
    }
}

/// A refused redirect sends the download somewhere it may not come from; anything else is the network.
fn send_error(e: reqwest::Error) -> SourceError {
    if e.is_redirect() {
        SourceError::Refused(full_cause(&e))
    } else {
        SourceError::Stopped(full_cause(&e))
    }
}

/// `e` and every cause under it, for the log: reqwest's own line names only the URL. A cause its parent already
/// quotes is left out.
fn full_cause(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(e) = cause {
        let line = e.to_string();
        if !text.contains(&line) {
            text = format!("{text}: {line}");
        }
        cause = e.source();
    }
    without_queries(&text)
}

/// `text` with every URL in it cut before its `?` or `#`: GitHub sends a download on to a URL whose query is a
/// signature that lets anyone fetch it.
fn without_queries(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let url_end = rest[at..].find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'')).map_or(rest.len(), |n| at + n);
        let url = &rest[..url_end];
        out.push_str(&url[..url[at..].find(['?', '#']).map_or(url.len(), |n| at + n)]);
        rest = &rest[url_end..];
    }
    out + rest
}

/// GitHub's release tagged `v{version}`: the asset list comes from GitHub's API, the assets from its release hosts.
pub struct GithubSource {
    fetch: Fetcher,
}

impl GithubSource {
    pub fn new() -> GithubSource {
        GithubSource { fetch: Fetcher::new(false) }
    }
}

impl Default for GithubSource {
    fn default() -> Self {
        GithubSource::new()
    }
}

/// `https://api.github.com/repos/Sponsorn/streamloop/releases/tags/v{version}`.
pub fn release_url(version: &str) -> String {
    format!("{RELEASE_BY_TAG}{version}")
}

impl ReleaseSource for GithubSource {
    fn manifest(&self, version: &str) -> Result<(Vec<u8>, String), SourceError> {
        let body = self.fetch.small(&release_url(version), Some("application/vnd.github+json"))?;
        let release: Release = serde_json::from_slice(&body).map_err(|e| SourceError::Refused(format!("GitHub sent a release that could not be read: {e}")))?;
        if release.draft || release.tag_name != format!("v{version}") {
            return Err(SourceError::Refused(format!("GitHub has no published release tagged v{version}")));
        }
        let (manifest_url, signature_url) = manifest_urls(&release, version, false)?;
        self.fetch.manifest_at(&manifest_url, &signature_url)
    }

    fn download(&self, url: &str, to: &mut dyn Write, progress: &mut dyn FnMut(u64)) -> Result<u64, SourceError> {
        self.fetch.download(url, to, progress)
    }
}

/// A test run's release list, with downloads only from 127.0.0.1.
pub struct TestSource {
    list: PathBuf,
    fetch: Fetcher,
}

impl TestSource {
    pub(crate) fn new(list: PathBuf) -> TestSource {
        TestSource { list, fetch: Fetcher::new(true) }
    }
}

impl ReleaseSource for TestSource {
    fn manifest(&self, version: &str) -> Result<(Vec<u8>, String), SourceError> {
        let text = std::fs::read_to_string(&self.list).map_err(|e| SourceError::Refused(format!("could not read {}: {e}", self.list.display())))?;
        let releases: Vec<Release> =
            serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| SourceError::Refused(format!("{} is not a release list: {e}", self.list.display())))?;
        let tag = format!("v{version}");
        let release = releases.iter().find(|r| !r.draft && r.tag_name == tag).ok_or_else(|| SourceError::Refused(format!("no release is tagged {tag}")))?;
        let (manifest_url, signature_url) = manifest_urls(release, version, true)?;
        self.fetch.manifest_at(&manifest_url, &signature_url)
    }

    fn download(&self, url: &str, to: &mut dyn Write, progress: &mut dyn FnMut(u64)) -> Result<u64, SourceError> {
        self.fetch.download(url, to, progress)
    }
}

/// `TestSource` while `STREAMLOOP_TEST_RELEASES` names a release list, else `GithubSource`.
pub fn from_env() -> Box<dyn ReleaseSource> {
    match test_release_list() {
        Some(list) => Box::new(TestSource::new(list)),
        None => Box::new(GithubSource::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, Server};

    /// A release list in a temp folder naming `v3.3.0`'s manifest and signature at the given URLs.
    fn release_list(dir: &tempfile::TempDir, manifest_url: &str, signature_url: &str) -> PathBuf {
        let list = serde_json::json!([
            { "tag_name": "v3.2.2", "draft": false, "assets": [] },
            { "tag_name": "v3.3.0", "draft": false, "assets": [
                { "name": "streamloop-v3.3.0.exe", "browser_download_url": "http://127.0.0.1:1/streamloop-v3.3.0.exe" },
                { "name": "streamloop-v3.3.0.json", "browser_download_url": manifest_url },
                { "name": "streamloop-v3.3.0.json.sig", "browser_download_url": signature_url },
            ] },
        ]);
        let path = dir.path().join("releases.json");
        std::fs::write(&path, list.to_string()).unwrap();
        path
    }

    fn manifest_server() -> Server {
        Server::start(|req, _| match req.path.as_str() {
            "/streamloop-v3.3.0.json" => Reply::ok(&b"{\"version\":\"3.3.0\"}\n"[..]),
            "/streamloop-v3.3.0.json.sig" => Reply::ok("c2lnbmF0dXJl\n"),
            "/big.json" => Reply::ok(vec![b' '; 1024 * 1024 + 1]),
            _ => Reply::status(404, ""),
        })
    }

    #[test]
    fn the_test_source_fetches_the_manifest_and_signature_its_release_list_names() {
        // Arrange
        let (dir, server) = (tempfile::tempdir().unwrap(), manifest_server());
        let list = release_list(&dir, &server.url("/streamloop-v3.3.0.json"), &server.url("/streamloop-v3.3.0.json.sig"));
        let source = TestSource::new(list);

        // Act
        let (bytes, signature) = source.manifest("3.3.0").unwrap();

        // Assert
        assert_eq!(bytes, b"{\"version\":\"3.3.0\"}\n", "the exact bytes, which the signature covers");
        assert_eq!(signature, "c2lnbmF0dXJl\n");
        let paths: Vec<String> = server.requests().iter().map(|r| r.path.clone()).collect();
        assert_eq!(paths, ["/streamloop-v3.3.0.json.sig", "/streamloop-v3.3.0.json"]);
    }

    #[test]
    fn the_test_source_refuses_assets_that_are_not_on_the_local_test_server() {
        // Arrange
        let (dir, server) = (tempfile::tempdir().unwrap(), manifest_server());
        let list = release_list(&dir, "https://github.com/Sponsorn/streamloop/releases/download/v3.3.0/streamloop-v3.3.0.json", &server.url("/streamloop-v3.3.0.json.sig"));
        let source = TestSource::new(list);

        // Act
        let result = source.manifest("3.3.0");

        // Assert
        assert!(matches!(result, Err(SourceError::Refused(_))), "{result:?}");
        assert!(server.requests().is_empty(), "nothing was fetched");
    }

    #[test]
    fn a_version_the_release_list_does_not_tag_is_refused() {
        // Arrange
        let (dir, server) = (tempfile::tempdir().unwrap(), manifest_server());
        let list = release_list(&dir, &server.url("/streamloop-v3.3.0.json"), &server.url("/streamloop-v3.3.0.json.sig"));
        let source = TestSource::new(list);

        // Act
        let result = source.manifest("3.3.1");

        // Assert
        assert!(matches!(result, Err(SourceError::Refused(_))), "{result:?}");
    }

    #[test]
    fn a_manifest_over_1_mib_is_refused() {
        // Arrange
        let (dir, server) = (tempfile::tempdir().unwrap(), manifest_server());
        let list = release_list(&dir, &server.url("/big.json"), &server.url("/streamloop-v3.3.0.json.sig"));
        let source = TestSource::new(list);

        // Act
        let result = source.manifest("3.3.0");

        // Assert
        assert!(matches!(result, Err(SourceError::Refused(ref why)) if why.contains("1 MiB")), "{result:?}");
    }

    #[test]
    fn a_redirect_to_a_host_off_the_allowed_list_is_refused() {
        // Arrange: the manifest's signature and a part, each sent on to a host no download may come from
        let server = Server::start(|req, _| match req.path.as_str() {
            "/real.json" => Reply::ok("{}"),
            "/streamloop-v3.3.0.json" => Reply::redirect("/real.json"),
            _ => Reply::redirect("http://example.com/elsewhere"),
        });
        let dir = tempfile::tempdir().unwrap();
        let list = release_list(&dir, &server.url("/streamloop-v3.3.0.json"), &server.url("/streamloop-v3.3.0.json.sig"));
        let source = TestSource::new(list);

        // Act
        let manifest = source.manifest("3.3.0");
        let part = source.download(&server.url("/ffmpeg-8.0.exe"), &mut Vec::new(), &mut |_| {});
        let followed = source.fetch.small(&server.url("/streamloop-v3.3.0.json"), None);

        // Assert
        assert!(matches!(manifest, Err(SourceError::Refused(ref why)) if why.contains("example.com")), "{manifest:?}");
        assert!(matches!(part, Err(SourceError::Refused(ref why)) if why.contains("example.com")), "{part:?}");
        assert_eq!(followed.unwrap(), b"{}", "a redirect to the same test server is followed");
    }

    #[test]
    fn a_connection_that_could_not_be_set_up_is_a_download_that_stopped() {
        // Arrange: as when the TLS setup fails
        let source = TestSource { list: PathBuf::from("releases.json"), fetch: Fetcher { clients: Err("no TLS".into()), test: true } };

        // Act
        let part = source.download("http://127.0.0.1:8791/ffmpeg-8.0.exe", &mut Vec::new(), &mut |_| {});
        let small = source.fetch.small("http://127.0.0.1:8791/streamloop-v3.3.0.json", None);

        // Assert
        assert!(matches!(part, Err(SourceError::Stopped(ref why)) if why.contains("no TLS")), "{part:?}");
        assert!(matches!(small, Err(SourceError::Stopped(_))), "{small:?}");
    }

    #[test]
    fn a_download_streams_every_byte_and_reports_its_progress() {
        // Arrange
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let served = body.clone();
        let server = Server::start(move |_, _| Reply::ok(served.clone()));
        let source = TestSource::new(PathBuf::from("releases.json"));
        let (mut written, mut seen) = (Vec::new(), Vec::new());

        // Act
        let total = source.download(&server.url("/ffmpeg-8.0.exe"), &mut written, &mut |n| seen.push(n)).unwrap();

        // Assert
        assert_eq!(total, body.len() as u64);
        assert_eq!(written, body);
        assert_eq!(seen.last(), Some(&(body.len() as u64)));
        assert!(seen.windows(2).all(|w| w[0] < w[1]), "progress only grows");
    }

    #[test]
    fn a_download_the_server_breaks_off_has_stopped() {
        // Arrange
        let server = Server::start(|_, _| Reply { cut_at: Some(20_000), ..Reply::ok(vec![7; 50_000]) });
        let source = TestSource::new(PathBuf::from("releases.json"));

        // Act
        let result = source.download(&server.url("/ffmpeg-8.0.exe"), &mut Vec::new(), &mut |_| {});

        // Assert
        assert!(matches!(result, Err(SourceError::Stopped(_))), "{result:?}");
    }

    /// `http://127.0.0.1:PORT/path` where nothing listens.
    fn closed_url(path: &str) -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        format!("http://127.0.0.1:{port}{path}")
    }

    #[test]
    fn a_download_that_does_not_connect_says_what_windows_answered() {
        // Arrange
        let source = TestSource::new(PathBuf::from("releases.json"));
        let url = closed_url("/ffmpeg-8.0.exe");

        // Act
        let result = source.download(&url, &mut Vec::new(), &mut |_| {});

        // Assert
        let Err(SourceError::Stopped(why)) = result else { panic!("{result:?}") };
        assert!(why.starts_with(&format!("error sending request for url ({url})")), "{why}");
        assert!(why.contains("(os error 10061)"), "the reason under reqwest's own line: {why}");
    }

    #[test]
    fn an_error_never_carries_the_signature_of_the_url_a_download_was_sent_on_to() {
        // Arrange: GitHub sends a download on to a URL whose query lets anyone fetch it
        let closed = closed_url("/asset?sig=SECRET&jwt=SECRET#SECRET");
        let server = Server::start(move |req, _| match req.path.split('?').next().unwrap_or_default() {
            "/refused" => Reply::redirect(&closed),
            "/elsewhere" => Reply::redirect("http://example.com/asset?sig=SECRET"),
            "/broken" => Reply::redirect("/failing?sig=SECRET"),
            "/gone" => Reply::redirect("/missing?sig=SECRET"),
            "/failing" => Reply::status(500, ""),
            _ => Reply::status(404, ""),
        });
        let source = TestSource::new(PathBuf::from("releases.json"));

        // Act
        let errors = ["/refused", "/elsewhere", "/broken", "/gone"].map(|path| source.download(&server.url(path), &mut Vec::new(), &mut |_| {}).unwrap_err().to_string());

        // Assert
        for (error, path) in errors.iter().zip(["/refused", "example.com/asset", "/failing", "/missing"]) {
            assert!(!error.contains("SECRET"), "{error}");
            assert!(error.contains(path), "the URL itself stays: {error}");
        }
    }

    #[test]
    fn a_download_that_is_not_there_is_refused() {
        // Arrange
        let server = Server::start(|_, _| Reply::status(404, "Not Found"));
        let source = TestSource::new(PathBuf::from("releases.json"));

        // Act
        let result = source.download(&server.url("/ffmpeg-8.0.exe"), &mut Vec::new(), &mut |_| {});

        // Assert
        assert!(matches!(result, Err(SourceError::Refused(_))), "{result:?}");
    }

    #[test]
    fn a_failed_write_is_the_writers_error() {
        // Arrange
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(112))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let server = Server::start(|_, _| Reply::ok(vec![1; 1000]));
        let source = TestSource::new(PathBuf::from("releases.json"));

        // Act
        let result = source.download(&server.url("/ffmpeg-8.0.exe"), &mut Full, &mut |_| {});

        // Assert
        assert!(matches!(result, Err(SourceError::Write(ref e)) if e.raw_os_error() == Some(112)), "{result:?}");
    }

    #[test]
    fn the_github_source_downloads_only_from_githubs_release_hosts() {
        // Arrange: a local server the GitHub source must never reach
        let server = Server::start(|_, _| Reply::ok("bytes"));
        let source = GithubSource::new();

        // Act
        let local = source.download(&server.url("/ffmpeg-8.0.exe"), &mut Vec::new(), &mut |_| {});
        let dotted = source.download("https://github.com/Sponsorn/streamloop/releases/download/v3.3.0/../x.exe", &mut Vec::new(), &mut |_| {});
        let other = source.download("https://example.com/ffmpeg.exe", &mut Vec::new(), &mut |_| {});

        // Assert
        for result in [local, dotted, other] {
            assert!(matches!(result, Err(SourceError::Refused(_))), "{result:?}");
        }
        assert!(server.requests().is_empty());
    }

    #[test]
    fn the_github_source_asks_for_the_release_tagged_with_the_version() {
        // Act
        let url = release_url("3.3.0-rc.1");

        // Assert
        assert_eq!(url, "https://api.github.com/repos/Sponsorn/streamloop/releases/tags/v3.3.0-rc.1");
    }

    #[test]
    fn a_release_names_its_manifest_and_signature_on_githubs_hosts_only() {
        // Arrange
        let asset = |name: &str, url: &str| Asset { name: name.into(), browser_download_url: url.into() };
        let on_github = Release {
            tag_name: "v3.3.0".into(),
            draft: false,
            assets: vec![
                asset("streamloop-v3.3.0.json", "https://github.com/Sponsorn/streamloop/releases/download/v3.3.0/streamloop-v3.3.0.json"),
                asset("streamloop-v3.3.0.json.sig", "https://github.com/Sponsorn/streamloop/releases/download/v3.3.0/streamloop-v3.3.0.json.sig"),
            ],
        };
        let elsewhere = Release { assets: vec![asset("streamloop-v3.3.0.json", "https://example.com/m.json"), asset("streamloop-v3.3.0.json.sig", "https://example.com/m.sig")], ..Release::default() };
        let missing = Release { assets: vec![asset("streamloop-v3.3.0.json", "https://github.com/a/m.json")], ..Release::default() };

        // Act
        let urls = manifest_urls(&on_github, "3.3.0", false).unwrap();

        // Assert
        assert!(urls.0.ends_with("/streamloop-v3.3.0.json") && urls.1.ends_with("/streamloop-v3.3.0.json.sig"));
        assert!(matches!(manifest_urls(&elsewhere, "3.3.0", false), Err(SourceError::Refused(_))));
        assert!(matches!(manifest_urls(&missing, "3.3.0", false), Err(SourceError::Refused(_))));
    }
}
