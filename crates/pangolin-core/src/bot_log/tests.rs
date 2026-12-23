use super::*;
use crate::bot::{BotCategory, BotIdentity};
use crate::events::AccessLogEntry;
use std::sync::atomic::Ordering;

fn bot() -> BotIdentity {
    BotIdentity {
        name: "Googlebot".into(),
        vendor: "Google".into(),
        category: BotCategory::SearchEngine,
    }
}

fn entry(ua: Option<&str>) -> AccessLogEntry {
    AccessLogEntry {
        timestamp: Utc::now(),
        method: "GET".into(),
        path: "/sitemap.xml".into(),
        host: "example.com".into(),
        status: 200,
        duration_ms: 12,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "66.249.66.1".into(),
        user_agent: ua.map(String::from),
        referer: None,
        cache_hit: None,
    }
}

/// Like [`entry`] but with the path overridden — used by
/// `bot_entry` so per-path eviction / JSONL assertions can
/// pin specific paths.
fn entry_with_path(ua: Option<&str>, path: &str) -> AccessLogEntry {
    let mut e = entry(ua);
    e.path = path.into();
    e
}

fn bot_entry(ua: &str, path: &str) -> Arc<BotLogEntry> {
    // The path is plumbed through so tests can verify
    // per-path ring-buffer eviction and JSONL contents — the
    // earlier version silently dropped it, which masked the
    // eviction bug until the first run.
    //
    // The entry comes back shared (issue #335): the ring buffer,
    // the writer queue and the live channel all hold the same
    // allocation.
    Arc::new(BotLogEntry::from_access_log(&entry_with_path(Some(ua), path), bot()).unwrap())
}

#[test]
fn file_path_format() {
    let dir = PathBuf::from("/var/log/bots");
    let p = file_path_for(&dir, NaiveDate::from_ymd_opt(2026, 9, 19).unwrap());
    assert_eq!(p, PathBuf::from("/var/log/bots/bot-2026-09-19.jsonl"));
}

#[test]
fn from_access_log_copies_fields() {
    let access = entry(Some(
        "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
    ));
    let e = BotLogEntry::from_access_log(&access, bot()).unwrap();
    assert_eq!(e.host, "example.com");
    assert_eq!(e.path, "/sitemap.xml");
    assert_eq!(e.status, 200);
    assert_eq!(e.duration_ms, 12);
    assert_eq!(e.backend, "direct:127.0.0.1:8080");
    assert_eq!(e.client_ip, "66.249.66.1");
    assert_eq!(e.bot_name, "Googlebot");
    assert_eq!(e.bot_vendor, "Google");
    assert_eq!(e.bot_category, BotCategory::SearchEngine);
    assert!(e.ua.contains("Googlebot"));
    assert!(e.referer.is_none());
}

#[test]
fn from_access_log_returns_none_without_ua() {
    let access = entry(None);
    assert!(BotLogEntry::from_access_log(&access, bot()).is_none());
}

/// The bot row carries the access entry's `Referer` — the same
/// string, verbatim. The proxy does not parse the value, so the
/// query string and the fragment survive into the JSONL row.
#[test]
fn from_access_log_carries_the_referer_into_the_row() {
    let mut access = entry(Some("Mozilla/5.0 (compatible; Googlebot/2.1)"));
    access.referer = Some("https://news.example.org/a/b?q=1#frag".into());

    let e = BotLogEntry::from_access_log(&access, bot()).unwrap();
    assert_eq!(
        e.referer.as_deref(),
        Some("https://news.example.org/a/b?q=1#frag")
    );

    // And the key is in the wire format.
    let v: serde_json::Value = serde_json::to_value(&e).unwrap();
    assert_eq!(v["referer"], "https://news.example.org/a/b?q=1#frag");
}

#[test]
fn buffer_capacity_zero_is_noop() {
    let buf = BotLogBuffer::new(0);
    buf.push(bot_entry("Googlebot", "/a"));
    buf.push(bot_entry("Googlebot", "/b"));
    assert!(buf.snapshot().is_empty());
    assert_eq!(buf.capacity(), 0);
}

#[test]
fn buffer_evicts_oldest_on_overflow() {
    let buf = BotLogBuffer::new(3);
    for i in 0..5 {
        buf.push(bot_entry("Googlebot", &format!("/p{i}")));
    }
    let snap = buf.snapshot();
    assert_eq!(snap.len(), 3);
    assert_eq!(snap[0].path, "/p2");
    assert_eq!(snap[1].path, "/p3");
    assert_eq!(snap[2].path, "/p4");
}

#[test]
fn buffer_snapshot_chronological_order() {
    let buf = BotLogBuffer::new(10);
    buf.push(bot_entry("Googlebot", "/a"));
    buf.push(bot_entry("Googlebot", "/b"));
    buf.push(bot_entry("Googlebot", "/c"));
    let snap = buf.snapshot();
    let paths: Vec<&str> = snap.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, vec!["/a", "/b", "/c"]);
}

#[test]
fn entry_roundtrips_through_json() {
    // The wire format MUST be stable so jq / DuckDB queries
    // pin on the field names. We inspect the `Value` tree
    // directly rather than deserialising back into `BotLogEntry`
    // because the latter has `&'static str` fields whose
    // `Deserialize` impl only satisfies `Deserialize<'static>`,
    // and `serde_json::from_value` requires the more general
    // bound. Pinning the field names via `Value` asserts the
    // same property without the lifetime mismatch.
    let e = bot_entry("Mozilla/5.0 (compatible; Googlebot/2.1)", "/sitemap.xml");
    let v: serde_json::Value = serde_json::to_value(&e).unwrap();

    assert_eq!(v["host"], "example.com");
    assert_eq!(v["path"], "/sitemap.xml");
    assert_eq!(v["bot_name"], "Googlebot");
    assert_eq!(v["bot_vendor"], "Google");
    assert_eq!(v["bot_category"], "search_engine");
    assert_eq!(v["status"], 200);
    assert_eq!(v["duration_ms"], 12);
    assert_eq!(v["method"], "GET");
    assert!(v["ua"].as_str().unwrap().contains("Googlebot"));
    // `referer` is `Option<String>` with `skip_serializing_if = "Option::is_none"`,
    // so it must NOT appear in the wire format when None.
    assert!(v.get("referer").is_none(), "referer leaked into wire JSON");
}

