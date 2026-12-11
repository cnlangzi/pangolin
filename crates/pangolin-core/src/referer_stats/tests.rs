use super::*;
use crate::referer::RefererHit;

fn entry(referer_host: &str, host: &str, ts: DateTime<Utc>) -> RefererLogEntry {
    RefererLogEntry::from_access_log(
        &crate::events::AccessLogEntry {
            timestamp: ts,
            method: "GET".into(),
            path: "/page".into(),
            host: host.into(),
            status: 200,
            duration_ms: 1,
            backend: "direct:127.0.0.1:8080".into(),
            client_ip: "203.0.113.7".into(),
            user_agent: None,
            referer: None,
            cache_hit: None,
        },
        &RefererHit {
            referer: format!("https://{referer_host}/page"),
            referer_host: referer_host.into(),
        },
    )
}

#[test]
fn records_and_aggregates_hits_per_pair() {
    let stats = RefererStats::new();
    let t0 = Utc::now();
    stats.record(&entry("news.example.org", "example.com", t0));
    stats.record(&entry("news.example.org", "example.com", t0));
    stats.record(&entry("news.example.org", "www.example.com", t0));

    let (rows, summary) = stats.top_n(10, |_| true);
    assert_eq!(rows.len(), 2, "one row per (referer_host, host) pair");
    assert_eq!(rows[0].hits, 2, "two hits on example.com");
    assert_eq!(rows[0].host, "example.com");
    assert_eq!(rows[1].hits, 1);
    assert_eq!(rows[1].host, "www.example.com");
    assert_eq!(summary.total_hits, 3);
    assert_eq!(summary.unique_pairs, 2);
    assert_eq!(summary.dropped_unique_pairs, 0);
}

#[test]
fn hit_count_equals_number_of_pushed_rows_for_that_pair() {
    let stats = RefererStats::new();
    let t0 = Utc::now();
    for _ in 0..7 {
        stats.record(&entry("a.example", "example.com", t0));
    }
    let (rows, _) = stats.top_n(10, |_| true);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].hits, 7);
}

#[test]
fn last_seen_tracks_the_newest_hit() {
    let stats = RefererStats::new();
    let t0 = Utc::now();
    let t1 = t0 + chrono::Duration::seconds(30);
    stats.record(&entry("a.example", "example.com", t0));
    stats.record(&entry("a.example", "example.com", t1));
    let (rows, _) = stats.top_n(10, |_| true);
    assert_eq!(rows[0].last_seen, t1);
}

#[test]
fn cap_drops_new_pairs_but_keeps_counting() {
    let stats = RefererStats::new();
    let t0 = Utc::now();
    // Fill the map to the cap with distinct hosts.
    for i in 0..MAX_UNIQUE_PAIRS {
        stats.record(&entry("a.example", &format!("h{i}.example"), t0));
    }

    stats.record(&entry("a.example", "overflow.example", t0));

    let (rows, summary) = stats.top_n(10, |_| true);
    assert_eq!(rows.len(), 10);
    assert_eq!(summary.unique_pairs, MAX_UNIQUE_PAIRS);
    assert_eq!(summary.dropped_unique_pairs, 1);
}

#[test]
fn rows_are_sorted_by_hits_descending() {
    let stats = RefererStats::new();
    let t0 = Utc::now();
    stats.record(&entry("low.example", "example.com", t0));
    stats.record(&entry("high.example", "example.com", t0));
    stats.record(&entry("high.example", "example.com", t0));
    let (rows, _) = stats.top_n(10, |_| true);
    assert_eq!(rows[0].referer_host, "high.example");
    assert_eq!(rows[1].referer_host, "low.example");
}

/// The scope predicate keeps a row out of the result *and* out of
/// the summary: the two describe the same slice.
#[test]
fn referer_top_n_scoped_matches_filtering_the_full_table() {
    let stats = RefererStats::new();
    let t0 = Utc::now();
    stats.record(&entry("news.example.org", "example.com", t0));
    stats.record(&entry("news.example.org", "example.com", t0));
    stats.record(&entry("shop.example.net", "example.com", t0));

    let (rows, summary) = stats.top_n(10, |host| host == "example.com");
    assert_eq!(rows.len(), 2, "both rows are on the same host");
    assert_eq!(summary.unique_pairs, 2);
    assert_eq!(summary.total_hits, 3);

    let (rows, summary) = stats.top_n(10, |host| host == "other.example.net");
    assert!(rows.is_empty());
    assert_eq!(summary.unique_pairs, 0);
    assert_eq!(summary.total_hits, 0);
}

/// A scope that matches nothing yields an empty result and an
/// empty summary — the page then shows "no rows", not a stale
/// number from an earlier scope.
#[test]
fn referer_top_n_with_an_empty_scope_returns_nothing() {
    let stats = RefererStats::new();
    let t0 = Utc::now();
    stats.record(&entry("news.example.org", "example.com", t0));

    let (rows, summary) = stats.top_n(10, |_| false);
    assert!(rows.is_empty());
    assert_eq!(summary.unique_pairs, 0);
    assert_eq!(summary.total_hits, 0);
}

/// A limit of zero returns no rows, but the summary still
/// describes the rows in scope.
#[test]
fn referer_top_n_with_zero_returns_empty() {
    let stats = RefererStats::new();
    let t0 = Utc::now();
    stats.record(&entry("news.example.org", "example.com", t0));

    let (rows, summary) = stats.top_n(0, |_| true);
    assert!(rows.is_empty());
    assert_eq!(summary.unique_pairs, 1);
    assert_eq!(summary.total_hits, 1);
}

/// The tie-break is total: hits descending, then referrer host
/// ascending, then host ascending.
#[test]
fn referer_top_n_orders_ties_by_referrer_host_then_host() {
    let stats = RefererStats::new();
    let t0 = Utc::now();
    stats.record(&entry("b.example", "example.com", t0));
    stats.record(&entry("a.example", "example.com", t0));
    stats.record(&entry("a.example", "www.example.com", t0));

    let (rows, _) = stats.top_n(10, |_| true);
    let order: Vec<(String, String)> = rows
        .iter()
        .map(|row| (row.referer_host.clone(), row.host.clone()))
        .collect();
    assert_eq!(
        order,
        vec![
            ("a.example".to_string(), "example.com".to_string()),
            ("a.example".to_string(), "www.example.com".to_string()),
            ("b.example".to_string(), "example.com".to_string()),
        ]
    );
}
