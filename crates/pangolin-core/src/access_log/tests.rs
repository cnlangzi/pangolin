//! The access log's JSONL side-channel (issue #385).
//!
//! The file is the artifact the operator queries with `jq`, so the
//! name, the row shape and the overflow policy are pinned here.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{NaiveDate, Utc};

use super::*;
use crate::types::Site;

/// Build an access-log entry with the fields the assertions look at.
fn entry(path: &str) -> AccessLogEntry {
    AccessLogEntry {
        timestamp: Utc::now(),
        method: "GET".into(),
        path: path.into(),
        host: "www.example.com".into(),
        status: 200,
        duration_ms: 12,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "203.0.113.42".into(),
        user_agent: Some("curl/8.0".into()),
        referer: None,
        cache_hit: None,
    }
}

/// The file name is `access-<UTC date>.jsonl`.
///
/// The name is what the operator's `jq` pipeline and the retention
/// tooling match on, so it is pinned exactly.
#[test]
fn access_log_file_path_is_prefixed_with_access_and_the_utc_date() {
    let dir = Path::new("/var/log/pangolin/access");
    let date = NaiveDate::from_ymd_opt(2026, 9, 19).expect("a valid date");
    assert_eq!(
        file_path_for(dir, date),
        dir.join("access-2026-09-19.jsonl")
    );
}

/// The rows the writer wrote, whichever day it opened the file for.
///
/// The writer picks the day when it drains its queue, so a midnight
/// rollover between the write and the read must not decide the
/// outcome: both of the days are read.
fn read_written_rows(dir: &Path) -> String {
    let today = Utc::now().date_naive();
    let mut days = vec![today];
    if let Some(yesterday) = today.pred_opt() {
        days.push(yesterday);
    }
    let mut body = String::new();
    for day in days {
        let Ok(rows) = std::fs::read_to_string(file_path_for(dir, day)) else {
            continue;
        };
        body.push_str(&rows);
    }
    body
}

/// Every request leaves **one** line, and the line is the entry.
///
/// The row on disk is the serialisation of the very same
/// `AccessLogEntry` the SSE stream pushes — one wire format, two
/// sinks — and it deserialises back into that entry.
#[tokio::test]
async fn every_request_leaves_one_line_that_parses_back_into_the_entry() {
    let dir = tempfile::tempdir().unwrap();
    let writer = AccessLogWriter::new(dir.path().to_path_buf());
    writer.enqueue(Arc::new(entry("/api/widgets")));
    writer.inner.drain_and_write().await;

    // The file of the day the writer opened: a midnight rollover
    // between the write and the read must not decide the outcome, so
    // both of the days are looked at.
    let body = read_written_rows(dir.path());
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 1, "expected exactly one JSONL line: {body}");

    let parsed: AccessLogEntry = serde_json::from_str(lines[0]).expect("the line must parse");
    assert_eq!(parsed.host, "www.example.com");
    assert_eq!(parsed.path, "/api/widgets");
    assert_eq!(parsed.status, 200);
    assert_eq!(parsed.method, "GET");
    assert_eq!(parsed.client_ip, "203.0.113.42");
}

/// A request without a `User-Agent` still leaves a line.
///
/// The optional fields are absent from the row when the request did
/// not carry them — the same shape the SSE frame has.
#[tokio::test]
async fn a_request_without_a_user_agent_still_leaves_a_line() {
    let dir = tempfile::tempdir().unwrap();
    let writer = AccessLogWriter::new(dir.path().to_path_buf());
    let mut bare = entry("/no-ua");
    bare.user_agent = None;
    writer.enqueue(Arc::new(bare));
    writer.inner.drain_and_write().await;

    let body = read_written_rows(dir.path());
    let line = body.lines().next().expect("one line");
    let parsed: serde_json::Value = serde_json::from_str(line).expect("the line must parse");
    assert_eq!(parsed["path"], "/no-ua");
    assert!(
        parsed.get("user_agent").is_none(),
        "a request without a User-Agent must not carry the key: {parsed}"
    );
}