#[test]
fn entry_serializes_bot_category_as_snake_case() {
    let e = bot_entry("Googlebot", "/");
    let json = serde_json::to_string(&e).unwrap();
    // The label is the crate's wire label (`BotCategory::as_str`),
    // not a serde rename of the variant name.
    assert!(
        json.contains("\"bot_category\":\"search_engine\""),
        "{json}"
    );
    // And it must NOT contain the Rust debug repr.
    assert!(!json.contains("SearchEngine"), "{json}");
}

#[test]
fn entry_omits_referer_when_none() {
    let e = bot_entry("Googlebot", "/");
    let json = serde_json::to_string(&e).unwrap();
    // skip_serializing_if makes the JSONL row lean.
    assert!(!json.contains("referer"), "{json}");
}

#[test]
fn enqueue_does_not_block_under_load() {
    // Sanity: enqueueing 100k entries from the test thread
    // must not block for more than a couple of ms — this is
    // the property that keeps pingora workers responsive.
    //
    // The measurement is a wall clock, and this binary runs 500+
    // tests in parallel: how much CPU the other threads happen
    // to steal while this one runs decides the number. The
    // **fastest** of five batches is therefore the sample that
    // comes closest to the cost of the enqueue path itself, and
    // it is the one the budget is checked against. A regression
    // that makes `enqueue` block slows down *every* batch, so it
    // still fails the budget — what a single sample could not
    // tell apart from the suite's own noise.
    //
    // Five, not three: the first batches pay for the cold heap
    // (the queue's pages, the allocator's arenas), so the fastest
    // of three is still the third batch — a warm-up — and moves
    // with the machine's load. The fifth batch is the steady
    // state, and the budget then has a margin of about half.
    let writer = BotLogWriter::new(PathBuf::from("/tmp/pangolin-bot-test-does-not-exist"));
    let mut elapsed = std::time::Duration::MAX;
    for _ in 0..5 {
        let start = std::time::Instant::now();
        for i in 0..100_000 {
            writer.enqueue(bot_entry("Googlebot", &format!("/p{i}")));
        }
        let batch = start.elapsed();
        if batch < elapsed {
            elapsed = batch;
        }
    }
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "100k enqueues took {elapsed:?} (best of five); expected < 500ms"
    );
}

/// Gap #2 fix: when the queue is saturated, the hot-path
/// `enqueue` drops the **oldest** entry and bumps a process-
/// lifetime counter so operators can see the saturation. This
/// pins both halves of the contract:
///
///   1. The queue length is bounded at [`MAX_QUEUE`].
///   2. `dropped_total()` advances monotonically with each drop.
#[test]
fn enqueue_drops_oldest_when_queue_full_and_counts_drops() {
    let writer = BotLogWriter::new(PathBuf::from("/tmp/pangolin-test-no-write"));
    assert_eq!(writer.dropped_total(), 0);

    // Saturate the queue. None of these can be drained (no
    // task is running) so we expect MAX_QUEUE entries sitting
    // in the deque, no drops yet.
    for i in 0..MAX_QUEUE {
        writer.enqueue(bot_entry("Googlebot", &format!("/p{i}")));
    }
    assert_eq!(writer.dropped_total(), 0, "no drops while filling to cap");

    // One more entry — should evict the oldest, bump counter.
    writer.enqueue(bot_entry("Googlebot", "/overflow-1"));
    assert_eq!(writer.dropped_total(), 1);

    // Many more — counter advances monotonically.
    for _ in 0..50 {
        writer.enqueue(bot_entry("Googlebot", "/overflow"));
    }
    assert_eq!(writer.dropped_total(), 51);
}

#[tokio::test]
async fn drain_and_write_appends_to_file() {
    // End-to-end: enqueue 3 entries, run a single drain, verify
    // the file contains 3 lines.
    let dir = tempfile::tempdir().unwrap();
    let writer = BotLogWriter::new(dir.path().to_path_buf());
    writer.enqueue(bot_entry("Googlebot", "/a"));
    writer.enqueue(bot_entry("Googlebot", "/b"));
    writer.enqueue(bot_entry("Googlebot", "/c"));
    writer.inner.drain_and_write().await;

    let today = Utc::now().date_naive();
    let path = file_path_for(dir.path(), today);
    let body = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 3, "expected 3 JSONL lines, got: {body}");
    for line in &lines {
        // Each line is a parseable JSON object.
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["bot_name"], "Googlebot");
    }
}

#[tokio::test]
async fn rotation_opens_new_file_on_date_change() {
    // Force a rotation by mutating `current_date` to yesterday
    // and re-running ensure_open. The new file is created and
    // the old one's data is preserved on disk (we don't track
    // the old path; this test only checks that today's file is
    // empty after the rotation).
    let dir = tempfile::tempdir().unwrap();
    let writer = BotLogWriter::new(dir.path().to_path_buf());

    // Open for today.
    let today = Utc::now().date_naive();
    writer.inner.ensure_open(today).await.unwrap();
    writer.inner.drain_and_write().await; // empty queue, no-op

    // Force-rotate to yesterday.
    let yesterday = today.pred_opt().unwrap();
    *writer.inner.current_date.lock() = Some(yesterday);
    // Close the file handle so ensure_open reopens.
    *writer.inner.file.lock().await = None;

    writer.inner.ensure_open(today).await.unwrap();
    // current_date should be today again, file handle present.
    assert_eq!(*writer.inner.current_date.lock(), Some(today));
    assert!(writer.inner.file.lock().await.is_some());

    // Drop a batch and drain — must land in today's file.
    writer.enqueue(bot_entry("Googlebot", "/after-rotation"));
    writer.inner.drain_and_write().await;

    let path = file_path_for(dir.path(), today);
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(body.contains("/after-rotation"), "{body}");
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
    let writer = BotLogWriter::new(dir.path().to_path_buf());

    // Five batches, written without the background task: every
    // batch is one drain, and a batch must not cost a disk barrier.
    for i in 0..5 {
        writer.enqueue(bot_entry("Googlebot", &format!("/p{i}")));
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
    writer.enqueue(bot_entry("Googlebot", "/last"));
    writer.shutdown();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;

    assert_eq!(
        writer.inner.fsync_count.load(Ordering::Relaxed),
        1,
        "the shutdown fdatasyncs once — not once per batch"
    );
    let body = std::fs::read_to_string(&path).unwrap();
    assert_eq!(body.lines().count(), 6, "{body}");
    for line in body.lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["bot_name"], "Googlebot");
    }
}

