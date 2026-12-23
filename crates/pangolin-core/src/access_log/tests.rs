//! The access log's JSONL side-channel (issue #385).
//!
//! The file is the artifact the operator queries with `jq`, so the
//! name, the row shape and the overflow policy are pinned here.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{NaiveDate, Utc};

use super::*;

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