/// A full queue drops the **oldest** row and counts the drop.
///
/// The access log carries *every* request, so its queue is deeper
/// than the bot log's — but the overflow policy is the same: the hot
/// path drops the oldest row rather than waiting for the disk.
#[test]
fn a_full_queue_drops_the_oldest_row_and_counts_the_drop() {
    let writer = AccessLogWriter::new(PathBuf::from("/tmp/pangolin-access-test-no-write"));
    assert_eq!(writer.dropped_total(), 0);

    for i in 0..MAX_ACCESS_LOG_QUEUE {
        writer.enqueue(Arc::new(entry(&format!("/p{i}"))));
    }
    assert_eq!(writer.dropped_total(), 0, "no drops while filling to cap");

    // One more entry — the oldest is evicted to make room.
    writer.enqueue(Arc::new(entry("/overflow")));
    assert_eq!(writer.dropped_total(), 1);

    let queued = writer.queued();
    assert_eq!(queued.len(), MAX_ACCESS_LOG_QUEUE);
    assert_eq!(
        queued[0].path, "/p1",
        "the oldest row must be the one that was dropped"
    );
    assert_eq!(queued[MAX_ACCESS_LOG_QUEUE - 1].path, "/overflow");
}

// ── The history + stats readers (issue #403) ───────────────────────

/// The day the reader tests read.
fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 24).expect("a valid date")
}

/// Build an access-log row with every field the filters look at.
fn row(
    host: &str,
    path: &str,
    status: u16,
    method: &str,
    ip: &str,
    ua: &str,
    secs: i64,
) -> AccessLogEntry {
    AccessLogEntry {
        timestamp: DateTime::<Utc>::from_timestamp(1_700_000_000 + secs, 0).expect("a valid ts"),
        method: method.into(),
        path: path.into(),
        host: host.into(),
        status,
        duration_ms: 12,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: ip.into(),
        user_agent: Some(ua.into()),
        referer: None,
        cache_hit: None,
    }
}

/// Write the rows into the day's JSONL file.
fn seed(dir: &Path, date: NaiveDate, rows: &[AccessLogEntry]) {
    std::fs::create_dir_all(dir).unwrap();
    let mut body = String::new();
    for r in rows {
        body.push_str(&serde_json::to_string(r).unwrap());
        body.push('\n');
    }
    std::fs::write(file_path_for(dir, date), body).unwrap();
}

/// The domain index of one site: `a.example.com` plus the wildcard
/// `*.a.example.com`.
fn site_index() -> HashMap<String, Arc<Site>> {
    let now = Utc::now();
    let web = Arc::new(Site {
        name: "web".into(),
        backend: "http://127.0.0.1:8080".into(),
        enabled: true,
        created_at: now,
        updated_at: now,
        host_mode: crate::types::HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    });
    let mut map = HashMap::new();
    map.insert("a.example.com".to_string(), web.clone());
    map.insert("*.a.example.com".to_string(), web);
    map
}

/// A query with no filter at all.
fn query(date: NaiveDate) -> AccessHistoryQuery {
    AccessHistoryQuery {
        date,
        page: 1,
        page_size: 50,
        ..Default::default()
    }
}

/// The rows of one day, newest first, and the filtered total.
#[test]
fn query_history_lists_the_rows_of_one_day_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    seed(
        dir.path(),
        date,
        &[
            row(
                "a.example.com",
                "/one",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                10,
            ),
            row(
                "a.example.com",
                "/two",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                20,
            ),
            row(
                "a.example.com",
                "/three",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                30,
            ),
        ],
    );

    let page = query_history(dir.path(), &query(date)).expect("the query must succeed");
    assert_eq!(page.total_after_filter, 3);
    assert_eq!(page.entries.len(), 3);
    // Newest first.
    let paths: Vec<&str> = page.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, vec!["/three", "/two", "/one"]);
}

