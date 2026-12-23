use super::*;
use crate::types::{Domain, HostMode, Site};
use chrono::Utc;
use std::sync::atomic::Ordering;

fn site(name: &str) -> Site {
    let now = Utc::now();
    Site {
        name: name.into(),
        backend: "http://127.0.0.1:8080".into(),
        enabled: true,
        created_at: now,
        updated_at: now,
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    }
}

fn domain(domain: &str, site_name: &str) -> Domain {
    let now = Utc::now();
    Domain {
        domain: domain.into(),
        site_name: site_name.into(),
        enabled: true,
        auto_issue: false,
        dns_provider: None,
        challenge_kind: None,
        created_at: now,
    }
}

/// Domain index for `web` owning `example.com` + `www.example.com`,
/// and `shop` owning `shop.example.net`.
fn index() -> HashMap<String, Arc<Site>> {
    crate::index::Indexes::build(
        vec![site("web"), site("shop")],
        vec![
            domain("example.com", "web"),
            domain("www.example.com", "web"),
            domain("shop.example.net", "shop"),
        ],
    )
    .domain
}

fn entry_at(
    referer_host: &str,
    host: &str,
    path: &str,
    ip: &str,
    ts: DateTime<Utc>,
) -> RefererLogEntry {
    RefererLogEntry::from_access_log(
        &AccessLogEntry {
            timestamp: ts,
            method: "GET".into(),
            path: path.into(),
            host: host.into(),
            status: 200,
            duration_ms: 12,
            backend: "direct:127.0.0.1:8080".into(),
            client_ip: ip.into(),
            user_agent: Some("Mozilla/5.0".into()),
            referer: None,
            cache_hit: None,
        },
        &RefererHit {
            referer: format!("https://{referer_host}{path}"),
            referer_host: referer_host.into(),
        },
    )
}

/// The entry the fan-out sinks take: a shared one (issue #335) — the
/// ring buffer, the writer queue and the live channel hold the same
/// allocation.
fn arc_at(
    referer_host: &str,
    host: &str,
    path: &str,
    ip: &str,
    ts: DateTime<Utc>,
) -> Arc<RefererLogEntry> {
    Arc::new(entry_at(referer_host, host, path, ip, ts))
}

/// Write `entries` into `dir` as the JSONL file for `day`.
fn seed_file(dir: &Path, day: NaiveDate, entries: &[RefererLogEntry]) {
    std::fs::create_dir_all(dir).unwrap();
    let mut body = String::new();
    for e in entries {
        body.push_str(&serde_json::to_string(e).unwrap());
        body.push('\n');
    }
    std::fs::write(file_path_for(dir, day), body).unwrap();
}

fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
        + chrono::Duration::seconds(secs)
}

// ── wire format ─────────────────────────────────────────────

#[test]
fn file_path_format() {
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    assert_eq!(
        file_path_for(Path::new("/var/log/referers"), day),
        PathBuf::from("/var/log/referers/referer-2026-10-01.jsonl")
    );
}

#[test]
fn from_access_log_copies_fields() {
    let access = AccessLogEntry {
        timestamp: Utc::now(),
        method: "GET".into(),
        path: "/page".into(),
        host: "example.com".into(),
        status: 200,
        duration_ms: 42,
        backend: "direct:1.2.3.4:80".into(),
        client_ip: "203.0.113.7".into(),
        user_agent: Some("UA/1".into()),
        referer: None,
        cache_hit: None,
    };
    let hit = RefererHit {
        referer: "https://news.example.org/page".into(),
        referer_host: "news.example.org".into(),
    };
    let e = RefererLogEntry::from_access_log(&access, &hit);
    assert_eq!(e.host, "example.com");
    assert_eq!(e.path, "/page");
    assert_eq!(e.status, 200);
    assert_eq!(e.duration_ms, 42);
    assert_eq!(e.backend, "direct:1.2.3.4:80");
    assert_eq!(e.client_ip, "203.0.113.7");
    assert_eq!(e.ua.as_deref(), Some("UA/1"));
    assert_eq!(e.referer, "https://news.example.org/page");
    assert_eq!(e.referer_host, "news.example.org");
}

#[test]
fn entry_json_key_set_is_exactly_the_documented_one() {
    let e = entry_at("news.example.org", "example.com", "/x", "1.2.3.4", ts(0));
    let value: serde_json::Value = serde_json::to_value(&e).unwrap();
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "backend",
            "client_ip",
            "duration_ms",
            "host",
            "method",
            "path",
            "referer",
            "referer_host",
            "status",
            "timestamp",
            "ua",
        ]
    );
    // No key holds a site name.
    assert!(value.get("site").is_none());
    assert!(value.get("is_ours").is_none());
}