/// A burst of entries becomes **one** batch.
///
/// The writer waits a short window after a wake-up, so the entries
/// that arrive inside it are written together: the batch count is
/// decided by the clock and not by the arrival rate (issue #336).
#[tokio::test]
async fn jsonl_writer_coalesces_a_burst_into_one_batch() {
    let dir = tempfile::tempdir().unwrap();
    let writer = BotLogWriter::new(dir.path().to_path_buf());
    let task = tokio::spawn(writer.clone().run());

    for i in 0..100 {
        writer.enqueue(bot_entry("Googlebot", &format!("/p{i}")));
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

// ── History reader (stage-3) ──────────────────────────────────────
//
// Coverage matrix:
//   list_dates          — empty / missing dir, ignore non-JSONL,
//                         newest-first sort, parse failures
//   file_size_for       — missing file → 0, existing file → bytes
//   query_history       — empty file, paginate newest-first,
//                         each filter dimension, corrupt-line
//                         tolerance, page-past-end

/// Build a `BotLogEntry` with a configurable bot name/vendor/category
/// (the file-scoped `bot_entry` only emits Googlebot, which is fine
/// for the buffer tests but not enough to test cross-bot filtering).
fn bot_entry_with(
    name: &'static str,
    vendor: &'static str,
    host: &str,
    path: &str,
    ts_offset_ms: i64,
) -> BotLogEntry {
    let access = AccessLogEntry {
        timestamp: Utc::now() + chrono::Duration::milliseconds(ts_offset_ms),
        method: "GET".into(),
        path: path.into(),
        host: host.into(),
        status: 200,
        duration_ms: 5,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "10.0.0.1".into(),
        user_agent: Some("Mozilla/5.0 (compatible; testbot)".into()),
        referer: None,
        cache_hit: None,
    };
    let identity = BotIdentity {
        name: name.into(),
        vendor: vendor.into(),
        category: BotCategory::SearchEngine,
    };
    BotLogEntry::from_access_log(&access, identity).unwrap()
}

/// Write a JSONL file for `date` with the given entries. Used by
/// the query_history tests to seed files without touching the writer.
fn seed_file(dir: &Path, date: NaiveDate, entries: &[BotLogEntry]) {
    let path = file_path_for(dir, date);
    let mut body = String::new();
    for e in entries {
        body.push_str(&serde_json::to_string(e).unwrap());
        body.push('\n');
    }
    std::fs::write(&path, body).unwrap();
}

#[test]
fn list_dates_returns_empty_for_missing_dir() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist");
    let dates = list_dates(&missing).unwrap();
    assert!(dates.is_empty());
}

#[test]
fn list_dates_returns_empty_for_empty_dir() {
    let dir = tempfile::tempdir().unwrap();
    let dates = list_dates(dir.path()).unwrap();
    assert!(dates.is_empty());
}

#[test]
fn list_dates_ignores_non_matching_files() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    // Real file we want to surface.
    seed_file(dir.path(), today, &[]);
    // Noise — none of these match `bot-YYYY-MM-DD.jsonl`.
    std::fs::write(dir.path().join("readme.txt"), b"notes").unwrap();
    std::fs::write(dir.path().join("bot-2026-99-99.jsonl"), b"bad date").unwrap();
    std::fs::write(dir.path().join("bot-2026-09-19.txt"), b"wrong ext").unwrap();
    std::fs::write(dir.path().join(".bot-2026-09-18.jsonl"), b"dotfile").unwrap();

    let dates = list_dates(dir.path()).unwrap();
    assert_eq!(dates.len(), 1);
    assert_eq!(dates[0], today);
}

#[test]
fn list_dates_returns_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let d1 = NaiveDate::from_ymd_opt(2026, 9, 17).unwrap();
    let d2 = NaiveDate::from_ymd_opt(2026, 9, 19).unwrap();
    let d3 = NaiveDate::from_ymd_opt(2026, 9, 18).unwrap();
    // Seed in non-chronological order to prove sorting isn't
    // accidental.
    seed_file(dir.path(), d1, &[]);
    seed_file(dir.path(), d2, &[]);
    seed_file(dir.path(), d3, &[]);

    let dates = list_dates(dir.path()).unwrap();
    assert_eq!(dates, vec![d2, d3, d1]);
}

#[test]
fn file_size_for_missing_returns_zero() {
    let dir = tempfile::tempdir().unwrap();
    let missing = NaiveDate::from_ymd_opt(2099, 1, 1).unwrap();
    assert_eq!(file_size_for(dir.path(), missing).unwrap(), 0);
}

#[test]
fn file_size_for_existing_returns_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    seed_file(
        dir.path(),
        today,
        &[bot_entry_with("Googlebot", "Google", "example.com", "/", 0)],
    );
    let size = file_size_for(dir.path(), today).unwrap();
    assert!(size > 0, "expected non-zero size, got {size}");
}