/// Every filter dimension narrows the rows to the matching ones.
#[test]
fn query_history_filters_on_every_dimension() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    seed(
        dir.path(),
        date,
        &[
            row(
                "a.example.com",
                "/alpha",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                10,
            ),
            row(
                "b.example.com",
                "/beta",
                404,
                "POST",
                "2.2.2.2",
                "Firefox/128.0",
                20,
            ),
            row(
                "a.example.com",
                "/gamma",
                500,
                "GET",
                "3.3.3.3",
                "curl/8.0",
                30,
            ),
        ],
    );

    let cases: Vec<(AccessHistoryQuery, &str)> = vec![
        (
            AccessHistoryQuery {
                host: Some("b.example.com".into()),
                ..query(date)
            },
            "/beta",
        ),
        (
            AccessHistoryQuery {
                path: Some("/alpha".into()),
                ..query(date)
            },
            "/alpha",
        ),
        (
            AccessHistoryQuery {
                status: Some(500),
                ..query(date)
            },
            "/gamma",
        ),
        (
            AccessHistoryQuery {
                method: Some("post".into()),
                ..query(date)
            },
            "/beta",
        ),
        (
            AccessHistoryQuery {
                client_ip: Some("3.3.3.3".into()),
                ..query(date)
            },
            "/gamma",
        ),
        (
            AccessHistoryQuery {
                user_agent: Some("firefox".into()),
                ..query(date)
            },
            "/beta",
        ),
    ];

    for (q, expected) in cases {
        let page = query_history(dir.path(), &q).expect("the query must succeed");
        assert_eq!(
            page.total_after_filter, 1,
            "the filter must leave exactly one row: {q:?}"
        );
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].path, expected);
    }
}

/// The site scope keeps the rows of another site out, and a wildcard
/// domain of the site in.
#[test]
fn query_history_scopes_the_rows_to_one_site() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    seed(
        dir.path(),
        date,
        &[
            row(
                "a.example.com",
                "/exact",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                10,
            ),
            row(
                "x.a.example.com",
                "/wildcard",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                20,
            ),
            row(
                "b.example.com",
                "/other",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                30,
            ),
        ],
    );

    let scoped = AccessHistoryQuery {
        site: Some(SiteScope::from_index("web", &site_index())),
        ..query(date)
    };
    let page = query_history(dir.path(), &scoped).expect("the query must succeed");
    assert_eq!(page.total_after_filter, 2);
    let hosts: Vec<&str> = page.entries.iter().map(|e| e.host.as_str()).collect();
    assert!(hosts.contains(&"a.example.com"));
    assert!(hosts.contains(&"x.a.example.com"));
    assert!(!hosts.contains(&"b.example.com"));

    // Without a site scope no row is excluded.
    let unscoped = query_history(dir.path(), &query(date)).expect("the query must succeed");
    assert_eq!(unscoped.total_after_filter, 3);
}

/// The pages do not overlap, and a page past the last one is clamped
/// to the last page.
#[test]
fn query_history_clamps_a_page_past_the_last_one() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    let rows: Vec<AccessLogEntry> = (0..120)
        .map(|i| {
            row(
                "a.example.com",
                &format!("/p{i}"),
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                i as i64,
            )
        })
        .collect();
    seed(dir.path(), date, &rows);

    let mut seen: Vec<String> = Vec::new();
    for page in 1..=3 {
        let q = AccessHistoryQuery {
            page,
            page_size: 50,
            ..query(date)
        };
        let result = query_history(dir.path(), &q).expect("the query must succeed");
        assert_eq!(result.total_after_filter, 120);
        assert_eq!(
            result.entries.len(),
            if page < 3 { 50 } else { 20 },
            "page {page} must hold the right number of rows"
        );
        for e in &result.entries {
            seen.push(e.path.clone());
        }
    }
    assert_eq!(seen.len(), 120, "the pages must not overlap");
    let unique: std::collections::HashSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), 120, "the pages must not overlap");

    // A page past the last one shows the last page's rows.
    let q = AccessHistoryQuery {
        page: 99,
        page_size: 50,
        ..query(date)
    };
    let clamped = query_history(dir.path(), &q).expect("the query must succeed");
    assert_eq!(clamped.entries.len(), 20);
}