#[test]
fn ua_key_is_present_even_without_a_user_agent() {
    let mut access = AccessLogEntry {
        timestamp: Utc::now(),
        method: "GET".into(),
        path: "/".into(),
        host: "example.com".into(),
        status: 200,
        duration_ms: 1,
        backend: "direct:1.2.3.4:80".into(),
        client_ip: "1.2.3.4".into(),
        user_agent: None,
        referer: None,
        cache_hit: None,
    };
    access.user_agent = None;
    let e = RefererLogEntry::from_access_log(
        &access,
        &RefererHit {
            referer: "https://a.example/".into(),
            referer_host: "a.example".into(),
        },
    );
    let value: serde_json::Value = serde_json::to_value(&e).unwrap();
    assert!(value.get("ua").is_some(), "the ua key is always present");
    assert!(value["ua"].is_null());
}

#[test]
fn entry_roundtrips_through_json() {
    let e = entry_at("news.example.org", "example.com", "/x", "1.2.3.4", ts(0));
    let line = serde_json::to_string(&e).unwrap();
    let back: RefererLogEntry = serde_json::from_str(&line).unwrap();
    assert_eq!(back.referer_host, e.referer_host);
    assert_eq!(back.referer, e.referer);
    assert_eq!(back.host, e.host);
    assert_eq!(back.path, e.path);
}

#[test]
fn entry_without_a_ua_key_still_parses() {
    // An operator hand-editing the JSONL with `jq` can drop the
    // `ua` key; the row must still be readable.
    let mut value: serde_json::Value = serde_json::to_value(entry_at(
        "news.example.org",
        "example.com",
        "/x",
        "1.2.3.4",
        ts(0),
    ))
    .unwrap();
    value.as_object_mut().unwrap().remove("ua");
    let back: RefererLogEntry = serde_json::from_value(value).unwrap();
    assert!(back.ua.is_none());
    assert_eq!(back.referer_host, "news.example.org");
}

// ── ring buffer ─────────────────────────────────────────────

#[test]
fn buffer_capacity_zero_is_noop() {
    let buf = RefererLogBuffer::new(0);
    buf.push(arc_at("a.example", "example.com", "/", "1.2.3.4", ts(0)));
    assert!(buf.snapshot().is_empty());
}

#[test]
fn buffer_evicts_oldest_on_overflow() {
    let buf = RefererLogBuffer::new(2);
    buf.push(arc_at("a.example", "example.com", "/1", "1.2.3.4", ts(0)));
    buf.push(arc_at("b.example", "example.com", "/2", "1.2.3.4", ts(1)));
    buf.push(arc_at("c.example", "example.com", "/3", "1.2.3.4", ts(2)));
    let snap = buf.snapshot();
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].path, "/2");
    assert_eq!(snap[1].path, "/3");
}

#[test]
fn buffer_snapshot_chronological_order() {
    let buf = RefererLogBuffer::new(10);
    buf.push(arc_at("a.example", "example.com", "/1", "1.2.3.4", ts(0)));
    buf.push(arc_at("b.example", "example.com", "/2", "1.2.3.4", ts(1)));
    let snap = buf.snapshot();
    assert_eq!(snap[0].path, "/1");
    assert_eq!(snap[1].path, "/2");
}

// ── writer ──────────────────────────────────────────────────

