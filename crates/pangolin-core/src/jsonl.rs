//! Shared JSONL writer for the gateway's per-day side-channel files.
//!
//! The bot log, the referer log and the access log each append one
//! JSON object per request to a file that is rotated at UTC
//! midnight. The three writers are the same program with a different
//! row type, so the mechanism lives here **once**: [`JsonlWriter<T>`]
//! owns the queue, the coalescing window, the daily rotation, the
//! fdatasync timer and the overflow policy, and every side channel
//! keeps a thin wrapper that fixes the row type, the file prefix and
//! the queue depth.
//!
//! ## Hot-path vs. cold-path split
//!
//! [`JsonlWriter::enqueue`] is synchronous and never awaits: it takes
//! one `parking_lot::Mutex` (the queue), pushes the entry, releases
//! the lock and pokes a [`Notify`]. The disk I/O happens in the
//! background [`JsonlWriter::run`] task, so a slow or full disk can
//! never slow a proxied request down (AGENTS.md invariant #5: a side
//! channel does not take part in the forwarding decision).
//!
//! ## Batching, flushing and fsync
//!
//! The writer buffers the rows and lets the clock decide how big a
//! batch is (issue #336):
//!
//!   - A wake-up waits [`COALESCE_WINDOW`] before it drains, so the
//!     entries that arrive in that window become **one** batch. The
//!     batch count is decided by the clock, not by the arrival rate.
//!   - Every batch is flushed when it is written: one write syscall
//!     per batch, and the file lags by at most the window.
//!   - The open file is fdatasync'd every [`FSYNC_INTERVAL`], on
//!     rotation and on shutdown. A crash therefore loses at most
//!     five seconds of rows.
//!
//! ## Locking discipline
//!
//! Three locks cover disjoint state:
//!
//!   - `queue` (parking_lot): pushed on the request hot path; never
//!     held across an await.
//!   - `current_date` / `current_size` (parking_lot): metadata;
//!     read/written in short critical sections.
//!   - `file` (`tokio::sync::Mutex`): the open writer is awaited on,
//!     so its guard must be async-aware. Using `parking_lot` here
//!     would make `run` `!Send`, which `tokio::spawn` rejects.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::NaiveDate;
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

/// JSONL writer — one background task per side channel.
///
/// `T` is the row type: [`BotLogEntry`](crate::bot_log::BotLogEntry),
/// [`RefererLogEntry`](crate::referer_log::RefererLogEntry) or
/// [`AccessLogEntry`](crate::events::AccessLogEntry). The queue holds
/// an `Arc<T>` (issue #335): the entry is shared with the ring buffer
/// and the live channel, so the writer serialises the same allocation
/// the request path built.
pub struct JsonlWriter<T: Serialize + Send + Sync + 'static> {
    /// Shared queue. `parking_lot::Mutex<VecDeque<_>>` because the
    /// hot-path push must not pay for an async lock; the queue is
    /// small and the critical section is a single `push_back`.
    queue: parking_lot::Mutex<VecDeque<Arc<T>>>,
    /// Wake-up signal from `enqueue` → `run`.
    notify: Arc<Notify>,
    /// Shutdown signal (one-shot). The background task selects on
    /// `notify.notified()` and `shutdown.notified()` so it can
    /// exit cleanly on Ctrl-C without leaving entries unflushed.
    shutdown: Arc<Notify>,

    /// Output directory. Created lazily on first write so a
    /// misconfigured path doesn't crash startup — see
    /// [`ensure_dir`].
    dir: PathBuf,
    /// The channel's name in the log messages — `"bot_log"`,
    /// `"referer_log"` or `"access_log"`. It is what an operator
    /// greps for, so every message the writer emits starts with it.
    name: &'static str,
    /// The file-name prefix — `"bot"`, `"referer"` or `"access"`.
    /// The file is `<prefix>-YYYY-MM-DD.jsonl`.
    prefix: &'static str,
    /// Queue depth at which [`JsonlWriter::enqueue`] starts dropping
    /// the oldest entries.
    max_queue: usize,
    /// Currently-open file's UTC date. `None` ⇒ no file open yet.
    pub(crate) current_date: parking_lot::Mutex<Option<NaiveDate>>,
    /// The size of the currently-open file: what it held when it
    /// was opened plus what has been written since. Tracked so we
    /// can rotate by size (currently disabled in v1 but the field is
    /// kept for a future commit that re-enables it).
    pub(crate) current_size: parking_lot::Mutex<u64>,
    /// The open file and its buffers. `None` when the writer is
    /// between rotations. Async-aware mutex because the write is
    /// awaited on inside `drain_and_write` and the fdatasync is
    /// awaited on inside `run`.
    pub(crate) file: tokio::sync::Mutex<Option<JsonlFile>>,
    /// Process-lifetime count of entries the hot path had to
    /// drop because the queue was at [`JsonlWriter::max_queue`].
    /// Atomic so the read on the admin UI / metrics endpoint
    /// doesn't have to take the queue lock.
    pub(crate) dropped_total: AtomicU64,
    /// How many batches the writer has written. `pub(crate)`: it is
    /// the coalescing window's evidence (issue #336), not part of the
    /// writer's public surface.
    pub(crate) batches: AtomicU64,
    /// How many times the writer has fdatasync'd the open file.
    /// `pub(crate)`: it is the fsync policy's evidence (issue #336).
    pub(crate) fsync_count: AtomicU64,
}