/// A day with no file is an empty page, not an error.
#[test]
fn query_history_on_a_missing_file_is_empty_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let page = query_history(dir.path(), &query(day())).expect("a missing file must not fail");
    assert!(page.entries.is_empty());
    assert_eq!(page.total_after_filter, 0);
    assert_eq!(page.file_bytes, 0);
}

/// A corrupt line and a truncated last line are skipped; the valid row
/// is still returned.
#[test]
fn query_history_skips_a_corrupt_or_truncated_line() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    std::fs::create_dir_all(dir.path()).unwrap();
    let valid = serde_json::to_string(&row(
        "a.example.com",
        "/ok",
        200,
        "GET",
        "1.1.1.1",
        "curl/8.0",
        10,
    ))
    .unwrap();
    let body = format!("{valid}\nthis is not json\n{{\"timestamp\":\"2026-12-24T00:00:0");
    std::fs::write(file_path_for(dir.path(), date), body).unwrap();

    let page = query_history(dir.path(), &query(date)).expect("the query must succeed");
    assert_eq!(page.total_after_filter, 1);
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].path, "/ok");
}

/// The reader pages a ten-thousand-row day without loading it whole.
///
/// The access log records every request, so a busy day is orders of
/// magnitude larger than a crawler's day: the reader streams the file
/// twice and keeps one page. The fixture is big enough to show that
/// the page is taken from the **end** of the file (the newest rows)
/// and that the filtered total counts every row.
#[test]
fn query_history_pages_a_ten_thousand_row_day() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    let rows: Vec<AccessLogEntry> = (0..10_000)
        .map(|i| {
            row(
                "a.example.com",
                &format!("/p{i}"),
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                i as i64,
            )
        })
        .collect();
    seed(dir.path(), date, &rows);

    let q = AccessHistoryQuery {
        page: 1,
        page_size: 50,
        ..query(date)
    };
    let page = query_history(dir.path(), &q).expect("the query must succeed");
    assert_eq!(page.total_after_filter, 10_000);
    assert_eq!(page.entries.len(), 50);
    // The newest rows: the last row of the file is the newest one.
    assert_eq!(page.entries[0].path, "/p9999");
    assert_eq!(page.entries[49].path, "/p9950");
}

/// The rollup groups the day by host and by path, with the
/// status-class counts.
#[test]
fn query_history_stats_groups_by_host_and_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    seed(
        dir.path(),
        date,
        &[
            row(
                "a.example.com",
                "/one",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                10,
            ),
            row(
                "a.example.com",
                "/one",
                301,
                "GET",
                "1.1.1.2",
                "curl/8.0",
                20,
            ),
            row(
                "a.example.com",
                "/two",
                404,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                30,
            ),
            row(
                "b.example.com",
                "/three",
                500,
                "GET",
                "2.2.2.2",
                "curl/8.0",
                40,
            ),
        ],
    );

    let q = AccessStatsQuery {
        date,
        path_limit: 50,
        ..Default::default()
    };
    let stats = query_history_stats(dir.path(), &q).expect("the rollup must succeed");
    assert_eq!(stats.total_hits, 4);
    assert_eq!(stats.distinct_hosts, 2);
    assert_eq!(stats.distinct_client_ips, 3);
    assert_eq!(stats.path_total, 3);
    assert_eq!(stats.paths.len(), 3);

    // The hosts, hits descending.
    assert_eq!(stats.hosts.len(), 2);
    assert_eq!(stats.hosts[0].host, "a.example.com");
    assert_eq!(stats.hosts[0].hits, 3);
    assert_eq!(stats.hosts[1].host, "b.example.com");
    assert_eq!(stats.hosts[1].hits, 1);

    // The status classes of the first host.
    let first = &stats.hosts[0];
    assert_eq!(first.status_counts.s2xx, 1);
    assert_eq!(first.status_counts.s3xx, 1);
    assert_eq!(first.status_counts.s4xx, 1);
    assert_eq!(first.status_counts.s5xx, 0);
    assert_eq!(first.distinct_client_ips, 2);

    // The paths, hits descending.
    assert_eq!(stats.paths[0].path, "/one");
    assert_eq!(stats.paths[0].hits, 2);
    assert_eq!(stats.paths[0].status_counts.s2xx, 1);
    assert_eq!(stats.paths[0].status_counts.s3xx, 1);
}