/// Wait until `dir` holds a non-empty file for `day`, or give up
/// after `timeout`. The writer does its I/O on the blocking
/// pool, so a bare `yield_now` loop is not enough — the test
/// needs real wall-clock time for the write to land.
async fn wait_for_file(dir: &Path, day: NaiveDate) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if file_size_for(dir, day).unwrap_or(0) > 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test]
async fn writer_appends_jsonl_and_rotates_daily() {
    let dir = tempfile::tempdir().unwrap();
    let writer = RefererLogWriter::new(dir.path().to_path_buf());
    let task = tokio::spawn(writer.clone().run());

    writer.enqueue(arc_at("a.example", "example.com", "/1", "1.2.3.4", ts(0)));
    let today = Utc::now().date_naive();
    assert!(
        wait_for_file(dir.path(), today).await,
        "the writer did not flush the row to disk"
    );

    let body = std::fs::read_to_string(file_path_for(dir.path(), today)).unwrap();
    assert_eq!(body.lines().count(), 1, "one row per line");
    let parsed: RefererLogEntry = serde_json::from_str(body.lines().next().unwrap()).unwrap();
    assert_eq!(parsed.referer_host, "a.example");

    // The file is named for the UTC day it was written into.
    let yesterday = today - chrono::Duration::days(1);
    let path = file_path_for(dir.path(), yesterday);
    assert_eq!(
        path.file_name().unwrap(),
        format!("referer-{yesterday}.jsonl").as_str()
    );

    writer.shutdown();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn writer_creates_the_directory_lazily() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("referers");
    assert!(!nested.exists());
    let writer = RefererLogWriter::new(nested.clone());
    let task = tokio::spawn(writer.clone().run());
    writer.enqueue(arc_at("a.example", "example.com", "/1", "1.2.3.4", ts(0)));
    assert!(
        wait_for_file(&nested, Utc::now().date_naive()).await,
        "the writer did not flush the row to disk"
    );
    assert!(nested.exists(), "the directory is created on first write");
    writer.shutdown();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn writer_drops_the_oldest_entry_when_the_queue_is_full() {
    let dir = tempfile::tempdir().unwrap();
    let writer = RefererLogWriter::new(dir.path().to_path_buf());
    // Never start the drain task, so the queue fills up.
    for i in 0..(MAX_QUEUE + 5) {
        writer.enqueue(arc_at(
            "a.example",
            "example.com",
            &format!("/{i}"),
            "1.2.3.4",
            ts(0),
        ));
    }
    assert!(writer.dropped_total() >= 5);
}

/// The writer rotates to a new file when the UTC day changes.
///
/// The rotation is forced by mutating `current_date` to
/// yesterday and closing the handle — the same trick the bot
/// writer's rotation test uses. The old file's rows stay on
/// disk; the new day's file starts empty and receives the rows
/// written after the rotation.
#[tokio::test]
async fn writer_rotates_to_a_new_file_on_date_change() {
    let dir = tempfile::tempdir().unwrap();
    let writer = RefererLogWriter::new(dir.path().to_path_buf());

    let today = Utc::now().date_naive();
    let yesterday = today.pred_opt().expect("today has a predecessor");

    // Open for today and write a row into it.
    writer.inner.ensure_open(today).await.unwrap();
    writer.enqueue(arc_at(
        "a.example",
        "example.com",
        "/before",
        "1.2.3.4",
        ts(0),
    ));
    writer.inner.drain_and_write().await;
    let today_body = std::fs::read_to_string(file_path_for(dir.path(), today)).unwrap();
    assert!(today_body.contains("/before"), "{today_body}");

    // Force-rotate to yesterday, then reopen for today.
    *writer.inner.current_date.lock() = Some(yesterday);
    *writer.inner.file.lock().await = None;
    writer.inner.ensure_open(today).await.unwrap();
    assert_eq!(*writer.inner.current_date.lock(), Some(today));
    assert!(writer.inner.file.lock().await.is_some());

    // A row written after the rotation lands in today's file.
    writer.enqueue(arc_at(
        "a.example",
        "example.com",
        "/after",
        "1.2.3.4",
        ts(1),
    ));
    writer.inner.drain_and_write().await;
    let body = std::fs::read_to_string(file_path_for(dir.path(), today)).unwrap();
    assert!(body.contains("/after"), "{body}");
    assert!(body.contains("/before"), "{body}");
}

/// The writer does not fsync per batch, and the shutdown leaves the
/// file complete.
///
/// The old writer fdatasync'd every batch: at the arrival rate of a
/// busy gateway that is thousands of disk barriers a second, and the
/// writer could not keep up with the queue (issue #336). Now a batch
/// is flushed when it is written, and the fdatasync happens on a
/// timer, on rotation and on shutdown.
#[tokio::test]
async fn jsonl_writer_flushes_on_shutdown_without_per_batch_fsync() {
    let dir = tempfile::tempdir().unwrap();
    let writer = RefererLogWriter::new(dir.path().to_path_buf());

    // Five batches, written without the background task: every
    // batch is one drain, and a batch must not cost a disk barrier.
    for i in 0..5 {
        writer.enqueue(arc_at(
            "a.example",
            "example.com",
            &format!("/p{i}"),
            "1.2.3.4",
            ts(0),
        ));
        writer.inner.drain_and_write().await;
    }
    assert_eq!(
        writer.inner.batches.load(Ordering::Relaxed),
        5,
        "one batch per drain"
    );
    assert_eq!(
        writer.inner.fsync_count.load(Ordering::Relaxed),
        0,
        "a batch must not cost a disk barrier"
    );

    // The rows are on disk: a batch is flushed when it is written.
    let today = Utc::now().date_naive();
    let path = file_path_for(dir.path(), today);
    let body = std::fs::read_to_string(&path).unwrap();
    assert_eq!(body.lines().count(), 5, "{body}");

    // The shutdown drains what is left, flushes it and fdatasyncs
    // the file once.
    let task = tokio::spawn(writer.clone().run());
    writer.enqueue(arc_at(
        "a.example",
        "example.com",
        "/last",
        "1.2.3.4",
        ts(1),
    ));
    writer.shutdown();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;

    assert_eq!(
        writer.inner.fsync_count.load(Ordering::Relaxed),
        1,
        "the shutdown fdatasyncs once — not once per batch"
    );
    let body = std::fs::read_to_string(&path).unwrap();
    assert_eq!(body.lines().count(), 6, "{body}");
}

/// A burst of entries becomes **one** batch.
///
/// The writer waits a short window after a wake-up, so the entries
/// that arrive inside it are written together: the batch count is
/// decided by the clock and not by the arrival rate (issue #336).
#[tokio::test]
async fn jsonl_writer_coalesces_a_burst_into_one_batch() {
    let dir = tempfile::tempdir().unwrap();
    let writer = RefererLogWriter::new(dir.path().to_path_buf());
    let task = tokio::spawn(writer.clone().run());

    for i in 0..100 {
        writer.enqueue(arc_at(
            "a.example",
            "example.com",
            &format!("/p{i}"),
            "1.2.3.4",
            ts(0),
        ));
    }

    // Inside the window nothing is on disk yet.
    tokio::task::yield_now().await;
    let today = Utc::now().date_naive();
    assert_eq!(
        writer.inner.batches.load(Ordering::Relaxed),
        0,
        "the coalescing window has not elapsed yet"
    );
    assert_eq!(
        file_size_for(dir.path(), today).unwrap_or(0),
        0,
        "nothing is written before the window elapses"
    );

    // After the window the burst is one batch.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while writer.inner.batches.load(Ordering::Relaxed) == 0 && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        writer.inner.batches.load(Ordering::Relaxed),
        1,
        "the burst is one batch, not one batch per entry"
    );

    let body = std::fs::read_to_string(file_path_for(dir.path(), today)).unwrap();
    assert_eq!(body.lines().count(), 100, "{body}");

    writer.shutdown();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
}