#[test]
fn query_history_missing_file_returns_empty_page() {
    let dir = tempfile::tempdir().unwrap();
    let missing = NaiveDate::from_ymd_opt(2099, 1, 1).unwrap();
    let q = BotHistoryQuery {
        date: missing,
        exact: false,
        bot_name: None,
        host: None,
        path: None,
        status: None,
        method: None,
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert!(page.entries.is_empty());
    assert_eq!(page.total_after_filter, 0);
    assert_eq!(page.file_bytes, 0);
}

#[test]
fn query_history_empty_file_returns_empty_page() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    seed_file(dir.path(), today, &[]);
    let q = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: None,
        path: None,
        status: None,
        method: None,
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert!(page.entries.is_empty());
    assert_eq!(page.total_after_filter, 0);
}

#[test]
fn query_history_paginates_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    // 7 entries, increasing timestamps so newest is the last
    // entry written. `query_history` reverses to newest-first
    // before paginating.
    let entries: Vec<BotLogEntry> = (0..7)
        .map(|i| {
            bot_entry_with(
                "Googlebot",
                "Google",
                "example.com",
                &format!("/p{i}"),
                i * 1000,
            )
        })
        .collect();
    seed_file(dir.path(), today, &entries);

    let mk_q = |page: usize, size: usize| BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: None,
        path: None,
        status: None,
        method: None,
        client_ip: None,
        page,
        page_size: size,
    };

    // Page 1, size 3 → newest 3: /p6 /p5 /p4
    let p1 = query_history(dir.path(), &mk_q(1, 3)).unwrap();
    assert_eq!(p1.total_after_filter, 7);
    let paths1: Vec<&str> = p1.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths1, vec!["/p6", "/p5", "/p4"]);

    // Page 2 → /p3 /p2 /p1
    let p2 = query_history(dir.path(), &mk_q(2, 3)).unwrap();
    let paths2: Vec<&str> = p2.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths2, vec!["/p3", "/p2", "/p1"]);

    // Page 3 (partial) → /p0
    let p3 = query_history(dir.path(), &mk_q(3, 3)).unwrap();
    let paths3: Vec<&str> = p3.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths3, vec!["/p0"]);

    // Page past end → empty vec, total unchanged.
    let p4 = query_history(dir.path(), &mk_q(4, 3)).unwrap();
    assert!(p4.entries.is_empty());
    assert_eq!(p4.total_after_filter, 7);
}

#[test]
fn query_history_filters_by_bot_name() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    let entries = vec![
        bot_entry_with("Googlebot", "Google", "a.example.com", "/", 0),
        bot_entry_with("bingbot", "Microsoft", "b.example.com", "/", 1000),
        bot_entry_with("Googlebot", "Google", "c.example.com", "/", 2000),
    ];
    seed_file(dir.path(), today, &entries);

    let q = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: Some("Googlebot".into()),
        host: None,
        path: None,
        status: None,
        method: None,
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert_eq!(page.total_after_filter, 2);
    assert!(page.entries.iter().all(|e| e.bot_name == "Googlebot"));
}

#[test]
fn query_history_filters_by_host_substring() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    let entries = vec![
        bot_entry_with("Googlebot", "Google", "www.example.com", "/", 0),
        bot_entry_with("Googlebot", "Google", "api.example.org", "/", 1000),
        bot_entry_with("Googlebot", "Google", "other.net", "/", 2000),
    ];
    seed_file(dir.path(), today, &entries);

    let q = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: Some("example".into()),
        path: None,
        status: None,
        method: None,
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert_eq!(page.total_after_filter, 2);
    assert!(page.entries.iter().all(|e| e.host.contains("example")));
}

/// Regression: the stats page's `entries` link opens History with
/// a host and path that name one exact group. With the default
/// substring match, `/` listed every path and `a.com` also
/// listed `data.com` (because `"a.com"` is a substring of
/// `"data.com"`), so the rows did not add up to the count on
/// the stats row. `exact` pins both to equality.
#[test]
fn query_history_exact_matches_whole_host_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    let entries = vec![
        bot_entry_with("Googlebot", "Google", "a.com", "/", 0),
        bot_entry_with("Googlebot", "Google", "a.com", "/x", 1000),
        bot_entry_with("Googlebot", "Google", "a.com", "/xyz", 2000),
        bot_entry_with("Googlebot", "Google", "data.com", "/x", 3000),
    ];
    seed_file(dir.path(), today, &entries);

    let query = |exact: bool, host: &str, path: &str| BotHistoryQuery {
        date: today,
        exact,
        host: Some(host.into()),
        path: Some(path.into()),
        page: 1,
        page_size: 50,
        ..Default::default()
    };

    // Substring: `a.com` matches `data.com` too (`"a.com"` is a
    // substring of `"data.com"`), and `/` matches every path
    // — so all four rows are returned.
    let sub = query_history(dir.path(), &query(false, "a.com", "/")).unwrap();
    assert_eq!(
        sub.total_after_filter, 4,
        "substring matches bleed into data.com and every path"
    );

    // Exact: only the one (a.com, /) row.
    let root = query_history(dir.path(), &query(true, "a.com", "/")).unwrap();
    assert_eq!(root.total_after_filter, 1);
    assert_eq!(root.entries[0].host, "a.com");
    assert_eq!(root.entries[0].path, "/");

    // Exact: `/x` excludes `/xyz` and the data.com row.
    let x = query_history(dir.path(), &query(true, "a.com", "/x")).unwrap();
    assert_eq!(x.total_after_filter, 1, "not /xyz, not data.com/x");
    assert_eq!(x.entries[0].host, "a.com");
    assert_eq!(x.entries[0].path, "/x");
}

#[test]
fn query_history_filters_by_path_substring() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    let entries = vec![
        bot_entry_with("Googlebot", "Google", "a.com", "/sitemap.xml", 0),
        bot_entry_with("Googlebot", "Google", "b.com", "/robots.txt", 1000),
        bot_entry_with("Googlebot", "Google", "c.com", "/sitemap.xml", 2000),
    ];
    seed_file(dir.path(), today, &entries);

    let q = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: None,
        path: Some("sitemap".into()),
        status: None,
        method: None,
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert_eq!(page.total_after_filter, 2);
    assert!(page.entries.iter().all(|e| e.path.contains("sitemap")));
}