/// The open JSONL file and the buffers the rows go through.
///
/// Both live under the writer's `file` lock: the scratch buffer is
/// only useful while the file is being written.
pub(crate) struct JsonlFile {
    /// The buffered file. The rows accumulate here and leave it in
    /// one write per batch.
    writer: tokio::io::BufWriter<tokio::fs::File>,
    /// The buffer a row is serialised into. It is reused for every
    /// row of every batch, so a row costs no allocation — and a row
    /// that fails to serialise never reaches the file, because the
    /// half-written JSON stays in the scratch buffer.
    pub(crate) scratch: Vec<u8>,
}

/// How much the writer buffers before it writes to the file. 64 KiB
/// holds a batch of rows in one write syscall.
pub const WRITE_BUFFER_BYTES: usize = 64 * 1024;

/// How long a wake-up waits before it drains the queue.
///
/// The window decouples the batch count from the arrival rate: a
/// burst of entries becomes one batch, and a steady trickle of
/// entries becomes one batch every window. The file lags by at most
/// this much.
pub const COALESCE_WINDOW: Duration = Duration::from_millis(20);

/// How often the open file is flushed and fdatasync'd.
///
/// A crash loses at most this much of the day's rows.
pub const FSYNC_INTERVAL: Duration = Duration::from_secs(5);