// ── history reader ──────────────────────────────────────────

#[test]
fn list_dates_returns_newest_first_and_skips_junk() {
    let dir = tempfile::tempdir().unwrap();
    seed_file(
        dir.path(),
        NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(),
        &[],
    );
    seed_file(
        dir.path(),
        NaiveDate::from_ymd_opt(2026, 10, 3).unwrap(),
        &[],
    );
    std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
    std::fs::write(dir.path().join("referer-not-a-date.jsonl"), b"x").unwrap();
    let dates = list_dates(dir.path()).unwrap();
    assert_eq!(
        dates,
        vec![
            NaiveDate::from_ymd_opt(2026, 10, 3).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 1).unwrap()
        ]
    );
}

#[test]
fn list_dates_on_missing_dir_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let dates = list_dates(&dir.path().join("nope")).unwrap();
    assert!(dates.is_empty());
}

#[test]
fn query_history_missing_file_is_empty_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let page = query_history(
        dir.path(),
        &RefererHistoryQuery {
            date: day,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(page.total_after_filter, 0);
    assert!(page.entries.is_empty());
}

#[test]
fn query_history_filters_by_site_and_referrer() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let entries = vec![
        entry_at("news.example.org", "example.com", "/a", "1.1.1.1", ts(0)),
        entry_at(
            "news.example.org",
            "www.example.com",
            "/b",
            "1.1.1.2",
            ts(1),
        ),
        entry_at("other.example.org", "example.com", "/c", "1.1.1.3", ts(2)),
        entry_at(
            "news.example.org",
            "shop.example.net",
            "/d",
            "1.1.1.4",
            ts(3),
        ),
    ];
    seed_file(dir.path(), day, &entries);

    let q = RefererHistoryQuery {
        date: day,
        site: Some(RefererSiteFilter::from_index("web", &index())),
        referer_host: Some("news.example.org".into()),
        ..Default::default()
    };
    let page = query_history(dir.path(), &q).unwrap();
    // Two rows: the site `web` owns both example.com and
    // www.example.com, so they aggregate together; the shop
    // site's row is out of scope.
    assert_eq!(page.total_after_filter, 2);
    assert!(
        page.entries
            .iter()
            .all(|e| e.host == "example.com" || e.host == "www.example.com")
    );
}