#[test]
fn query_history_filters_by_status_and_method() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    let mut e1 = bot_entry_with("Googlebot", "Google", "a.com", "/a", 0);
    e1.status = 200;
    let mut e2 = bot_entry_with("Googlebot", "Google", "b.com", "/b", 1000);
    e2.status = 404;
    e2.method = "POST".into();
    let mut e3 = bot_entry_with("Googlebot", "Google", "c.com", "/c", 2000);
    e3.status = 200;
    seed_file(dir.path(), today, &[e1, e2, e3]);

    // status=200 → 2 entries
    let q_status = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: None,
        path: None,
        status: Some(200),
        method: None,
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let p_status = query_history(dir.path(), &q_status).unwrap();
    assert_eq!(p_status.total_after_filter, 2);

    // method=POST → 1 entry
    let q_method = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: None,
        path: None,
        status: None,
        method: Some("post".into()), // case-insensitive
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let p_method = query_history(dir.path(), &q_method).unwrap();
    assert_eq!(p_method.total_after_filter, 1);
    assert_eq!(p_method.entries[0].method, "POST");

    // status=200 AND method=POST → 0 entries
    let q_both = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: None,
        path: None,
        status: Some(200),
        method: Some("POST".into()),
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let p_both = query_history(dir.path(), &q_both).unwrap();
    assert_eq!(p_both.total_after_filter, 0);
    assert!(p_both.entries.is_empty());
}

#[test]
fn query_history_filters_by_client_ip_substring() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    let mut e1 = bot_entry_with("Googlebot", "Google", "a.com", "/", 0);
    e1.client_ip = "66.249.66.1".into();
    let mut e2 = bot_entry_with("Googlebot", "Google", "b.com", "/", 1000);
    e2.client_ip = "10.0.0.5".into();
    let mut e3 = bot_entry_with("Googlebot", "Google", "c.com", "/", 2000);
    e3.client_ip = "66.249.66.2".into();
    seed_file(dir.path(), today, &[e1, e2, e3]);

    let q = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: None,
        path: None,
        status: None,
        method: None,
        client_ip: Some("66.249".into()),
        page: 1,
        page_size: 50,
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert_eq!(page.total_after_filter, 2);
}

#[test]
fn query_history_skips_corrupt_lines() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    let path = file_path_for(dir.path(), today);
    let good = bot_entry_with("Googlebot", "Google", "a.com", "/", 0);
    let mut body = String::new();
    body.push_str(&serde_json::to_string(&good).unwrap());
    body.push('\n');
    body.push_str("this is not json\n");
    body.push_str("{}\n"); // valid JSON, wrong shape
    body.push_str(&serde_json::to_string(&good).unwrap());
    body.push('\n');
    body.push('\n'); // empty trailing line — must be skipped silently
    std::fs::write(&path, body).unwrap();

    let q = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: None,
        path: None,
        status: None,
        method: None,
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert_eq!(page.total_after_filter, 2, "both good lines should parse");
}

#[test]
fn query_history_reports_file_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let today = Utc::now().date_naive();
    let entries = vec![
        bot_entry_with("Googlebot", "Google", "a.com", "/", 0),
        bot_entry_with("Googlebot", "Google", "b.com", "/", 1000),
    ];
    seed_file(dir.path(), today, &entries);
    let q = BotHistoryQuery {
        date: today,
        exact: false,
        bot_name: None,
        host: None,
        path: None,
        status: None,
        method: None,
        client_ip: None,
        page: 1,
        page_size: 50,
    };
    let page = query_history(dir.path(), &q).unwrap();
    assert!(page.file_bytes > 0);
    // file_bytes must match what `file_size_for` reports — they're
    // computed via different paths (read body vs stat) and any
    // divergence would confuse the date sidebar.
    assert_eq!(page.file_bytes, file_size_for(dir.path(), today).unwrap());
}

// ── Display helpers (stage-3) ────────────────────────────────────
//
// Pin the wire format the history page renders so a future
// refactor that touches one of the formatters can't silently
// break visual consistency with the live-tail page.

#[test]
fn timestamp_local_format_is_stable() {
    let access = entry(Some("Googlebot"));
    let e = BotLogEntry::from_access_log(&access, bot()).unwrap();
    let s = e.timestamp_local();
    // `YYYY-MM-DD HH:MM:SS.mmm` — same shape as the JS
    // formatTime() on the live-tail page so the two views look
    // identical to an operator.
    let parts: Vec<&str> = s.split(' ').collect();
    assert_eq!(parts.len(), 2, "expected 2 segments: {s}");
    let date_parts: Vec<&str> = parts[0].split('-').collect();
    assert_eq!(date_parts.len(), 3, "expected YYYY-MM-DD: {s}");
    assert_eq!(date_parts[0].len(), 4, "year 4 digits: {s}");
    let time_parts: Vec<&str> = parts[1].split('.').collect();
    assert_eq!(time_parts.len(), 2, "expected HH:MM:SS.mmm: {s}");
    assert_eq!(
        time_parts[0].split(':').count(),
        3,
        "expected HH:MM:SS: {s}"
    );
    assert_eq!(time_parts[1].len(), 3, "millis 3 digits: {s}");
}

#[test]
fn status_class_buckets_match_live_tail() {
    // The live-tail page's `statusClass()` returns the same
    // tokens. Pinning here ensures a refactor of one site
    // doesn't silently desync from the other.
    let cases: &[(u16, &str)] = &[
        (200, "text-green-600"),
        (299, "text-green-600"),
        (300, "text-blue-600"),
        (399, "text-blue-600"),
        (404, "text-yellow-700"),
        (499, "text-yellow-700"),
        (500, "text-red-600"),
        (599, "text-red-600"),
    ];
    for (code, want_prefix) in cases {
        let mut access = entry(Some("Googlebot"));
        access.status = *code;
        let e = BotLogEntry::from_access_log(&access, bot()).unwrap();
        let cls = e.status_class();
        assert!(
            cls.contains(want_prefix),
            "status {code} → {cls} (expected prefix {want_prefix})"
        );
    }
}

