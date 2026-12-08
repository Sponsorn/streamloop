//! Which URLs a download may come from: GitHub's release hosts over https, or under the test switch only
//! `http://127.0.0.1:<port>`. The updater and the installer share these rules.

pub const ALLOWED_DOWNLOAD_HOSTS: [&str; 2] = ["github.com", "objects.githubusercontent.com"];

/// GitHub sends release downloads on to release-assets.githubusercontent.com, and API answers may move within the API.
pub const REDIRECT_HOSTS: [&str; 4] = ["github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com", "api.github.com"];

/// Where a download may start: a release asset on `github.com` or `objects.githubusercontent.com`, or under the
/// test switch (`test_releases`) only a local test server.
pub fn download_allowed(url: &str, test_releases: bool) -> bool {
    url_allowed(url, &ALLOWED_DOWNLOAD_HOSTS, test_releases)
}

/// A URL a release or its manifest names: one a download may start from, with no `.` or `..` in its path.
pub fn url_is_plain(url: &str, test_releases: bool) -> bool {
    download_allowed(url, test_releases) && !has_dot_segment(url)
}

/// Where a download may be sent on to.
pub fn redirect_allowed(url: &str, test_releases: bool) -> bool {
    url_allowed(url, &REDIRECT_HOSTS, test_releases)
}

/// True when a path segment of the URL is `.` or `..` (or their percent-encoded forms), which a server may resolve
/// to somewhere else than the URL's text says.
pub fn has_dot_segment(url: &str) -> bool {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let Some(slash) = after_scheme.find(['/', '?', '#']) else { return false };
    let rest = &after_scheme[slash..];
    let path = rest.split(['?', '#']).next().unwrap_or("");
    path.split('/').any(|segment| {
        let lower = segment.to_ascii_lowercase();
        matches!(lower.as_str(), "." | ".." | "%2e" | "%2e." | ".%2e" | "%2e%2e")
    })
}

fn url_allowed(url: &str, hosts: &[&str], test_hook: bool) -> bool {
    // The url crate reads a backslash as a slash, so one anywhere can hide a `..` from the checks here.
    if url.contains('\\') {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains(['@', '\\', '[', ']']) || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let host = host.to_ascii_lowercase();
    let scheme = scheme.to_ascii_lowercase();
    if test_hook {
        return scheme == "http" && host == "127.0.0.1" && port.is_some_and(|p| p.parse::<u16>().is_ok());
    }
    let default_https_port = port.is_none_or(|p| p == "443");
    scheme == "https" && default_https_port && hosts.contains(&host.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_start_only_on_githubs_release_hosts_over_https() {
        // Arrange
        let allowed = ["https://github.com/a/b", "https://objects.githubusercontent.com/a", "https://GitHub.com/a"];
        let refused = [
            "http://github.com/a",
            "https://example.com/a",
            "https://github.com.evil.example/a",
            "https://github.com@evil.example/a",
            "https://evil.example\\@github.com/a",
            "https://api.github.com/a",
            "http://127.0.0.1:8791/a",
            "github.com/a",
            "https://github.com:8443/a",
            "https://github.com/a/b\\..\\c",
        ];
        // Act and assert
        for url in allowed {
            assert!(download_allowed(url, false), "{url}");
        }
        for url in refused {
            assert!(!download_allowed(url, false), "{url}");
        }
    }

    #[test]
    fn redirects_may_also_go_to_the_release_asset_and_api_hosts() {
        assert!(redirect_allowed("https://release-assets.githubusercontent.com/a", false));
        assert!(redirect_allowed("https://api.github.com/a", false));
        assert!(!redirect_allowed("https://example.com/a", false));
    }

    #[test]
    fn the_test_switch_allows_only_a_local_http_server_with_a_port() {
        assert!(download_allowed("http://127.0.0.1:8791/a", true));
        assert!(redirect_allowed("http://127.0.0.1:8791/a", true));
        assert!(!download_allowed("http://127.0.0.1/a", true));
        assert!(!download_allowed("https://127.0.0.1:8791/a", true));
        assert!(!download_allowed("https://github.com/a", true));
        assert!(!download_allowed("http://localhost:8791/a", true));
        assert!(!download_allowed("http://127.0.0.1:8791@evil.example/a", true));
    }

    #[test]
    fn a_plain_url_is_an_allowed_download_with_no_dot_segment() {
        assert!(url_is_plain("https://github.com/Sponsorn/streamloop/releases/download/v3.3.0/ffmpeg-8.0.exe", false));
        assert!(url_is_plain("http://127.0.0.1:8791/ffmpeg-8.0.exe", true));
        assert!(!url_is_plain("https://github.com/a/../b", false));
        assert!(!url_is_plain("http://127.0.0.1:8791/a/%2e%2e/b", true));
        assert!(!url_is_plain("https://example.com/a", false));
        assert!(!url_is_plain("https://github.com/a", true));
    }

    #[test]
    fn dot_segments_are_found_in_the_path_only() {
        assert!(has_dot_segment("https://github.com/a/../b"));
        assert!(has_dot_segment("https://github.com/a/./b"));
        assert!(has_dot_segment("https://github.com/a/%2e%2E/b"));
        assert!(!has_dot_segment("https://github.com/a/b.exe?x=../y"));
        assert!(!has_dot_segment("https://github.com/a/v3.3.0/ffmpeg-8.0.exe"));
        assert!(!has_dot_segment("https://github.com"));
    }
}
