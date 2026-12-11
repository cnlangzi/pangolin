use super::*;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

#[test]
fn an_address_is_stored_as_an_exact_entry() {
    let mut set = CidrSet::new();
    assert_eq!(set.insert("1.2.3.4").unwrap(), "1.2.3.4");
    assert_eq!(set.len(), 1);
    assert!(set.contains(ip("1.2.3.4")));
    assert!(!set.contains(ip("1.2.3.5")));
}

#[test]
fn a_range_is_normalised() {
    let mut set = CidrSet::new();
    assert_eq!(set.insert("10.0.0.0/8").unwrap(), "10.0.0.0/8");
    assert!(set.contains(ip("10.1.2.3")));
    assert!(!set.contains(ip("11.1.2.3")));
}

#[test]
fn an_ipv6_range_is_supported() {
    let mut set = CidrSet::new();
    assert_eq!(set.insert("2001:db8::/32").unwrap(), "2001:db8::/32");
    assert!(set.contains(ip("2001:db8::1")));
    assert!(!set.contains(ip("2001:db9::1")));
}

#[test]
fn a_malformed_value_is_rejected_and_names_the_offender() {
    let mut set = CidrSet::new();
    let err = set.insert("not-an-ip").unwrap_err();
    assert!(err.contains("not-an-ip"), "{err}");
    assert!(set.is_empty());

    let err = set.insert("10.0.0.0/99").unwrap_err();
    assert!(err.contains("10.0.0.0/99"), "{err}");
    assert!(set.is_empty());
}

#[test]
fn an_empty_value_is_rejected() {
    let mut set = CidrSet::new();
    assert!(set.insert("   ").is_err());
    assert!(set.is_empty());
}

#[test]
fn the_same_entry_is_not_stored_twice() {
    let mut set = CidrSet::new();
    set.insert("10.0.0.0/8").unwrap();
    set.insert("10.0.0.0/8").unwrap();
    assert_eq!(set.len(), 1);
}

#[test]
fn longest_prefix_beats_a_shorter_one() {
    let mut set = CidrSet::new();
    set.insert("10.0.0.0/8").unwrap();
    set.insert("10.1.0.0/16").unwrap();
    assert_eq!(set.longest_prefix(ip("10.1.2.3")), Some(16));
    assert_eq!(set.longest_prefix(ip("10.2.2.3")), Some(8));
    assert_eq!(set.longest_prefix(ip("11.2.2.3")), None);
}

#[test]
fn an_exact_address_matches_with_a_full_prefix() {
    let mut set = CidrSet::new();
    set.insert("1.2.3.4").unwrap();
    assert_eq!(set.longest_prefix(ip("1.2.3.4")), Some(32));
}

#[test]
fn the_canonical_form_is_stable_and_sorted() {
    let mut set = CidrSet::new();
    set.insert("10.0.0.0/8").unwrap();
    set.insert("1.2.3.4").unwrap();
    set.insert("2001:db8::/32").unwrap();
    assert_eq!(
        set.to_cidrs(),
        vec!["1.2.3.4", "10.0.0.0/8", "2001:db8::/32"]
    );
}

#[test]
fn an_empty_set_contains_nothing() {
    let set = CidrSet::new();
    assert!(set.is_empty());
    assert_eq!(set.len(), 0);
    assert!(!set.contains(ip("1.2.3.4")));
    assert!(set.to_cidrs().is_empty());
}

/// A range whose host bits are set still covers the whole
/// interval, and keeps the text form it was written in.
///
/// The tree indexes the **masked** network address — that is the
/// interval a range covers — while the canonical text form stays
/// the one the operator wrote, because the tables key on it
/// (issue #253).
#[test]
fn a_range_written_with_host_bits_covers_the_whole_interval() {
    let mut set = CidrSet::new();
    assert_eq!(set.insert("10.0.0.1/8").unwrap(), "10.0.0.1/8");
    assert!(set.contains(ip("10.1.2.3")));
    assert!(!set.contains(ip("11.1.2.3")));
    assert_eq!(set.longest_prefix(ip("10.1.2.3")), Some(8));
    assert_eq!(set.to_cidrs(), vec!["10.0.0.1/8"]);
}

/// The longest prefix wins across a nested set of ranges, and a
/// range of the other address family never matches.
#[test]
fn the_longest_prefix_wins_across_nested_ranges() {
    let mut set = CidrSet::new();
    set.insert("10.0.0.0/8").unwrap();
    set.insert("10.1.0.0/16").unwrap();
    set.insert("10.1.2.0/24").unwrap();
    set.insert("2001:db8::/32").unwrap();
    assert_eq!(set.longest_prefix(ip("10.1.2.3")), Some(24));
    assert_eq!(set.longest_prefix(ip("10.1.3.3")), Some(16));
    assert_eq!(set.longest_prefix(ip("10.2.3.3")), Some(8));
    assert_eq!(set.longest_prefix(ip("11.2.3.3")), None);
    // An IPv4 address is never inside an IPv6 range.
    assert_eq!(set.longest_prefix("2001:db8::1".parse().unwrap()), Some(32));
    assert_eq!(set.longest_prefix("2001:db9::1".parse().unwrap()), None);
}

/// A thousand ranges, a thousand lookups: the matching must not
/// scale with the number of ranges (issue #253).
///
/// The prefix tree walks the address bit by bit, so the cost of a
/// lookup does not depend on how many ranges the set holds. The
/// budget is the one the issue names: 1000 lookups in under 10 ms
/// — two orders of magnitude above what the tree actually costs.
#[test]
fn a_thousand_ranges_are_matched_in_milliseconds() {
    let mut set = CidrSet::new();
    let mut last = String::new();
    for i in 0..1000u32 {
        last = format!("10.{}.{}.0/24", i / 256, i % 256);
        set.insert(&last).unwrap();
    }
    // The probe is inside the **last** range that was added: a
    // linear scan has to walk every range before it finds it, so
    // the measurement below is the one a linear implementation
    // cannot pass.
    let probe: IpAddr = last.replace(".0/24", ".7").parse().unwrap();

    let start = std::time::Instant::now();
    let mut matched = 0usize;
    for _ in 0..1000 {
        if set.contains(probe) {
            matched += 1;
        }
    }
    let elapsed = start.elapsed();

    assert_eq!(matched, 1000, "the probe is inside the last range");
    assert!(
        elapsed.as_millis() < 10,
        "1000 lookups over 1000 ranges took {elapsed:?} — the matching is not \
             independent of the number of ranges"
    );
}
