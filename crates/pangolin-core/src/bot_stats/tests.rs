use super::*;
use crate::bot::{BotCategory, BotIdentity};
use crate::events::AccessLogEntry;

fn bot(name: &'static str, vendor: &'static str) -> BotIdentity {
    BotIdentity {
        name: name.into(),
        vendor: vendor.into(),
        category: BotCategory::SearchEngine,
    }
}

/// Build a `BotLogEntry` with the supplied UA/host/path. The
/// bot identity is taken from `name`/`vendor` — these helpers
/// exercise the stats aggregator, not the verifier.
fn entry(ua: &str, host: &str, path: &str) -> BotLogEntry {
    let access = AccessLogEntry {
        timestamp: chrono::Utc::now(),
        method: "GET".into(),
        path: path.into(),
        host: host.into(),
        status: 200,
        duration_ms: 5,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "10.0.0.1".into(),
        user_agent: Some(ua.into()),
        referer: None,
        cache_hit: None,
    };
    let identity = if ua.to_ascii_lowercase().contains("bingbot") {
        bot("Bingbot", "Microsoft")
    } else {
        bot("Googlebot", "Google")
    };
    BotLogEntry::from_access_log(&access, identity).unwrap()
}

#[test]
fn record_increments_existing_row() {
    let stats = BotStats::new();
    stats.record(&entry("Googlebot", "example.com", "/a"));
    stats.record(&entry("Googlebot", "example.com", "/b"));
    stats.record(&entry("Googlebot", "example.com", "/c"));
    let (rows, summary) = stats.top_n(10);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].hits, 3);
    assert_eq!(rows[0].host, "example.com");
    assert_eq!(rows[0].bot_name, "Googlebot");
    assert_eq!(summary.total_records, 3);
    assert_eq!(summary.total_hits, 3);
    assert_eq!(summary.unique_pairs, 1);
}

#[test]
fn record_separates_rows_by_host() {
    let stats = BotStats::new();
    stats.record(&entry("Googlebot", "a.example.com", "/"));
    stats.record(&entry("Googlebot", "b.example.com", "/"));
    let (rows, _) = stats.top_n(10);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].hits, 1);
    assert_eq!(rows[1].hits, 1);
}

#[test]
fn record_separates_rows_by_bot() {
    let stats = BotStats::new();
    // Different bots on same host → two distinct rows.
    stats.record(&entry("Googlebot", "example.com", "/"));
    stats.record(&entry(
        "Mozilla/5.0 (compatible; bingbot/2.0)",
        "example.com",
        "/",
    ));
    let (rows, _) = stats.top_n(10);
    assert_eq!(rows.len(), 2);
}

#[test]
fn top_n_orders_by_hits_desc() {
    let stats = BotStats::new();
    for _ in 0..3 {
        stats.record(&entry("Googlebot", "a.example.com", "/"));
    }
    for _ in 0..7 {
        stats.record(&entry("Googlebot", "b.example.com", "/"));
    }
    for _ in 0..5 {
        stats.record(&entry("Googlebot", "c.example.com", "/"));
    }
    let (rows, _) = stats.top_n(10);
    assert_eq!(rows[0].host, "b.example.com");
    assert_eq!(rows[0].hits, 7);
    assert_eq!(rows[1].host, "c.example.com");
    assert_eq!(rows[1].hits, 5);
    assert_eq!(rows[2].host, "a.example.com");
    assert_eq!(rows[2].hits, 3);
}

#[test]
fn top_n_truncates() {
    let stats = BotStats::new();
    for i in 0..5 {
        stats.record(&entry("Googlebot", &format!("host-{i}.example.com"), "/"));
    }
    let (top, _) = stats.top_n(2);
    assert_eq!(top.len(), 2);
}

#[test]
fn top_n_handles_zero() {
    let stats = BotStats::new();
    let (rows, _) = stats.top_n(0);
    assert!(rows.is_empty());
    let (rows, summary) = stats.top_n(100);
    assert!(rows.is_empty());
    assert_eq!(summary.unique_pairs, 0);
    assert_eq!(summary.total_hits, 0);
}

/// A limit of zero returns no rows — but the summary still
/// describes the whole table. The summary is not a summary of
/// the rows that came back.
#[test]
fn bot_top_n_with_zero_returns_empty() {
    let stats = BotStats::new();
    stats.record(&entry("Googlebot", "example.com", "/"));
    let (rows, summary) = stats.top_n(0);
    assert!(rows.is_empty());
    assert_eq!(summary.unique_pairs, 1);
    assert_eq!(summary.total_hits, 1);
}

/// The query returns `n` rows and describes the whole table: the
/// pair count and the hit sum are not truncated with the rows.
#[test]
fn bot_top_n_counts_every_pair_while_returning_n_rows() {
    let stats = BotStats::new();
    for i in 0..1000 {
        stats.record(&entry("Googlebot", &format!("host-{i}.example.com"), "/"));
    }
    let (rows, summary) = stats.top_n(10);
    assert_eq!(rows.len(), 10);
    assert_eq!(summary.unique_pairs, 1000);
    assert_eq!(summary.total_hits, 1000);
    assert_eq!(summary.total_records, 1000);
}