/// The per-host path list is capped, the cap is reported, and the
/// hit counts stay exact.
#[test]
fn query_history_stats_caps_the_paths_per_host() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    let rows: Vec<AccessLogEntry> = (0..=MAX_STATS_PATHS_PER_HOST)
        .map(|i| {
            row(
                "a.example.com",
                &format!("/p{i}"),
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                i as i64,
            )
        })
        .collect();
    seed(dir.path(), date, &rows);

    let q = AccessStatsQuery {
        date,
        path_limit: 50,
        ..Default::default()
    };
    let stats = query_history_stats(dir.path(), &q).expect("the rollup must succeed");
    assert!(stats.paths_capped, "the cap must be reported");
    assert_eq!(
        stats.hosts[0].paths.len(),
        MAX_STATS_PATHS_PER_HOST,
        "the per-host path list must hold exactly the cap"
    );
    // The host's hit count is exact — the cap dropped a path, not a
    // request.
    assert_eq!(stats.hosts[0].hits, rows.len() as u64);
    assert_eq!(stats.total_hits, rows.len() as u64);
}

/// The rollup honours the same filters and the same site scope as the
/// detail page.
#[test]
fn query_history_stats_honours_the_filters_and_the_site_scope() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    seed(
        dir.path(),
        date,
        &[
            row(
                "a.example.com",
                "/alpha",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                10,
            ),
            row(
                "x.a.example.com",
                "/beta",
                200,
                "GET",
                "1.1.1.2",
                "curl/8.0",
                20,
            ),
            row(
                "b.example.com",
                "/gamma",
                200,
                "GET",
                "2.2.2.2",
                "curl/8.0",
                30,
            ),
        ],
    );

    let scoped = AccessStatsQuery {
        date,
        site: Some(SiteScope::from_index("web", &site_index())),
        path_limit: 50,
        ..Default::default()
    };
    let stats = query_history_stats(dir.path(), &scoped).expect("the rollup must succeed");
    assert_eq!(stats.total_hits, 2);
    assert_eq!(stats.hosts.len(), 2);

    let filtered = AccessStatsQuery {
        date,
        path: Some("/alpha".into()),
        path_limit: 50,
        ..Default::default()
    };
    let stats = query_history_stats(dir.path(), &filtered).expect("the rollup must succeed");
    assert_eq!(stats.total_hits, 1);
    assert_eq!(stats.paths.len(), 1);
    assert_eq!(stats.paths[0].path, "/alpha");
}

/// The display helpers match the live page's formatters.
#[test]
fn the_display_helpers_match_the_live_page_formatters() {
    let mut e = row("a.example.com", "/x", 404, "GET", "1.1.1.1", "curl/8.0", 10);
    assert_eq!(
        e.status_class(),
        "text-yellow-700 dark:text-yellow-300",
        "404 must use the live page's token"
    );
    e.status = 200;
    assert_eq!(e.status_class(), "text-green-600 dark:text-green-400");
    e.status = 500;
    assert_eq!(e.status_class(), "text-red-600 dark:text-red-400");

    e.duration_ms = 12;
    assert_eq!(e.duration_ms_human(), "12 ms");
    e.duration_ms = 1500;
    assert_eq!(e.duration_ms_human(), "1.50 s");

    // The local time depends on the machine's timezone, so the
    // assertion pins the *shape*: YYYY-MM-DD HH:MM:SS.mmm.
    let stamp = e.timestamp_local();
    assert_eq!(
        stamp.len(),
        23,
        "the timestamp must carry 23 characters: {stamp}"
    );
    assert_eq!(&stamp[4..5], "-", "the date must be YYYY-MM-DD: {stamp}");
    assert_eq!(&stamp[7..8], "-", "the date must be YYYY-MM-DD: {stamp}");
    assert_eq!(
        &stamp[10..11],
        " ",
        "the time must follow the date: {stamp}"
    );
    assert_eq!(&stamp[13..14], ":", "the time must be HH:MM:SS: {stamp}");
    assert_eq!(&stamp[16..17], ":", "the time must be HH:MM:SS: {stamp}");
    assert_eq!(&stamp[19..20], ".", "the milliseconds must follow: {stamp}");
    for (start, end) in [
        (0, 4),
        (5, 7),
        (8, 10),
        (11, 13),
        (14, 16),
        (17, 19),
        (20, 23),
    ] {
        let slice = &stamp[start..end];
        assert!(
            slice.chars().all(|c| c.is_ascii_digit()),
            "the timestamp must be numeric here: {stamp}"
        );
    }
}

