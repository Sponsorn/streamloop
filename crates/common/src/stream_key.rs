//! The form of a Twitch stream key, `live_<user id>_<rest>`, and whether a key fits the ingest it is meant for. Only
//! Twitch's own ingest servers are held to it: another service's keys look any way they like.

pub const NOT_A_TWITCH_KEY: &str =
    "That is not a Twitch stream key. A stream key starts with live_ and a number. Copy it from Twitch again and paste the whole key.";

/// The broadcaster's user id in a Twitch stream key. `None` for any other form, such as another service's key.
pub fn user_id(key: &str) -> Option<String> {
    let (digits, rest) = key.strip_prefix("live_")?.split_once('_')?;
    let id = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && !rest.is_empty();
    id.then(|| digits.to_string())
}

/// Why `key` cannot be the key for `ingest_url`; a blank ingest is the default one, Twitch's.
pub fn problem(key: &str, ingest_url: &str) -> Option<&'static str> {
    let key = key.trim();
    let ingest = ingest_url.trim();
    let twitch = ingest.is_empty() || is_twitch_ingest(ingest);
    let fits = user_id(key).is_some() && !key.contains(char::is_whitespace);
    (twitch && !fits).then_some(NOT_A_TWITCH_KEY)
}

/// Twitch's ingest servers: `twitch.tv`, and its share of `live-video.net`, which Amazon IVS customers such as Kick
/// also stream through, each on a `<name>.global-contribute` host of its own.
fn is_twitch_ingest(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.split(':').next().unwrap_or("").to_ascii_lowercase();
    host == "twitch.tv"
        || host.ends_with(".twitch.tv")
        || host.ends_with(".contribute.live-video.net")
        || host == "ingest.global-contribute.live-video.net"
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWITCH: &str = "rtmp://live.twitch.tv/app";

    #[test]
    fn reads_the_user_id_from_a_twitch_stream_key() {
        // Arrange
        let keys = ["live_123456_abc", "live__abc", "live_12a_x", "live_123", "live_123_", "abc", ""];

        // Act
        let ids: Vec<Option<String>> = keys.iter().map(|k| user_id(k)).collect();

        // Assert
        assert_eq!(ids, vec![Some("123456".to_string()), None, None, None, None, None, None]);
    }

    #[test]
    fn a_twitch_ingest_takes_only_a_twitch_key() {
        for key in ["live_123_abc", "  live_123_abc\r\n", "live_123_abc?bandwidthtest=true"] {
            assert_eq!(problem(key, TWITCH), None, "{key:?}");
        }
        for key in ["mychannel", "live_abc", "live_123", "live_123_ab c", "rtmp://live.twitch.tv/app/live_123_abc", "https://dashboard.twitch.tv/"] {
            assert_eq!(problem(key, TWITCH), Some(NOT_A_TWITCH_KEY), "{key:?}");
        }
    }

    #[test]
    fn every_twitch_ingest_server_counts_as_twitch() {
        for ingest in [
            "",
            "  ",
            TWITCH,
            "RTMP://Live.Twitch.TV:1935/app/",
            "rtmps://live-fra.twitch.tv/app",
            "rtmp://fra05.contribute.live-video.net/app/",
            "rtmps://ingest.global-contribute.live-video.net:443/app",
        ] {
            assert_eq!(problem("mychannel", ingest), Some(NOT_A_TWITCH_KEY), "{ingest:?}");
        }
    }

    #[test]
    fn another_services_ingest_takes_any_key() {
        for ingest in [
            "rtmp://127.0.0.1:1935/live",
            "rtmp://a.rtmp.youtube.com/live2",
            // Amazon IVS, which Kick streams through, shares the domain but not the key's form.
            "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app",
            "rtmp://nottwitch.tv/app",
            "rtmp://ingest.example/live.twitch.tv",
            "not a url",
        ] {
            assert_eq!(problem("sk_us-west-2_abc", ingest), None, "{ingest:?}");
        }
    }
}