/// The tie-break is total: hits descending, then host ascending,
/// then bot name ascending. Two rows with the same hits and the
/// same host are ordered by their bot name, not by the map's
/// iteration order — otherwise the page would shuffle between
/// two renders.
#[test]
fn bot_top_n_orders_ties_by_host_then_bot_name() {
    let stats = BotStats::new();
    // Two hosts with one hit each …
    stats.record(&entry("Googlebot", "b.example.com", "/"));
    stats.record(&entry("Googlebot", "a.example.com", "/"));
    // … and a second bot on the first host, with one hit too.
    stats.record(&entry(
        "Mozilla/5.0 (compatible; bingbot/2.0)",
        "a.example.com",
        "/y",
    ));

    let (rows, _) = stats.top_n(10);
    let order: Vec<(String, String)> = rows
        .iter()
        .map(|row| (row.host.clone(), row.bot_name.to_string()))
        .collect();
    assert_eq!(
        order,
        vec![
            ("a.example.com".to_string(), "Bingbot".to_string()),
            ("a.example.com".to_string(), "Googlebot".to_string()),
            ("b.example.com".to_string(), "Googlebot".to_string()),
        ]
    );
}

#[test]
fn summary_total_records_matches_insertions() {
    let stats = BotStats::new();
    for i in 0..17 {
        stats.record(&entry("Googlebot", "example.com", &format!("/p{i}")));
    }
    let (_, summary) = stats.top_n(10);
    assert_eq!(summary.total_records, 17);
}

#[test]
fn last_seen_updates_on_each_record() {
    let stats = BotStats::new();
    let e1 = entry("Googlebot", "example.com", "/a");
    std::thread::sleep(std::time::Duration::from_millis(2));
    let e2 = entry("Googlebot", "example.com", "/b");
    stats.record(&e1);
    stats.record(&e2);
    let (rows, _) = stats.top_n(10);
    assert_eq!(rows[0].hits, 2);
    // last_seen must be the later entry's timestamp.
    assert!(rows[0].last_seen >= e1.timestamp);
    assert!(rows[0].last_seen >= e2.timestamp - chrono::Duration::milliseconds(1));
}

// ---- Cap behaviour (Gap #1 fix) -------------------------------------

/// Build `MAX_UNIQUE_PAIRS + N` distinct `(bot, host)` rows
/// and assert the cap holds + the dropped counter advances.
/// Uses the public constant so a future bump propagates
/// automatically.
#[test]
fn record_caps_unique_pairs_and_counts_drops() {
    let stats = BotStats::new();
    // Fill the map to capacity with `(Googlebot, host-i)` pairs.
    for i in 0..MAX_UNIQUE_PAIRS {
        stats.record(&entry("Googlebot", &format!("host-{i}.example.com"), "/"));
    }
    let (_, summary) = stats.top_n(10);
    assert_eq!(summary.unique_pairs, MAX_UNIQUE_PAIRS);
    assert_eq!(summary.total_records, MAX_UNIQUE_PAIRS as u64);
    assert_eq!(summary.dropped_unique_pairs, 0);

    // One more distinct host → dropped, but total_records ticks.
    stats.record(&entry("Googlebot", "host-extra.example.com", "/"));
    let (_, summary) = stats.top_n(10);
    assert_eq!(summary.unique_pairs, MAX_UNIQUE_PAIRS); // unchanged
    assert_eq!(summary.total_records, (MAX_UNIQUE_PAIRS + 1) as u64);
    assert_eq!(summary.dropped_unique_pairs, 1);

    // A repeat hit on a known pair still increments normally
    // (the cap is on *unique* pairs, not total records).
    stats.record(&entry("Googlebot", "host-0.example.com", "/"));
    let (_, summary) = stats.top_n(10);
    assert_eq!(summary.total_records, (MAX_UNIQUE_PAIRS + 2) as u64);
    assert_eq!(summary.dropped_unique_pairs, 1);
}

/// A saturated map still answers the query: the rows come back
/// (the top `n` of them) and the summary counts every pair the
/// table holds, not the ones that were dropped.
#[test]
fn bot_top_n_on_a_saturated_map_still_counts_every_pair() {
    let stats = BotStats::new();
    for i in 0..MAX_UNIQUE_PAIRS {
        stats.record(&entry("Googlebot", &format!("host-{i}.example.com"), "/"));
    }
    // One more distinct host → dropped at the cap.
    stats.record(&entry("Googlebot", "host-extra.example.com", "/"));

    let (rows, summary) = stats.top_n(10);
    assert_eq!(rows.len(), 10);
    assert_eq!(summary.unique_pairs, MAX_UNIQUE_PAIRS);
    assert_eq!(summary.dropped_unique_pairs, 1);
}

/// The dropped counter rides on the summary, so `/logs/bots` can
/// surface the saturation without a second query.
#[test]
fn bot_summary_carries_the_dropped_pair_count() {
    let stats = BotStats::new();
    let (_, summary) = stats.top_n(10);
    assert_eq!(summary.dropped_unique_pairs, 0);
    for i in 0..(MAX_UNIQUE_PAIRS + 5) {
        stats.record(&entry("Googlebot", &format!("h-{i}.ex"), "/"));
    }
    let (_, summary) = stats.top_n(10);
    assert_eq!(summary.dropped_unique_pairs, 5);
}