impl<T: Serialize + Send + Sync + 'static> JsonlWriter<T> {
    /// Build a new writer. The directory is **not** created here —
    /// it's created lazily on the first `ensure_open` so that a
    /// misconfigured `dir` doesn't crash process startup (the app
    /// can still serve traffic; only that side channel's JSONL is
    /// lost).
    ///
    /// `name` is what the log messages say (`"bot_log"`,
    /// `"referer_log"`, `"access_log"`), `prefix` is what the file
    /// name starts with (`"bot"`, `"referer"`, `"access"`).
    pub fn new(
        name: &'static str,
        prefix: &'static str,
        dir: PathBuf,
        max_queue: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            queue: parking_lot::Mutex::new(VecDeque::new()),
            notify: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
            dir,
            name,
            prefix,
            max_queue,
            current_date: parking_lot::Mutex::new(None),
            current_size: parking_lot::Mutex::new(0),
            file: tokio::sync::Mutex::new(None),
            dropped_total: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            fsync_count: AtomicU64::new(0),
        })
    }

    /// Hot-path entry point. Pushes into the queue (with a
    /// back-pressure cap) and pokes the background task. Never awaits.
    ///
    /// Back-pressure: when the queue is at `max_queue`, the **oldest**
    /// entry is dropped to make room. This is the "drop-on-overflow"
    /// policy — blocking the request hot path on a slow disk is far
    /// worse than losing the oldest few seconds of traffic.
    ///
    /// Observability: every drop increments [`Self::dropped_total`]
    /// (atomic) and triggers a rate-limited `warn!` so a saturated
    /// channel shows up in the operator's stderr instead of silently
    /// truncating.
    ///
    /// Locking: a single `parking_lot::Mutex` acquire covers both the
    /// overflow check and the push — 2 acquisitions per call would
    /// double the hot-path cost and break the budget under the
    /// "drop every push" path. The `dropped_total` counter increment
    /// is atomic and lock-free.
    pub fn enqueue(&self, entry: Arc<T>) {
        let (dropped, evicted) = {
            let mut q = self.queue.lock();
            let evicted = if q.len() >= self.max_queue {
                q.pop_front()
            } else {
                None
            };
            q.push_back(entry);
            (evicted.is_some(), evicted)
        };
        // The guard is gone by now — the drop below runs unlocked, so
        // a deallocation never holds up the next push (issue #335).
        drop(evicted);
        if dropped {
            let total = self.dropped_total.fetch_add(1, Ordering::Relaxed) + 1;
            // Rate-limited warn: log the first drop, then once every
            // 1000 thereafter. Cheap integer check, no panic risk on
            // overflow.
            if total == 1 || total.is_multiple_of(1000) {
                log::warn!(
                    "{}: queue full (cap {}); dropped oldest entry (total dropped: \
                     {total}). The writer is likely behind — check disk / fsync \
                     pressure.",
                    self.name,
                    self.max_queue
                );
            }
        }
        self.notify.notify_one();
    }

    /// Process-lifetime count of entries the hot path had to drop
    /// because the queue was full. Non-zero ⇒ the writer is falling
    /// behind; the operator should look at disk throughput.
    pub fn dropped_total(&self) -> u64 {
        self.dropped_total.load(Ordering::Relaxed)
    }

    /// The entries waiting in the queue, oldest first.
    ///
    /// Test-only: it is the proof that the writer queue holds the
    /// **same** allocation the ring buffer and the live channel got
    /// (issue #335) — a copy would be equal in every field, so only
    /// the allocation's identity tells the two designs apart.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> Vec<Arc<T>> {
        let q = self.queue.lock();
        q.iter().cloned().collect()
    }

    /// Signal the background task to perform a final flush and exit.
    /// Called from `App::drop` / `main` graceful shutdown.
    pub fn shutdown(&self) {
        self.shutdown.notify_one();
    }

    /// The path of the file this writer writes for `date`.
    pub fn path_for(&self, date: NaiveDate) -> PathBuf {
        file_path_for(&self.dir, self.prefix, date)
    }

    /// Run the writer loop. Spawned exactly once by the `App` that
    /// owns the writer. Returns when `shutdown` is signalled.
    pub async fn run(self: Arc<Self>) {
        // The fdatasync tick. `Delay` rather than `Burst`: a
        // stalled disk must not turn into a burst of syncs when it
        // recovers.
        let mut fsync_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + FSYNC_INTERVAL, FSYNC_INTERVAL);
        fsync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = self.notify.notified() => {
                    // Coalesce: the entries that arrive inside the
                    // window become one batch. The batch count is
                    // then decided by the clock and not by the
                    // arrival rate.
                    tokio::time::sleep(COALESCE_WINDOW).await;
                    self.drain_and_write().await;
                }
                _ = fsync_tick.tick() => {
                    // Periodic fdatasync: a crash loses at most
                    // FSYNC_INTERVAL of rows.
                    self.sync_file().await;
                }
                _ = self.shutdown.notified() => {
                    // Final drain, flush and fdatasync. The
                    // async-aware lock is held only across the
                    // awaits, which is permitted (the whole `run`
                    // future is therefore `Send`).
                    self.drain_and_write().await;
                    self.sync_file().await;
                    break;
                }
            }
        }
    }

    /// Drain the entire queue, append a JSONL batch to the current
    /// file, and rotate if the UTC date has changed.
    pub(crate) async fn drain_and_write(&self) {
        // 1) Snapshot the queue (release the lock before any await).
        //    `VecDeque::drain(..)` returns an iterator that owns
        //    every element — equivalent to `mem::take` but without
        //    the type-inference ambiguity around `Default::default`.
        let batch: Vec<Arc<T>> = {
            let mut q = self.queue.lock();
            q.drain(..).collect()
        };
        if batch.is_empty() {
            return;
        }

        // 2) Decide which file to write to. Rotate if the date
        //    changed since last open.
        let today = chrono::Utc::now().date_naive();
        if let Err(e) = self.ensure_open(today).await {
            log::warn!("{}: ensure_open failed: {e}; dropping batch", self.name);
            return;
        }

        // 3) Append. Every entry is serialised into the writer's
        //    scratch buffer and then written into the buffered
        //    file: a row that fails to serialise leaves nothing
        //    behind, so the file keeps its "one line per request"
        //    promise (a half-written line would break it).
        //
        //    The entry is shared (`Arc`), so the line is serialised
        //    from the inner value — the JSONL row format is the one
        //    it has always been.
        let mut written = 0usize;
        {
            let mut guard = self.file.lock().await;
            let Some(open) = guard.as_mut() else {
                log::warn!("{}: file handle disappeared mid-write", self.name);
                return;
            };
            for entry in &batch {
                open.scratch.clear();
                if let Err(e) = serde_json::to_writer(&mut open.scratch, &**entry) {
                    log::warn!("{}: serialise entry failed: {e}", self.name);
                    continue;
                }
                open.scratch.push(b'\n');
                if let Err(e) = open.writer.write_all(&open.scratch).await {
                    log::warn!("{}: write failed: {e}", self.name);
                    return;
                }
                written += open.scratch.len();
            }
            // One write syscall per batch: the buffer holds the
            // rows until the batch is done.
            if let Err(e) = open.writer.flush().await {
                log::warn!("{}: flush failed: {e}", self.name);
            }
        }
        *self.current_size.lock() += written as u64;
        self.batches.fetch_add(1, Ordering::Relaxed);
    }

    /// Flush the open file and force its bytes to the storage.
    ///
    /// The fdatasync covers the bytes the flush pushed out — a sync
    /// before the flush would not cover them at all.
    async fn sync_open(&self, open: &mut JsonlFile) {
        if let Err(e) = open.writer.flush().await {
            log::warn!("{}: flush failed: {e}", self.name);
            return;
        }
        if let Err(e) = open.writer.get_ref().sync_data().await {
            log::warn!("{}: fdatasync failed: {e}", self.name);
            return;
        }
        self.fsync_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Flush and fdatasync the open file, if there is one.
    async fn sync_file(&self) {
        let mut guard = self.file.lock().await;
        if let Some(open) = guard.as_mut() {
            self.sync_open(open).await;
        }
    }

    /// Ensure a file is open for `today`. Rotates if the date has
    /// changed since the last write.
    pub(crate) async fn ensure_open(&self, today: NaiveDate) -> std::io::Result<()> {
        let current = *self.current_date.lock();
        if current == Some(today) && self.file.lock().await.is_some() {
            return Ok(());
        }

        // Rotate: the old file is flushed and fdatasync'd before it
        // is closed, so the day that ends is on the storage.
        {
            let mut guard = self.file.lock().await;
            if let Some(old) = guard.as_mut() {
                self.sync_open(old).await;
            }
            *guard = None;
        }

        // Create the dir lazily — if it already exists, this is a
        // no-op; if it doesn't, we get to write anyway.
        ensure_dir(&self.dir).await?;

        let path = self.path_for(today);
        // Append mode: if the file already exists (e.g. after a
        // crash + restart on the same day), we keep appending to
        // it rather than truncating.
        let f = match tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
        {
            Ok(f) => f,
            Err(e) => {
                return Err(std::io::Error::new(
                    e.kind(),
                    format!("{}: open {} failed: {e}", self.name, path.display()),
                ));
            }
        };

        let size = f.metadata().await.map(|m| m.len()).unwrap_or(0);

        // The new file is not fdatasync'd: it holds no rows yet, and
        // the periodic sync covers it from here on.
        *self.file.lock().await = Some(JsonlFile {
            writer: tokio::io::BufWriter::with_capacity(WRITE_BUFFER_BYTES, f),
            scratch: Vec::with_capacity(4096),
        });
        *self.current_date.lock() = Some(today);
        *self.current_size.lock() = size;
        log::info!(
            "{}: opened {} (existing size {} bytes)",
            self.name,
            path.display(),
            size
        );
        Ok(())
    }
}

/// Compute the JSONL file path for `date` under `dir`.
///
/// Pure function — used by `ensure_open` and exposed for tests and
/// for the modules that name their own files.
pub fn file_path_for(dir: &Path, prefix: &str, date: NaiveDate) -> PathBuf {
    dir.join(format!("{prefix}-{date}.jsonl"))
}

/// Create the output directory tree if it doesn't exist. Best-effort:
/// if creation fails the caller (`ensure_open`) surfaces the error
/// so a single warn line tells the operator the JSONL is disabled.
async fn ensure_dir(dir: &Path) -> std::io::Result<()> {
    match tokio::fs::metadata(dir).await {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} exists but is not a directory", dir.display()),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => tokio::fs::create_dir_all(dir).await,
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests;