#[test]
fn category_class_handles_all_categories() {
    // Make sure the `match` in `category_class` covers every
    // variant — adding a new `BotCategory` would otherwise
    // cause a non-exhaustive match warning (good), but we
    // also want a runtime guarantee the class string is
    // non-empty so the table cell renders styled.
    let cases = [
        (BotCategory::SearchEngine, true),
        (BotCategory::AiBot, true),
        (BotCategory::Social, true),
        (BotCategory::Monitoring, true),
        (BotCategory::AdsBot, true),
    ];
    for (cat, want_non_empty) in cases {
        let access = entry(Some("testbot"));
        let identity = BotIdentity {
            name: "testbot".into(),
            vendor: "test".into(),
            category: cat,
        };
        let e = BotLogEntry::from_access_log(&access, identity).expect("from_access_log");
        let cls = e.category_class();
        assert_eq!(
            !cls.is_empty(),
            want_non_empty,
            "category {cat:?} → empty class"
        );
    }
}

#[test]
fn duration_ms_human_buckets_match_live_tail() {
    let cases: &[(u64, &str)] = &[
        (0, "0 ms"),
        (1, "1 ms"),
        (999, "999 ms"),
        (1000, "1.00 s"),
        (1234, "1.23 s"),
        (60_000, "60.00 s"),
    ];
    for (ms, want) in cases {
        let mut access = entry(Some("Googlebot"));
        access.duration_ms = *ms;
        let e = BotLogEntry::from_access_log(&access, bot()).unwrap();
        assert_eq!(e.duration_ms_human(), *want, "for ms={ms}");
    }
}

fn stats_line(
    name: &'static str,
    vendor: &'static str,
    host: &str,
    path: &str,
    status: u16,
    ts: DateTime<Utc>,
) -> BotLogEntry {
    let mut entry = bot_entry_with(name, vendor, host, path, 0);
    entry.status = status;
    entry.timestamp = ts;
    entry
}

/// One file, two hosts. Selecting `a.com` must not pick up a
/// suffix/prefix lookalike, must merge repeat crawls of the same
/// path, and must keep the later status as last_status.
#[test]
fn history_stats_groups_one_file_by_host_bot_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let t0 = DateTime::parse_from_rfc3339("2026-10-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let t1 = t0 + chrono::Duration::seconds(10);
    let entries = vec![
        stats_line("googlebot", "Google", "a.com", "/x", 200, t0),
        stats_line("googlebot", "Google", "a.com", "/x", 404, t1),
        stats_line("googlebot", "Google", "a.com", "/y", 200, t0),
        stats_line("bingbot", "Microsoft", "a.com", "/x", 200, t0),
        stats_line("googlebot", "Google", "a.com.extra", "/nope", 200, t0),
        stats_line("googlebot", "Google", "na.com", "/nope2", 200, t0),
    ];
    seed_file(dir.path(), day, &entries);

    let stats = query_history_stats(
        dir.path(),
        &BotHistoryStatsQuery {
            date: day,
            host: Some("a.com".into()),
            bot_name: None,
            path: None,
            url_limit: 50,
        },
    )
    .unwrap();

    let a = stats.hosts.iter().find(|h| h.host == "a.com").unwrap();
    assert_eq!(a.hits, 4);
    assert_eq!(a.distinct_bots, 2);
    assert!(stats.hosts.iter().any(|h| h.host == "a.com.extra"));
    assert!(stats.hosts.iter().any(|h| h.host == "na.com"));

    assert_eq!(stats.bots.len(), 2);
    assert_eq!(stats.bots[0].bot_name, "googlebot");
    assert_eq!(stats.bots[0].hits, 3);
    assert_eq!(stats.bots[0].unique_urls, 2);
    assert_eq!(stats.bots[0].last_status, 404);
    assert_eq!(stats.bots[1].bot_name, "bingbot");
    assert_eq!(stats.bots[1].hits, 1);

    assert_eq!(stats.url_total, 2);
    assert_eq!(stats.urls[0].path, "/x");
    assert_eq!(stats.urls[0].host, "a.com");
    assert!(stats.urls[0].bot_name.is_empty());
    assert_eq!(stats.urls[0].bots_label, "googlebot 2 · bingbot 1");
    assert_eq!(stats.urls[0].hits, 3);
    assert_eq!(stats.urls[0].last_status, 404);
    assert_eq!(stats.urls[1].path, "/y");
    assert_eq!(stats.urls[1].hits, 1);
    assert_eq!(stats.urls[1].bot_name, "googlebot");
    assert!(
        stats
            .urls
            .iter()
            .all(|u| u.path != "/nope" && u.path != "/nope2")
    );
}

/// `bot_name` narrows the URL table only. The bot table stays
/// complete so the UI can switch bots from the same response.
#[test]
fn history_stats_bot_filter_narrows_urls_only() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 2).unwrap();
    let ts = DateTime::parse_from_rfc3339("2026-10-02T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    seed_file(
        dir.path(),
        day,
        &[
            stats_line("googlebot", "Google", "a.com", "/g", 200, ts),
            stats_line("bingbot", "Microsoft", "a.com", "/b", 200, ts),
        ],
    );
    let stats = query_history_stats(
        dir.path(),
        &BotHistoryStatsQuery {
            date: day,
            host: Some("a.com".into()),
            bot_name: Some("bingbot".into()),
            path: None,
            url_limit: 50,
        },
    )
    .unwrap();
    assert_eq!(stats.bots.len(), 2);
    assert_eq!(stats.urls.len(), 1);
    assert_eq!(stats.urls[0].bot_name, "bingbot");
    assert_eq!(stats.urls[0].bots_label, "bingbot 1");
    assert_eq!(stats.urls[0].path, "/b");
    assert_eq!(stats.url_total, 1);
}

