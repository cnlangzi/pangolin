//! Access log side-channel — the per-day JSONL file of every proxied
//! request (issue #385).
//!
//! The access log used to live in memory only: a bounded ring buffer
//! plus a broadcast channel, both gone when the process restarts. The
//! operator's question — "who was hitting the gateway yesterday, on
//! which path, with which status" — could not be answered after the
//! fact.
//!
//! This module is the disk half of the answer. Every entry that
//! enters the access log leaves **one** JSONL line in
//! `access-YYYY-MM-DD.jsonl`, rotated at UTC midnight.
//!
//! ## The shape is the bot log's and the referer log's
//!
//! The three side channels are the same program with a different row
//! type, so the writer mechanism lives in
//! [`JsonlWriter`] and this module is a
//! thin wrapper over it — same queue, same 20 ms coalescing window,
//! same 64 KiB buffer, same per-5 s fdatasync, same append mode,
//! same "drop the oldest row when the queue is full" policy.
//!
//! ## The request path never waits for the disk
//!
//! [`AccessLogWriter::enqueue`] is a `parking_lot::Mutex` push and a
//! `Notify` poke — no `await`, no file handle, no syscall. A slow
//! disk, a full disk or a dead writer costs the log a few rows; it
//! never costs a request its latency (AGENTS.md invariant #5).
//!
//! ## The row is the SSE frame
//!
//! The line on disk is the serialisation of the very same
//! [`AccessLogEntry`] the SSE stream pushes — one wire format, two
//! sinks. The entry derives `Deserialize`, so a row can be read back.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::NaiveDate;

use crate::events::AccessLogEntry;
use crate::jsonl::JsonlWriter;

/// Maximum queue depth before `enqueue` starts dropping the oldest
/// entries.
///
/// Larger than the bot and referer queues (10 000 each) because the
/// access log carries **every** request: at 10 000 rows a writer that
/// falls behind loses a second of traffic, at 50 000 it keeps half a
/// minute. The queue is the writer's cushion against a slow disk —
/// the hot path drops the oldest row rather than waiting.
pub const MAX_ACCESS_LOG_QUEUE: usize = 50_000;

/// JSONL writer for the access log — one background task per process.
///
/// The thin wrapper around [`JsonlWriter`]: it fixes the row type
/// (`AccessLogEntry`), the log-message name (`"access_log"`), the
/// file-name prefix (`"access"`) and the queue depth
/// ([`MAX_ACCESS_LOG_QUEUE`]).
pub struct AccessLogWriter {
    inner: Arc<JsonlWriter<AccessLogEntry>>,
}

impl AccessLogWriter {
    /// Build a new writer. The directory is **not** created here —
    /// it's created lazily on the first write, so a misconfigured
    /// `dir` doesn't crash process startup.
    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            inner: JsonlWriter::new("access_log", "access", dir, MAX_ACCESS_LOG_QUEUE),
        })
    }

    /// Hot-path entry point. Pushes into the queue (with a
    /// back-pressure cap) and pokes the background task. Never awaits.
    pub fn enqueue(&self, entry: Arc<AccessLogEntry>) {
        self.inner.enqueue(entry);
    }

    /// Process-lifetime count of entries the hot path had to drop
    /// because the queue was full.
    pub fn dropped_total(&self) -> u64 {
        self.inner.dropped_total()
    }

    /// Signal the background task to perform a final flush and exit.
    pub fn shutdown(&self) {
        self.inner.shutdown();
    }

    /// The path of the file this writer writes for `date`.
    pub fn path_for(&self, date: NaiveDate) -> PathBuf {
        self.inner.path_for(date)
    }

    /// Run the writer loop. Spawned exactly once by
    /// [`App::start_access_writer`](crate::app::App::start_access_writer).
    /// Returns when `shutdown` is signalled.
    pub async fn run(self: Arc<Self>) {
        self.inner.clone().run().await;
    }

    /// The entries waiting in the queue, oldest first.
    ///
    /// Test-only: it is the proof that the access log's writer queue
    /// holds the **same** allocation the ring buffer and the live
    /// channel got — a copy would be equal in every field, so only
    /// the allocation's identity tells the two designs apart.
    #[cfg(test)]
    pub fn queued(&self) -> Vec<Arc<AccessLogEntry>> {
        self.inner.queued()
    }
}

/// Compute the JSONL file path for `today`. Pure function — used by
/// the writer and exposed for tests and for a future history reader.
pub fn file_path_for(dir: &Path, today: NaiveDate) -> PathBuf {
    crate::jsonl::file_path_for(dir, "access", today)
}

#[cfg(test)]
mod tests;