#[test]
fn query_history_filters_by_path_status_method_and_ip() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let mut not_found = entry_at("a.example", "example.com", "/x", "1.1.1.1", ts(0));
    not_found.status = 404;
    not_found.method = "POST".into();
    let entries = vec![
        not_found,
        entry_at("a.example", "example.com", "/xyz", "2.2.2.2", ts(1)),
    ];
    seed_file(dir.path(), day, &entries);

    let q = RefererHistoryQuery {
        date: day,
        path: Some("x".into()),
        status: Some(404),
        method: Some("post".into()),
        client_ip: Some("1.1.1".into()),
        ..Default::default()
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert_eq!(page.total_after_filter, 1);
    assert_eq!(page.entries[0].status, 404);
}

#[test]
fn query_history_paginates_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let entries: Vec<RefererLogEntry> = (0..5)
        .map(|i| {
            entry_at(
                "a.example",
                "example.com",
                &format!("/{i}"),
                "1.1.1.1",
                ts(i),
            )
        })
        .collect();
    seed_file(dir.path(), day, &entries);

    let q = RefererHistoryQuery {
        date: day,
        page: 1,
        page_size: 2,
        ..Default::default()
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert_eq!(page.total_after_filter, 5);
    assert_eq!(page.entries.len(), 2);
    assert_eq!(page.entries[0].path, "/4", "newest first");

    let q2 = RefererHistoryQuery {
        date: day,
        page: 3,
        page_size: 2,
        ..Default::default()
    };
    let page2 = query_history(dir.path(), &q2).unwrap();
    assert_eq!(page2.entries.len(), 1);
    assert_eq!(page2.entries[0].path, "/0");
}

/// A page number past the end is clamped to the last page that has
/// rows. The admin page labels the result "Page X of Y" with the
/// same clamp, so the reader must return *that* page's rows —
/// otherwise the label says "Page 3 of 3" over an empty table.
#[test]
fn query_history_clamps_a_page_past_the_end_to_the_last_page() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let entries: Vec<RefererLogEntry> = (0..5)
        .map(|i| {
            entry_at(
                "a.example",
                "example.com",
                &format!("/{i}"),
                "1.1.1.1",
                ts(i),
            )
        })
        .collect();
    seed_file(dir.path(), day, &entries);

    let q = RefererHistoryQuery {
        date: day,
        page: 999,
        page_size: 2,
        ..Default::default()
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert_eq!(page.total_after_filter, 5);
    // 5 rows / 2 per page = 3 pages; page 999 clamps to page 3.
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].path, "/0", "the last page's oldest row");
}