/// Opening a path shows the bots that hit it, with hit counts
/// for that path only. Other paths crawled by the same bot
/// stay out of the bot row.
#[test]
fn history_stats_path_drill_counts_hits_on_that_path_only() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 5).unwrap();
    let t0 = DateTime::parse_from_rfc3339("2026-10-05T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let t1 = t0 + chrono::Duration::seconds(10);
    seed_file(
        dir.path(),
        day,
        &[
            stats_line("googlebot", "Google", "a.com", "/x", 200, t0),
            stats_line("googlebot", "Google", "a.com", "/x", 404, t1),
            stats_line("googlebot", "Google", "a.com", "/y", 200, t0),
            stats_line("bingbot", "Microsoft", "a.com", "/x", 200, t0),
        ],
    );
    let stats = query_history_stats(
        dir.path(),
        &BotHistoryStatsQuery {
            date: day,
            host: Some("a.com".into()),
            bot_name: None,
            path: Some("/x".into()),
            url_limit: 50,
        },
    )
    .unwrap();
    assert_eq!(stats.bots.len(), 2);
    assert_eq!(stats.bots[0].bot_name, "googlebot");
    assert_eq!(stats.bots[0].hits, 2);
    assert_eq!(stats.bots[0].unique_urls, 1);
    assert_eq!(stats.bots[0].last_status, 404);
    assert_eq!(stats.bots[1].bot_name, "bingbot");
    assert_eq!(stats.bots[1].hits, 1);
    assert!(stats.urls.iter().all(|u| u.path == "/x"));
    assert_eq!(stats.url_total, 1);
}

/// The summary keeps crawl files and non-200 paths even when
/// the healthy-path display limit would have dropped them.
/// Counts are paths, using each path's last status.
#[test]
fn history_stats_pins_attention_paths_past_the_display_limit() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 8).unwrap();
    let t0 = DateTime::parse_from_rfc3339("2026-10-08T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    seed_file(
        dir.path(),
        day,
        &[
            stats_line("googlebot", "Google", "a.com", "/popular", 200, t0),
            stats_line("googlebot", "Google", "a.com", "/popular", 200, t0),
            stats_line("googlebot", "Google", "a.com", "/gone", 404, t0),
            stats_line("googlebot", "Google", "a.com", "/old", 301, t0),
            stats_line("googlebot", "Google", "a.com", "/boom", 500, t0),
            stats_line("googlebot", "Google", "a.com", "/robots.txt", 200, t0),
            stats_line("googlebot", "Google", "a.com", "/sitemap.xml", 404, t0),
        ],
    );
    let stats = query_history_stats(
        dir.path(),
        &BotHistoryStatsQuery {
            date: day,
            host: Some("a.com".into()),
            bot_name: None,
            path: None,
            url_limit: 1,
        },
    )
    .unwrap();
    assert_eq!(stats.url_total, 6);
    assert_eq!(stats.paths_404, 2);
    assert_eq!(stats.paths_301, 1);
    assert_eq!(stats.paths_5xx, 1);
    let paths: Vec<&str> = stats.urls.iter().map(|u| u.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "/robots.txt",
            "/sitemap.xml",
            "/boom",
            "/gone",
            "/old",
            "/popular",
        ]
    );
}

/// No host filter still returns both dimensions for the whole
/// file. The same path on two hosts stays two rows; one bot's
/// hits add up across those hosts.
#[test]
fn history_stats_whole_file_groups_by_bot_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 10, 4).unwrap();
    let ts = DateTime::parse_from_rfc3339("2026-10-04T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    seed_file(
        dir.path(),
        day,
        &[
            stats_line("googlebot", "Google", "a.com", "/x", 200, ts),
            stats_line("bingbot", "Microsoft", "a.com", "/x", 200, ts),
            stats_line("googlebot", "Google", "b.com", "/x", 200, ts),
        ],
    );
    let stats = query_history_stats(
        dir.path(),
        &BotHistoryStatsQuery {
            date: day,
            host: None,
            bot_name: None,
            path: None,
            url_limit: 50,
        },
    )
    .unwrap();
    assert_eq!(stats.bots.len(), 2);
    assert_eq!(stats.bots[0].bot_name, "googlebot");
    assert_eq!(stats.bots[0].hits, 2);
    assert_eq!(stats.bots[0].unique_urls, 2);
    assert_eq!(stats.bots[1].bot_name, "bingbot");
    assert_eq!(stats.bots[1].hits, 1);

    assert_eq!(stats.url_total, 2);
    let a = stats.urls.iter().find(|u| u.host == "a.com").unwrap();
    assert_eq!(a.path, "/x");
    assert_eq!(a.hits, 2);
    assert_eq!(a.bots_label, "bingbot 1 · googlebot 1");
    let b = stats.urls.iter().find(|u| u.host == "b.com").unwrap();
    assert_eq!(b.path, "/x");
    assert_eq!(b.hits, 1);
    assert_eq!(b.bot_name, "googlebot");
}

/// Past the path cap, bot hit counts still include the dropped
/// paths. The URL table only retains the first `url_cap` paths.
#[test]
fn history_stats_url_cap_keeps_bot_hits_exact() {
    let ts = DateTime::parse_from_rfc3339("2026-10-03T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let entries = [
        stats_line("googlebot", "Google", "a.com", "/a", 200, ts),
        stats_line("googlebot", "Google", "a.com", "/b", 200, ts),
        stats_line("googlebot", "Google", "a.com", "/a", 200, ts),
    ];
    let mut body = String::new();
    for entry in &entries {
        body.push_str(&serde_json::to_string(entry).unwrap());
        body.push('\n');
    }
    body.push_str("not json\n");
    let stats = summarize_lines(
        &body,
        &SummarizeOpts {
            host: Some("a.com"),
            bot_name: None,
            path: None,
            url_limit: 10,
            url_cap: 1,
        },
    );
    assert!(stats.urls_capped);
    assert_eq!(stats.bots.len(), 1);
    assert_eq!(stats.bots[0].hits, 3);
    assert_eq!(stats.bots[0].unique_urls, 1);
    assert_eq!(stats.urls.len(), 1);
    assert_eq!(stats.urls[0].path, "/a");
    assert_eq!(stats.urls[0].hits, 2);
}

