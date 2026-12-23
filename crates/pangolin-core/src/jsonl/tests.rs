//! The generic JSONL writer's semantics — the contract every side
//! channel inherits (issue #385).
//!
//! The bot log and the referer log keep their own writer tests (they
//! pin that *their* channel did not change); the tests here pin the
//! **mechanism** the three channels share: the file name, the daily
//! rotation, the append mode, the coalescing window, the fdatasync
//! policy, the lazy directory creation and the overflow policy.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::{NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::*;

/// A minimal row: the writer only needs `Serialize`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Row {
    path: String,
}

fn row(path: &str) -> Arc<Row> {
    Arc::new(Row {
        path: path.to_string(),
    })
}

/// A writer over `dir` with the access channel's shape.
fn writer(dir: PathBuf) -> Arc<JsonlWriter<Row>> {
    JsonlWriter::new("access_log", "access", dir, 100)
}

/// The file name is `<prefix>-<UTC date>.jsonl`.
///
/// The name is the operator's contract — `jq` reads
/// `access-2026-09-19.jsonl` — so it is pinned here rather than in
/// each channel's module.
#[test]
fn the_file_name_is_the_prefix_and_the_utc_date() {
    let dir = Path::new("/var/log/pangolin/access");
    let date = NaiveDate::from_ymd_opt(2026, 9, 19).expect("a valid date");
    assert_eq!(
        file_path_for(dir, "access", date),
        dir.join("access-2026-09-19.jsonl")
    );
}

/// The output directory is created on the first write, not before.
///
/// A misconfigured directory must not crash the startup: the writer
/// creates the tree when it needs it, and the gateway serves traffic
/// either way.
#[tokio::test]
async fn the_first_write_creates_the_output_directory() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("logs/access");
    assert!(!missing.exists());

    let writer = writer(missing.clone());
    writer.enqueue(row("/a"));
    writer.drain_and_write().await;

    let today = Utc::now().date_naive();
    let path = file_path_for(&missing, "access", today);
    let body = std::fs::read_to_string(&path).expect("the file must exist");
    assert_eq!(body.lines().count(), 1, "{body}");
}

/// A burst of entries becomes **one** batch.
///
/// The writer waits a short window after a wake-up, so the entries
/// that arrive inside it are written together: the batch count is
/// decided by the clock and not by the arrival rate (issue #336).
#[tokio::test]
async fn a_burst_becomes_one_batch() {
    let dir = tempfile::tempdir().unwrap();
    let writer = writer(dir.path().to_path_buf());
    let task = tokio::spawn(writer.clone().run());

    for i in 0..100 {
        writer.enqueue(row(&format!("/p{i}")));
    }

    // Inside the window nothing is on disk yet.
    tokio::task::yield_now().await;
    let today = Utc::now().date_naive();
    assert_eq!(
        writer.batches.load(Ordering::Relaxed),
        0,
        "the coalescing window has not elapsed yet"
    );
    assert!(
        !file_path_for(dir.path(), "access", today).exists(),
        "nothing is written before the window elapses"
    );

    // After the window the burst is one batch.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while writer.batches.load(Ordering::Relaxed) == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        writer.batches.load(Ordering::Relaxed),
        1,
        "the burst is one batch, not one batch per entry"
    );

    let body = std::fs::read_to_string(file_path_for(dir.path(), "access", today)).unwrap();
    assert_eq!(body.lines().count(), 100, "{body}");

    writer.shutdown();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
}

/// The day change opens a new file and the old one stops growing.
///
/// `ensure_open` is the writer's rotation primitive: it closes the
/// file of the old day (after a flush and an fdatasync) and opens the
/// file of the new one. The rows of the old day are on the storage
/// and are not touched again.
#[tokio::test]
async fn a_day_change_opens_a_new_file_and_the_old_one_stops_growing() {
    let dir = tempfile::tempdir().unwrap();
    let writer = writer(dir.path().to_path_buf());
    let today = Utc::now().date_naive();
    let yesterday = today.pred_opt().expect("yesterday");

    // Today's file, with one row in it.
    writer.ensure_open(today).await.unwrap();
    writer.enqueue(row("/before"));
    writer.drain_and_write().await;
    let today_path = file_path_for(dir.path(), "access", today);
    let before = std::fs::read_to_string(&today_path).unwrap();
    assert_eq!(before.lines().count(), 1, "{before}");

    // Midnight: the writer opens the new day's file.
    writer.ensure_open(yesterday).await.unwrap();
    let yesterday_path = file_path_for(dir.path(), "access", yesterday);
    assert!(
        yesterday_path.exists(),
        "the new day's file must be created"
    );
    assert_eq!(
        *writer.current_date.lock(),
        Some(yesterday),
        "the writer must remember the day it has open"
    );

    // The old file is closed — it does not grow any more.
    assert_eq!(
        std::fs::read_to_string(&today_path).unwrap(),
        before,
        "the finished day's file must not change"
    );
}