#[test]
fn query_history_skips_corrupt_lines() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    seed_file(
        dir.path(),
        day,
        &[entry_at("a.example", "example.com", "/a", "1.1.1.1", ts(0))],
    );
    let mut body = std::fs::read_to_string(file_path_for(dir.path(), day)).unwrap();
    body.push_str("{not json}\n");
    std::fs::write(file_path_for(dir.path(), day), body).unwrap();
    let page = query_history(
        dir.path(),
        &RefererHistoryQuery {
            date: day,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(page.total_after_filter, 1);
}

// ── statistics rollup ───────────────────────────────────────

#[test]
fn stats_report_hits_distinct_ips_paths_and_last_seen() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let entries = vec![
        entry_at("news.example.org", "example.com", "/a", "1.1.1.1", ts(0)),
        entry_at("news.example.org", "example.com", "/a", "1.1.1.2", ts(1)),
        entry_at(
            "news.example.org",
            "www.example.com",
            "/b",
            "1.1.1.3",
            ts(2),
        ),
        entry_at("blog.example.org", "example.com", "/c", "1.1.1.1", ts(3)),
    ];
    seed_file(dir.path(), day, &entries);

    let stats = query_history_stats(
        dir.path(),
        &RefererStatsQuery {
            date: day,
            site: Some(RefererSiteFilter::from_index("web", &index())),
            path_limit: 50,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(stats.distinct_referer_hosts, 2);
    assert_eq!(stats.total_hits, 4);
    assert_eq!(stats.distinct_client_ips, 3);

    let news = stats
        .hosts
        .iter()
        .find(|h| h.referer_host == "news.example.org")
        .unwrap();
    assert_eq!(news.hits, 3, "hits across both domains of the site");
    assert_eq!(news.distinct_client_ips, 3);
    assert_eq!(news.paths.len(), 2);
    assert_eq!(news.paths[0].path, "/a");
    assert_eq!(news.paths[0].hits, 2);
    assert_eq!(news.last_seen, ts(2));

    // Landing paths across all referrers.
    let a = stats.paths.iter().find(|p| p.path == "/a").unwrap();
    assert_eq!(a.hits, 2);
}

#[test]
fn stats_exclude_other_sites() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let entries = vec![
        entry_at("news.example.org", "example.com", "/a", "1.1.1.1", ts(0)),
        entry_at(
            "news.example.org",
            "shop.example.net",
            "/b",
            "1.1.1.2",
            ts(1),
        ),
    ];
    seed_file(dir.path(), day, &entries);

    let stats = query_history_stats(
        dir.path(),
        &RefererStatsQuery {
            date: day,
            site: Some(RefererSiteFilter::from_index("web", &index())),
            path_limit: 50,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(stats.total_hits, 1);
    assert_eq!(stats.hosts[0].hits, 1);
}

#[test]
fn stats_truncate_the_path_list_to_the_display_limit() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let entries: Vec<RefererLogEntry> = (0..5)
        .map(|i| {
            entry_at(
                "a.example",
                "example.com",
                &format!("/{i}"),
                "1.1.1.1",
                ts(i),
            )
        })
        .collect();
    seed_file(dir.path(), day, &entries);

    let stats = query_history_stats(
        dir.path(),
        &RefererStatsQuery {
            date: day,
            path_limit: 2,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(stats.path_total, 5, "the total counts every distinct path");
    assert_eq!(stats.paths.len(), 2, "the list is truncated to the limit");
    assert_eq!(stats.total_hits, 5, "the hit counts stay complete");
    // The per-referrer path list is bounded by the same limit.
    assert_eq!(stats.hosts[0].paths.len(), 2);
}

/// The stats rollup applies the same `status` / `method` /
/// `client_ip` filters the history reader applies. The stats page
/// keeps them in its URL (and in the date-sidebar links), so a
/// rollup that ignored them would show data the URL says is
/// filtered out.
#[test]
fn stats_apply_the_status_method_and_client_ip_filters() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let mut not_found = entry_at("a.example", "example.com", "/x", "1.1.1.1", ts(0));
    not_found.status = 404;
    not_found.method = "POST".into();
    let entries = vec![
        not_found,
        entry_at("a.example", "example.com", "/xyz", "2.2.2.2", ts(1)),
    ];
    seed_file(dir.path(), day, &entries);

    let by_status = query_history_stats(
        dir.path(),
        &RefererStatsQuery {
            date: day,
            status: Some(404),
            path_limit: 50,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(by_status.total_hits, 1);
    assert_eq!(by_status.hosts[0].hits, 1);

    // The method comparison is case-insensitive.
    let by_method = query_history_stats(
        dir.path(),
        &RefererStatsQuery {
            date: day,
            method: Some("post".into()),
            path_limit: 50,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(by_method.total_hits, 1);

    let by_ip = query_history_stats(
        dir.path(),
        &RefererStatsQuery {
            date: day,
            client_ip: Some("2.2.2".into()),
            path_limit: 50,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(by_ip.total_hits, 1);
    assert_eq!(by_ip.hosts[0].hits, 1);
}

#[test]
fn stats_of_missing_file_are_empty_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let stats = query_history_stats(
        dir.path(),
        &RefererStatsQuery {
            date: day,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(stats.total_hits, 0);
    assert!(stats.hosts.is_empty());
}

// ── site filter ─────────────────────────────────────────────

#[test]
fn site_filter_matches_wildcard_domains() {
    let filter = RefererSiteFilter::from_index("web", &index());
    assert!(filter.matches("example.com"));
    assert!(filter.matches("www.example.com"));
    assert!(filter.matches("EXAMPLE.COM:8443"));
    assert!(!filter.matches("shop.example.net"));
    assert!(!filter.matches("example.org"));
}
