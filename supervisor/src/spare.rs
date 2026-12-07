//! The spare URL kept for the video on air, and when the next one is resolved.

use crate::rules;
use crate::ytdlp::Resolved;
use std::time::{Duration, Instant};

/// A second resolved URL for the video on air, so a retry skips yt-dlp and the site's wait.
pub(crate) struct Spare {
    pub(crate) index: usize,
    pub(crate) id: String,
    pub(crate) r: Resolved,
    pub(crate) at: Instant,
}

/// When a URL expires: the dev `--url-ttl-s` counted from the resolve, else the URL's own.
pub(crate) fn expire_of(r: &Resolved, at: Instant, ttl: Option<u64>, now_s: u64) -> Option<u64> {
    ttl.map(|t| now_s - at.elapsed().as_secs() + t).or(r.expire)
}

/// Takes the spare out; returns it only for this exact video and outside the refresh margin.
fn take_spare(spare: &mut Option<Spare>, index: usize, id: &str, now_s: u64, margin_s: u64, ttl: Option<u64>) -> Option<Resolved> {
    let s = spare.take()?;
    let expire = expire_of(&s.r, s.at, ttl, now_s)?;
    (s.id == id && rules::spare_usable(s.index, index, expire, now_s, margin_s)).then_some(s.r)
}

/// A retry's spare, if usable. Using it makes the next spare due at once, so a second
/// failure is fast too (a video gets at most two retries, which bounds this).
#[allow(clippy::too_many_arguments)]
pub(crate) fn retry_spare(slot: &mut Option<Spare>, due: &mut Option<(usize, Instant)>, index: usize, id: &str, now_s: u64, margin_s: u64, ttl: Option<u64>, now: Instant) -> Option<Resolved> {
    let r = take_spare(slot, index, id, now_s, margin_s, ttl)?;
    *due = Some((index, now));
    Some(r)
}

/// Push the next spare resolve for `index` a full `SPARE_AFTER_S` away.
pub(crate) fn delay_spare(due: &mut Option<(usize, Instant)>, index: usize, now: Instant) {
    if let Some((_, at)) = due.as_mut().filter(|(i, _)| *i == index) {
        *at = now + Duration::from_secs_f64(rules::SPARE_AFTER_S);
    }
}

/// Keep an arrived spare. The next one waits a full interval even when this one is already
/// inside the refresh margin, or it would be resolved again at every free slot.
pub(crate) fn store_spare(slot: &mut Option<Spare>, due: &mut Option<(usize, Instant)>, spare: Spare, now: Instant) {
    delay_spare(due, spare.index, now);
    *slot = Some(spare);
}

/// Whether the video `index` on air from its URL needs a spare resolve now.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spare_wanted(due: Option<(usize, Instant)>, index: usize, now: Instant, spare: Option<&Spare>, id: &str, now_s: u64, ttl: Option<u64>, margin_s: u64) -> bool {
    if due.is_none_or(|(i, at)| i != index || now < at) {
        return false;
    }
    // A spare with no known expiry is kept unused rather than resolved again every 5 s.
    spare.is_none_or(|s| s.index != index || s.id != id || expire_of(&s.r, s.at, ttl, now_s).is_some_and(|e| rules::refresh_due(now_s, e, margin_s)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spare(index: usize, id: &str, expire: Option<u64>) -> Option<Spare> {
        let r = Resolved { video: "v".into(), audio: "a".into(), headers: String::new(), duration: None, bytes: None, expire, available_at: None };
        Some(Spare { index, id: id.into(), r, at: Instant::now() })
    }

    #[test]
    fn a_spare_arriving_inside_the_refresh_margin_is_not_resolved_again_before_the_interval() {
        let t0 = Instant::now();
        let mut due = Some((4, t0));
        let mut slot = None;

        store_spare(&mut slot, &mut due, spare(4, "abc", Some(2800)).unwrap(), t0);

        let ask = |after: f64| spare_wanted(due, 4, t0 + Duration::from_secs_f64(after), slot.as_ref(), "abc", 1000, None, 1800);
        assert!(!ask(5.0), "asked again at the next free slot");
        assert!(!ask(rules::SPARE_AFTER_S - 1.0));
        assert!(ask(rules::SPARE_AFTER_S + 1.0), "an expiring spare is replaced after the interval");
    }

    #[test]
    fn a_retry_that_used_the_spare_asks_for_the_next_one_at_once() {
        let t0 = Instant::now();
        let mut due = Some((4, t0));
        let mut slot = None;
        store_spare(&mut slot, &mut due, spare(4, "abc", Some(10_000)).unwrap(), t0);
        let t1 = t0 + Duration::from_secs(10);

        let used = retry_spare(&mut slot, &mut due, 4, "abc", 1000, 1800, None, t1);

        assert!(used.is_some());
        assert!(spare_wanted(due, 4, t1, slot.as_ref(), "abc", 1000, None, 1800), "no spare asked for after the retry used it");
    }

    #[test]
    fn a_retry_uses_the_spare_for_its_own_video() {
        let mut s = spare(4, "abc", Some(10_000));

        let taken = take_spare(&mut s, 4, "abc", 1000, 1800, None);

        assert!(taken.is_some());
        assert!(s.is_none(), "a used spare is gone");
    }

    #[test]
    fn a_retry_never_uses_another_videos_spare() {
        // Another index, and the same index after a playlist switch (another id).
        let mut other_index = spare(3, "abc", Some(10_000));
        let mut other_id = spare(4, "old", Some(10_000));

        assert!(take_spare(&mut other_index, 4, "abc", 1000, 1800, None).is_none());
        assert!(take_spare(&mut other_id, 4, "abc", 1000, 1800, None).is_none());
        assert!(other_index.is_none() && other_id.is_none(), "an unusable spare is dropped");
    }

    #[test]
    fn a_retry_never_uses_an_expired_or_expiring_spare() {
        let mut expired = spare(4, "abc", Some(900));
        let mut in_margin = spare(4, "abc", Some(2800));
        let mut unknown = spare(4, "abc", None);
        let mut ttl_expired = spare(4, "abc", Some(10_000));

        assert!(take_spare(&mut expired, 4, "abc", 1000, 1800, None).is_none());
        assert!(take_spare(&mut in_margin, 4, "abc", 1000, 1800, None).is_none());
        assert!(take_spare(&mut unknown, 4, "abc", 1000, 1800, None).is_none());
        assert!(take_spare(&mut ttl_expired, 4, "abc", 1000, 1800, Some(60)).is_none(), "the dev TTL wins over the URL's expiry");
    }
}