/// The day-wide path table is capped **while** the day is read.
///
/// A row's path is client-controlled: a scanner that sprays random
/// URLs creates a new distinct path per request. Without the cap the
/// table would grow with the file, not with the caps, and one admin
/// page view would allocate an accumulator per sprayed path in the
/// gateway process.
#[test]
fn query_history_stats_caps_the_day_wide_path_table() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    // Spread the paths over several hosts so the *per-host* cap stays
    // out of the way and the day-wide cap is what binds.
    let hosts = 20;
    let rows: Vec<AccessLogEntry> = (0..=MAX_STATS_PATHS_TOTAL)
        .map(|i| {
            row(
                &format!("h{}.example.com", i % hosts),
                &format!("/scan-{i}"),
                404,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                i as i64,
            )
        })
        .collect();
    seed(dir.path(), date, &rows);

    let q = AccessStatsQuery {
        date,
        path_limit: 50,
        ..Default::default()
    };
    let stats = query_history_stats(dir.path(), &q).unwrap();

    assert!(
        stats.paths_capped,
        "the day-wide path table must report its cap"
    );
    assert_eq!(
        stats.path_total, MAX_STATS_PATHS_TOTAL,
        "the table must hold exactly the capped number of distinct paths"
    );
    assert_eq!(
        stats.total_hits,
        (MAX_STATS_PATHS_TOTAL + 1) as u64,
        "the dropped path's row still counts towards the day"
    );
    assert!(
        stats.paths.len() <= 50,
        "the display limit still applies: {}",
        stats.paths.len()
    );
}

/// The "distinct hosts" count is independent of the host table.
///
/// The table keeps the first `MAX_STATS_HOSTS` hosts, but the summary
/// card reports how many distinct hosts the day had — a card that
/// reads "1000" for a day with 1005 hosts would be a lie.
#[test]
fn query_history_stats_counts_the_distinct_hosts_past_the_table_cap() {
    let dir = tempfile::tempdir().unwrap();
    let date = day();
    let hosts = MAX_STATS_HOSTS + 5;
    let rows: Vec<AccessLogEntry> = (0..hosts)
        .map(|i| {
            row(
                &format!("h{i}.example.com"),
                "/alpha",
                200,
                "GET",
                "1.1.1.1",
                "curl/8.0",
                i as i64,
            )
        })
        .collect();
    seed(dir.path(), date, &rows);

    let q = AccessStatsQuery {
        date,
        path_limit: 50,
        ..Default::default()
    };
    let stats = query_history_stats(dir.path(), &q).unwrap();

    assert_eq!(
        stats.hosts.len(),
        MAX_STATS_HOSTS,
        "the host table must stop at its cap"
    );
    assert_eq!(
        stats.distinct_hosts, hosts,
        "the distinct-host count must survive the table's cap"
    );
    assert!(
        stats.hosts_capped,
        "the capped host table must report itself"
    );
    assert_eq!(stats.total_hits, hosts as u64);
}