/// A restart on the same day **appends** to the existing file.
///
/// The writer opens the file in append mode: a gateway that crashed
/// and came back on the same day must not truncate the rows the
/// previous run had already written.
#[tokio::test]
async fn a_restart_on_the_same_day_appends_to_the_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    // Both of the days the writer could open are seeded: the writer
    // picks the day when it drains, and a midnight rollover between
    // the seeding and the write must not decide the outcome.
    let today = Utc::now().date_naive();
    let mut days = vec![today];
    if let Some(yesterday) = today.pred_opt() {
        days.push(yesterday);
    }
    for day in &days {
        let path = file_path_for(dir.path(), "access", *day);
        std::fs::write(&path, "{\"path\":\"/from-the-previous-run\"}\n").unwrap();
    }

    // A fresh writer — the process restarted.
    let writer = writer(dir.path().to_path_buf());
    writer.enqueue(row("/after-the-restart"));
    writer.drain_and_write().await;

    // The file the writer opened carries both rows; the other day is
    // untouched.
    let bodies: Vec<String> = days
        .iter()
        .map(|day| std::fs::read_to_string(file_path_for(dir.path(), "access", *day)).unwrap())
        .collect();
    let appended = bodies
        .iter()
        .find(|b| b.contains("/after-the-restart"))
        .expect("the writer must have appended to one of the two files");
    assert_eq!(appended.lines().count(), 2, "{appended}");
    assert!(
        appended.contains("/from-the-previous-run"),
        "the previous run's row must survive the restart: {appended}"
    );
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
async fn the_shutdown_flushes_the_last_batch_and_fsyncs_once() {
    let dir = tempfile::tempdir().unwrap();
    let writer = writer(dir.path().to_path_buf());

    // Five batches, written without the background task: every
    // batch is one drain, and a batch must not cost a disk barrier.
    for i in 0..5 {
        writer.enqueue(row(&format!("/p{i}")));
        writer.drain_and_write().await;
    }
    assert_eq!(
        writer.batches.load(Ordering::Relaxed),
        5,
        "one batch per drain"
    );
    assert_eq!(
        writer.fsync_count.load(Ordering::Relaxed),
        0,
        "a batch must not cost a disk barrier"
    );

    // The rows are on disk: a batch is flushed when it is written.
    let today = Utc::now().date_naive();
    let path = file_path_for(dir.path(), "access", today);
    let body = std::fs::read_to_string(&path).unwrap();
    assert_eq!(body.lines().count(), 5, "{body}");

    // The shutdown drains what is left, flushes it and fdatasyncs
    // the file once.
    let task = tokio::spawn(writer.clone().run());
    writer.enqueue(row("/last"));
    writer.shutdown();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;

    assert_eq!(
        writer.fsync_count.load(Ordering::Relaxed),
        1,
        "the shutdown fdatasyncs once — not once per batch"
    );
    let body = std::fs::read_to_string(&path).unwrap();
    assert_eq!(body.lines().count(), 6, "{body}");
}

/// A full queue drops the **oldest** row and counts the drop.
///
/// Blocking the request hot path on a slow disk is far worse than
/// losing the oldest rows, so the overflow policy is "drop the
/// oldest" — and the operator has to see it happen.
#[test]
fn a_full_queue_drops_the_oldest_row_and_counts_the_drop() {
    let writer = writer(PathBuf::from("/tmp/pangolin-jsonl-test-no-write"));
    assert_eq!(writer.dropped_total(), 0);

    // Saturate the queue. None of these can be drained (no task is
    // running) so we expect `max_queue` entries sitting in the deque,
    // no drops yet.
    for i in 0..100 {
        writer.enqueue(row(&format!("/p{i}")));
    }
    assert_eq!(writer.dropped_total(), 0, "no drops while filling to cap");

    // One more entry — the oldest is evicted to make room.
    writer.enqueue(row("/overflow"));
    assert_eq!(writer.dropped_total(), 1);

    let queued = writer.queued();
    assert_eq!(queued.len(), 100, "the queue stays at its cap");
    assert_eq!(
        queued[0].path, "/p1",
        "the oldest row must be the one that was dropped"
    );
    assert_eq!(
        queued[99].path, "/overflow",
        "the newest row must be in the queue"
    );
}

/// The writer's queue holds the **same** allocation the caller
/// enqueued (issue #335).
///
/// A copy would be equal in every field, so only the allocation's
/// identity tells the two designs apart — hence `Arc::ptr_eq`.
#[test]
fn the_queue_holds_the_same_allocation_the_caller_enqueued() {
    let writer = writer(PathBuf::from("/tmp/pangolin-jsonl-test-no-write"));
    let entry = row("/shared");
    writer.enqueue(entry.clone());
    let queued = writer.queued();
    assert_eq!(queued.len(), 1);
    assert!(Arc::ptr_eq(&entry, &queued[0]));
}