/// `write_dev_fixture` must refuse to overwrite a file that
/// already holds real bot traffic — otherwise `make init-data`
/// silently wipes the last 7 days the operator was about to
/// investigate. The fixture's hosts all live under
/// `*.example.com`, so a line on `shop.acme.com` fails the
/// check. `force=true` still goes through, and the test
/// covers that path too.
#[test]
fn write_dev_fixture_refuses_to_overwrite_real_traffic() {
    let dir = tempfile::tempdir().unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 10, 12).unwrap();
    // Drop a single real-looking line on today's file.
    std::fs::create_dir_all(dir.path()).unwrap();
    let path = file_path_for(dir.path(), today);
    let real_entry = crate::bot_log::BotLogEntry::from_access_log(
        &crate::events::AccessLogEntry {
            timestamp: chrono::Utc::now(),
            method: "GET".into(),
            path: "/products/widget".into(),
            host: "shop.acme.com".into(),
            status: 200,
            duration_ms: 12,
            backend: "direct:127.0.0.1:8080".into(),
            client_ip: "203.0.113.7".into(),
            user_agent: Some("Mozilla/5.0 (compatible; Googlebot/2.1)".into()),
            referer: None,
            cache_hit: None,
        },
        crate::bot::BotIdentity {
            name: "googlebot".into(),
            vendor: "Google".into(),
            category: crate::bot::BotCategory::SearchEngine,
        },
    )
    .unwrap();
    let body = serde_json::to_string(&real_entry).unwrap();
    std::fs::write(&path, format!("{body}\n")).unwrap();

    // Without force: refuses, leaves the file alone.
    let err = write_dev_fixture(dir.path(), today, false).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(after, format!("{body}\n"), "real data must not be touched");

    // With force: replaces the file.
    let n = write_dev_fixture(dir.path(), today, true).unwrap();
    assert_eq!(n, DEV_FIXTURE_DAYS);
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("www.example.com"),
        "force=true should have written the fixture: {after}"
    );
    assert!(
        !after.contains("shop.acme.com"),
        "force=true should have replaced the real line: {after}"
    );
}

/// `write_dev_fixture` is allowed to overwrite a file whose
/// first line matches the fixture dev hosts — that path is
/// the common re-run case where the previous fixture is being
/// refreshed.
#[test]
fn write_dev_fixture_overwrites_existing_fixture_data() {
    let dir = tempfile::tempdir().unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 10, 12).unwrap();
    // First run writes the fixture (force=true because the
    // dir is empty, but force is the safe default for any
    // re-run).
    write_dev_fixture(dir.path(), today, true).unwrap();
    let path = file_path_for(dir.path(), today);
    let first_run_bytes = std::fs::metadata(&path).unwrap().len();
    assert!(first_run_bytes > 0);

    // Second run without force: still allowed (the first
    // line is a fixture line), and overwrites the file.
    write_dev_fixture(dir.path(), today, false).unwrap();
    let second_run_bytes = std::fs::metadata(&path).unwrap().len();
    assert_eq!(
        first_run_bytes, second_run_bytes,
        "fixture is deterministic — re-run must produce identical bytes"
    );
}

/// The dev fixture is what `make init-data` writes. History must
/// paginate on the newest file, and Stats must see every bot
/// category on `www.example.com`. The shop host is only present
/// in the three newest files.
#[test]
fn dev_fixture_fills_history_and_stats() {
    let dir = tempfile::tempdir().unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 10, 12).unwrap();
    let written = write_dev_fixture(dir.path(), today, true).unwrap();
    assert_eq!(written, DEV_FIXTURE_DAYS);

    let dates = list_dates(dir.path()).unwrap();
    assert_eq!(dates.len(), DEV_FIXTURE_DAYS);
    assert_eq!(dates[0], today);

    let page = query_history(
        dir.path(),
        &BotHistoryQuery {
            date: today,
            exact: false,
            page: 1,
            page_size: 50,
            ..BotHistoryQuery::default()
        },
    )
    .unwrap();
    assert!(
        page.total_after_filter > 50,
        "newest file should paginate, got {}",
        page.total_after_filter
    );
    let page2 = query_history(
        dir.path(),
        &BotHistoryQuery {
            date: today,
            exact: false,
            page: 2,
            page_size: 50,
            ..BotHistoryQuery::default()
        },
    )
    .unwrap();
    assert!(!page2.entries.is_empty(), "page 2 should have rows");

    let missing = query_history(
        dir.path(),
        &BotHistoryQuery {
            date: today,
            exact: false,
            status: Some(404),
            page: 1,
            page_size: 50,
            ..BotHistoryQuery::default()
        },
    )
    .unwrap();
    assert!(missing.total_after_filter > 0);
    assert!(missing.entries.iter().all(|e| e.path == "/missing"));

    let www = query_history_stats(
        dir.path(),
        &BotHistoryStatsQuery {
            date: today,
            host: Some("www.example.com".into()),
            bot_name: None,
            path: None,
            url_limit: 50,
        },
    )
    .unwrap();
    for name in ["googlebot", "bingbot", "gptbot", "claudebot", "adsbot"] {
        assert!(
            www.bots.iter().any(|b| b.bot_name == name),
            "missing bot {name}"
        );
    }
    assert!(www.urls.iter().any(|u| u.path == "/sitemap.xml"));
    assert!(www.urls.iter().all(|u| u.path != "/health"));

    let shop = query_history_stats(
        dir.path(),
        &BotHistoryStatsQuery {
            date: today,
            host: Some("shop.example.com".into()),
            bot_name: None,
            path: None,
            url_limit: 50,
        },
    )
    .unwrap();
    assert!(shop.urls.iter().any(|u| u.path == "/products/widget"));
}
