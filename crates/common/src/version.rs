//! The build's version: the workspace version, or `STREAMLOOP_BUILD_VERSION` when it was set at build time. And how
//! two version strings compare.

use std::cmp::Ordering;

pub const VERSION: &str = env!("STREAMLOOP_VERSION");

pub fn strip_v(s: &str) -> &str {
    s.strip_prefix('v').unwrap_or(s)
}

/// JavaScript's `Number()` for a version segment: blank is 0, anything not a number is `None` (NaN).
pub fn js_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    t.parse::<f64>().ok().filter(|n| !n.is_nan())
}

/// Numeric X.Y.Z compare. A suffixed version such as `3.0.0-dev` or `3.3.0-rc.1` sorts below its release, a
/// missing segment counts as 0, and a segment that is not a number compares equal to anything. Two different
/// suffixes on the same numbers compare equal, as the updater's recorded fixtures hold, so `3.3.0-rc.1` and
/// `3.3.0-rc.2` are Equal; a caller that must tell two such builds apart also compares the strings.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    fn split(v: &str) -> (Vec<Option<f64>>, bool) {
        let mut halves = strip_v(v).splitn(2, '-');
        let core = halves.next().unwrap_or("");
        (core.split('.').map(js_number).collect(), halves.next().is_some())
    }
    let (pa, suffix_a) = split(a);
    let (pb, suffix_b) = split(b);
    for i in 0..pa.len().max(pb.len()) {
        let na = pa.get(i).copied().unwrap_or(Some(0.0));
        let nb = pb.get(i).copied().unwrap_or(Some(0.0));
        if let (Some(x), Some(y)) = (na, nb) {
            if x > y {
                return Ordering::Greater;
            }
            if x < y {
                return Ordering::Less;
            }
        }
    }
    match (suffix_a, suffix_b) {
        (false, true) => Ordering::Greater,
        (true, false) => Ordering::Less,
        _ => Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_not_empty() {
        assert!(!VERSION.is_empty());
    }

    #[test]
    fn compare_versions_finds_equal_versions_equal() {
        assert_eq!(compare_versions("1.0.0", "1.0.0"), Ordering::Equal);
    }

    #[test]
    fn compare_versions_orders_major_minor_and_patch() {
        assert_eq!(compare_versions("2.0.0", "1.0.0"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0", "2.0.0"), Ordering::Less);
        assert_eq!(compare_versions("1.2.0", "1.1.0"), Ordering::Greater);
        assert_eq!(compare_versions("1.1.0", "1.2.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0.2", "1.0.1"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.1", "1.0.2"), Ordering::Less);
    }

    #[test]
    fn compare_versions_ignores_a_leading_v() {
        assert_eq!(compare_versions("v1.2.0", "1.2.0"), Ordering::Equal);
        assert_eq!(compare_versions("v2.0.0", "v1.0.0"), Ordering::Greater);
    }

    #[test]
    fn compare_versions_counts_a_missing_segment_as_zero() {
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0.1", "1.0"), Ordering::Greater);
        assert_eq!(compare_versions("1.0", "1.0.1"), Ordering::Less);
    }

    #[test]
    fn compare_versions_compares_numbers_not_text() {
        assert_eq!(compare_versions("1.10.0", "1.9.0"), Ordering::Greater);
        assert_eq!(compare_versions("1.2.10", "1.2.9"), Ordering::Greater);
    }

    #[test]
    fn a_dev_build_sorts_below_its_release() {
        assert_eq!(compare_versions("v3.0.0", "3.0.0-dev"), Ordering::Greater);
        assert_eq!(compare_versions("3.0.0-dev", "3.0.0"), Ordering::Less);
        assert_eq!(compare_versions("3.0.0-dev", "3.0.0-dev"), Ordering::Equal);
        assert_eq!(compare_versions("3.0.1-dev", "3.0.0"), Ordering::Greater);
    }

    #[test]
    fn a_release_candidate_sorts_below_its_release_and_above_the_release_before() {
        assert_eq!(compare_versions("3.3.0-rc.1", "3.3.0"), Ordering::Less);
        assert_eq!(compare_versions("3.3.0", "3.3.0-rc.2"), Ordering::Greater);
        assert_eq!(compare_versions("3.3.0-rc.9", "3.2.9"), Ordering::Greater);
        assert_eq!(compare_versions("3.3.0-rc.1", "3.3.0-rc.1"), Ordering::Equal);
    }
}
