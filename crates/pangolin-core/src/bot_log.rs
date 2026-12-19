//! Bot log entry, in-memory replay buffer, and async JSONL writer.
//!
//! Three pieces live here:
//!
//! 1. [`BotLogEntry`] — the wire-format JSONL row. Deliberately
//!    flat and `Clone` so it crosses the live channel + the
//!    parking-lot ring buffer + the writer queue without borrowing
//!    gymnastics. The three of them share **one** allocation: the
//!    fan-out hands out an `Arc<BotLogEntry>` (issue #335), so the
//!    entry's strings are copied once per request, not once per
//!    sink.
//! 2. [`BotLogBuffer`] — bounded ring buffer used by the admin
//!    UI's `/logs/bots` late-join replay, mirroring
//!    [`AccessLogBuffer`](crate::events::AccessLogBuffer) for
//!    the general access log.
//! 3. [`BotLogWriter`] — the background task that drains a
//!    MPSC-style queue and appends JSONL lines to a per-day file.
//!    Daily rotation only (UTC midnight); no size-based rotation
//!    in v1 (the operator confirmed current data volumes do not
//!    need it — see commit-stage-1 scope note).
//!
//! ## Hot-path vs. cold-path split
//!
//! [`BotLogEntry`] is constructed synchronously on the request hot
//! path (inside [`App::push_access_log`](crate::app::App::push_access_log)).
//! [`BotLogWriter::enqueue`] is also synchronous — it pushes into
//! a `parking_lot::Mutex<VecDeque>` and pokes a `Notify`. The actual
//! `fs::write` happens in the spawned `run_writer` future, off the
//! request path. This split is the design's defining property:
//! fan-out is < 5 µs, disk I/O never blocks the worker.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

use crate::bot::{BotCategory, BotCategoryStyle, BotIdentity};

/// JSONL row for a single bot request.
///
/// Field naming is flat (no nested `bot: { name, vendor }` object)
/// so that downstream tools — `jq`, `awk`, DuckDB's
/// `read_json_auto`, ClickHouse local — can ingest it without
/// custom schema declarations. The category is a string enum
/// (`"search_engine"`, `"ai_bot"`, `"social"`, `"monitoring"`,
/// `"ads_bot"`) for the same reason.
///
/// `referer` is the `Referer` header the crawler sent, copied
/// verbatim out of the access-log entry. The key is absent from a
/// row whose request carried no `Referer` header.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BotLogEntry {
    /// ISO-8601 / RFC-3339 timestamp in UTC.
    pub timestamp: DateTime<Utc>,
    /// Host the request targeted (the SNI / `Host` header value).
    pub host: String,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub duration_ms: u64,
    /// Pre-formatted backend string, e.g. `"direct:127.0.0.1:8080"`
    /// or `"tun:office"`.
    pub backend: String,
    pub client_ip: String,

    /// Bot short name: the knownbots registry id, e.g. `"googlebot"`.
    ///
    /// `Cow<'static, str>` so the history reader and the verifier
    /// share one field type: both construct `Cow::Owned` (YAML
    /// display names are not `'static`; JSONL lines aren't either).
    /// `Cow` derefs to `&str`, so templates and `&str` comparisons
    /// stay the same. There is no borrowed hot path anymore — the
    /// old `'static` rule table is gone.
    pub bot_name: Cow<'static, str>,
    /// Bot vendor, e.g. `"Google"`. Same `Cow` rationale as
    /// [`Self::bot_name`]: always owned after knownbots verification.
    pub bot_vendor: Cow<'static, str>,
    /// Coarse category — see [`BotCategory`].
    pub bot_category: BotCategory,

    /// Full `User-Agent` header value (preserved verbatim for
    /// forensic analysis — substring matches can miss version
    /// changes that operators want to investigate).
    pub ua: String,

    /// `Referer` header value, verbatim. `None` when the request
    /// carried no `Referer` header — or one that was empty, not
    /// visible ASCII, or longer than 4 KiB (the proxy's capture
    /// rule).
    ///
    /// The same string the access log carries — the two logs must
    /// agree on one request, so an analyst can join the two tables.
    /// Nothing is stripped here: the referer log side-channel keeps
    /// its own, sanitised copy (see `docs/design/referer-log.md`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub referer: Option<String>,
}

impl BotLogEntry {
    /// Construct a `BotLogEntry` from an [`AccessLogEntry`](crate::events::AccessLogEntry)
    /// + the bot identification result.
    ///
    /// Returns `None` if `entry.user_agent` is `None` or
    /// [`crate::bot::verify_bot`] doesn't recognise / verify the
    /// request — the caller (in `App::push_access_log`) has already
    /// performed both checks, so this helper exists for tests and
    /// the `BotStats::record` path.
    pub fn from_access_log(
        entry: &crate::events::AccessLogEntry,
        bot: BotIdentity,
    ) -> Option<Self> {
        let ua = entry.user_agent.as_deref()?;
        Some(Self {
            timestamp: entry.timestamp,
            host: entry.host.clone(),
            method: entry.method.clone(),
            path: entry.path.clone(),
            status: entry.status,
            duration_ms: entry.duration_ms,
            backend: entry.backend.clone(),
            client_ip: entry.client_ip.clone(),
            bot_name: Cow::Owned(bot.name),
            bot_vendor: Cow::Owned(bot.vendor),
            bot_category: bot.category,
            ua: ua.to_string(),
            // The same string the access log carries — verbatim, so
            // the two logs agree on one request.
            referer: entry.referer.clone(),
        })
    }

    /// Render the timestamp as the operator's local-time string,
    /// e.g. `"2026-09-20 12:34:56.789"`. Mirrors the JS
    /// `formatTime()` used by the live-tail page so the two
    /// views show timestamps in the same shape.
    ///
    /// Stored as UTC (the JSONL wire format is UTC ISO-8601); the
    /// conversion to local happens in the renderer. We don't pin
    /// to a specific timezone — the browser already knows the
    /// operator's locale, so this method is a placeholder for a
    /// future per-user preference.
    pub fn timestamp_local(&self) -> String {
        format_timestamp_local(self.timestamp)
    }

    /// Tailwind class token for the status code colour. Mirrors
    /// the live-tail page's `statusClass()` so a 404 row looks
    /// the same in both views.
    pub fn status_class(&self) -> &'static str {
        match self.status {
            500..=599 => "text-red-600 dark:text-red-400",
            400..=499 => "text-yellow-700 dark:text-yellow-300",
            300..=399 => "text-blue-600 dark:text-blue-400",
            200..=299 => "text-green-600 dark:text-green-400",
            _ => "text-slate-600 dark:text-slate-300",
        }
    }

    /// Tailwind class token for the category badge. Mirrors the
    /// live-tail page's `categoryClass()`.
    pub fn category_class(&self) -> &'static str {
        self.bot_category.class()
    }

    /// Human-friendly duration: `"<ms> ms"` under 1 second,
    /// `".<decimals> s"` otherwise. Matches the live-tail page's
    /// `formatDuration()` output.
    pub fn duration_ms_human(&self) -> String {
        let n = self.duration_ms;
        if n < 1000 {
            format!("{} ms", n)
        } else {
            format!("{:.2} s", n as f64 / 1000.0)
        }
    }
}

/// Bounded ring buffer of recent bot log entries.
///
/// Mirrors [`AccessLogBuffer`](crate::events::AccessLogBuffer)
/// exactly — same `parking_lot::Mutex<VecDeque<_>>` + capacity +
/// `push_back`/`pop_front` pattern. Capacity 0 is allowed and
/// turns the buffer into a no-op (push is a single integer compare,
/// no allocation) so a deploy that wants only the JSONL stream
/// can disable the replay buffer entirely.
///
/// The buffer holds `Arc<BotLogEntry>` (issue #335): the entry is
/// built once per request and **shared** with the statistics, the
/// writer queue and the live channel, instead of being copied into
/// each of them.
pub struct BotLogBuffer {
    entries: parking_lot::Mutex<VecDeque<Arc<BotLogEntry>>>,
    capacity: usize,
}

impl BotLogBuffer {
    /// Build a new ring buffer. `capacity == 0` disables the buffer.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.min(MAX_BOT_LOG_BUFFER.saturating_mul(1024));
        Self {
            entries: parking_lot::Mutex::new(VecDeque::with_capacity(cap)),
            capacity: cap,
        }
    }

    /// Push an entry, evicting the oldest if full. Never blocks.
    ///
    /// The evicted entry is released **outside** the lock
    /// (issue #335): dropping the last reference to an entry frees
    /// its strings, and doing that while the lock is held would
    /// stall every other push behind the deallocation.
    pub fn push(&self, entry: Arc<BotLogEntry>) {
        if self.capacity == 0 {
            return;
        }
        let evicted = {
            let mut entries = self.entries.lock();
            let evicted = if entries.len() >= self.capacity {
                entries.pop_front()
            } else {
                None
            };
            entries.push_back(entry);
            evicted
        };
        // The guard is gone by now — the drop below runs unlocked.
        drop(evicted);
    }

    /// Snapshot in chronological order (oldest first).
    ///
    /// The clone is an `Arc` clone — a reference-count bump, not a
    /// copy of the entry.
    pub fn snapshot(&self) -> Vec<Arc<BotLogEntry>> {
        let entries = self.entries.lock();
        entries.iter().cloned().collect()
    }

    /// Current capacity. Exposed so the SSE handler can decide
    /// whether to emit a `replay: empty` hint without consulting
    /// `App.config` separately.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// Hard upper bound on the in-memory ring buffer capacity. Keeps
/// an accidental `recent: usize::MAX` in `ngx.yml` from turning
/// into a 100 GB allocation.
pub const MAX_BOT_LOG_BUFFER: usize = 10_000;

/// JSONL writer — one background task per process.
///
/// Lifecycle:
///
/// 1. `App::new` builds a `BotLogWriter` and `tokio::spawn`s its
///    `run_writer` future.
/// 2. `BotLogWriter::enqueue` is called from the request hot path
///    (inside `App::push_access_log`); it pushes into the shared
///    queue + notifies the background task.
/// 3. The background task coalesces the wake-ups into batches,
///    rotates when the UTC date changes, and writes the JSONL
///    payload through a buffered writer.
/// 4. On graceful shutdown, `App::shutdown_bot_writer` is called
///    (called from `main` after pingora's drain). It signals the
///    task, which performs a final flush and exits.
///
/// ## Batching, flushing and fsync
///
/// The writer buffers the rows and lets the clock decide how big a
/// batch is (issue #336):
///
///   - A wake-up waits [`COALESCE_WINDOW`] before it drains, so the
///     entries that arrive in that window become **one** batch. The
///     batch count is decided by the clock, not by the arrival rate.
///   - Every batch is flushed when it is written: one write syscall
///     per batch, and the file lags by at most the window.
///   - The open file is fdatasync'd every [`FSYNC_INTERVAL`], on
///     rotation and on shutdown. A crash therefore loses at most
///     five seconds of rows — the contract the design document
///     already promised.
///
/// ## Locking discipline
///
/// Three locks cover disjoint state:
///
///   - `queue` (parking_lot): pushed on the request hot path; never
///     held across an await.
///   - `current_date` / `current_size` (parking_lot): metadata;
///     read/written in short critical sections.
///   - `file` (`tokio::sync::Mutex`): the open writer is awaited on,
///     so its guard must be async-aware. Using `parking_lot` here
///     would make `run` `!Send`, which `tokio::spawn` rejects.
pub struct BotLogWriter {
    /// Shared queue. `parking_lot::Mutex<VecDeque<_>>` because the
    /// hot-path push must not pay for an async lock; the queue is
    /// small and the critical section is a single `push_back`.
    ///
    /// The queue holds `Arc<BotLogEntry>` (issue #335): the entry is
    /// shared with the ring buffer and the live channel, so the
    /// writer serialises the same allocation the request path built.
    queue: parking_lot::Mutex<VecDeque<Arc<BotLogEntry>>>,
    /// Wake-up signal from `enqueue` → `run_writer`.
    notify: Arc<Notify>,
    /// Shutdown signal (one-shot). The background task selects on
    /// `notify.notified()` and `shutdown.notified()` so it can
    /// exit cleanly on Ctrl-C without leaving entries unflushed.
    shutdown: Arc<Notify>,

    /// Output directory. Created lazily on first write so a
    /// misconfigured path doesn't crash startup — see
    /// `ensure_dir`.
    dir: PathBuf,
    /// Currently-open file's UTC date. `None` ⇒ no file open yet.
    current_date: parking_lot::Mutex<Option<NaiveDate>>,
    /// The size of the currently-open file: what it held when it
    /// was opened plus what has been written since. Tracked so we
    /// can rotate by size (currently disabled in v1 but the field is
    /// kept for a future commit that re-enables it).
    current_size: parking_lot::Mutex<u64>,
    /// The open file and its buffers. `None` when the writer is
    /// between rotations. Async-aware mutex because the write is
    /// awaited on inside `drain_and_write` and the fdatasync is
    /// awaited on inside `run`.
    file: tokio::sync::Mutex<Option<JsonlFile>>,
    /// Process-lifetime count of entries the hot path had to
    /// drop because the queue was at [`MAX_QUEUE`]. Atomic so
    /// the read on the admin UI / metrics endpoint doesn't have
    /// to take the queue lock.
    dropped_total: AtomicU64,
    /// How many batches the writer has written. Private: it is the
    /// coalescing window's evidence (issue #336), not part of the
    /// writer's surface.
    batches: AtomicU64,
    /// How many times the writer has fdatasync'd the open file.
    /// Private: it is the fsync policy's evidence (issue #336).
    fsync_count: AtomicU64,
}

/// The open JSONL file and the buffers the rows go through.
///
/// Both live under the writer's `file` lock: the scratch buffer is
/// only useful while the file is being written.
struct JsonlFile {
    /// The buffered file. The rows accumulate here and leave it in
    /// one write per batch.
    writer: tokio::io::BufWriter<tokio::fs::File>,
    /// The buffer a row is serialised into. It is reused for every
    /// row of every batch, so a row costs no allocation — and a row
    /// that fails to serialise never reaches the file, because the
    /// half-written JSON stays in the scratch buffer.
    scratch: Vec<u8>,
}

/// How much the writer buffers before it writes to the file. 64 KiB
/// holds a batch of rows in one write syscall.
const WRITE_BUFFER_BYTES: usize = 64 * 1024;

/// How long a wake-up waits before it drains the queue.
///
/// The window decouples the batch count from the arrival rate: a
/// burst of entries becomes one batch, and a steady trickle of
/// entries becomes one batch every window. The file lags by at most
/// this much.
const COALESCE_WINDOW: Duration = Duration::from_millis(20);

/// How often the open file is flushed and fdatasync'd.
///
/// A crash loses at most this much of the day's rows.
const FSYNC_INTERVAL: Duration = Duration::from_secs(5);

/// Maximum queue depth before `enqueue` starts dropping the
/// oldest entries. Sized so a saturated writer can fall ~50
/// minutes behind at 3 entries/sec before any are lost; a
/// healthy writer should never approach this (it drains every
/// `Notify::notify_one` wakeup). Bumping this number costs RAM
/// (each entry ≈ 500 B serialized) without buying throughput —
/// the right knob to turn for a busy gateway is the disk side.
pub const MAX_QUEUE: usize = 10_000;

impl BotLogWriter {
    /// Build a new writer. The directory is **not** created here —
    /// it's created lazily on the first `ensure_open` so that a
    /// misconfigured `dir` doesn't crash process startup (the
    /// app can still serve traffic; only the bot JSONL is lost).
    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            queue: parking_lot::Mutex::new(VecDeque::new()),
            notify: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
            dir,
            current_date: parking_lot::Mutex::new(None),
            current_size: parking_lot::Mutex::new(0),
            file: tokio::sync::Mutex::new(None),
            dropped_total: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            fsync_count: AtomicU64::new(0),
        })
    }

    /// Hot-path entry point. Pushes into the queue (with a back-pressure
    /// cap) and pokes the background task. Never awaits.
    ///
    /// Back-pressure: when the queue is at [`MAX_QUEUE`], the **oldest**
    /// entry is dropped to make room. This is the "drop-on-overflow"
    /// policy — blocking the request hot path on a slow disk is far
    /// worse than losing the oldest few seconds of bot traffic.
    ///
    /// Observability: every drop increments [`Self::dropped_total`]
    /// (atomic) and triggers a rate-limited `warn!` so a saturated
    /// `bot_log` shows up in the operator's stderr instead of
    /// silently truncating.
    ///
    /// Locking: a single `parking_lot::Mutex` acquire covers both the
    /// overflow check and the push — 2 acquisitions per call would
    /// double the hot-path cost and break the budget under the
    /// "drop every push" path. The `dropped_total` counter increment
    /// is atomic and lock-free.
    pub fn enqueue(&self, entry: Arc<BotLogEntry>) {
        let (dropped, evicted) = {
            let mut q = self.queue.lock();
            let evicted = if q.len() >= MAX_QUEUE {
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
            let total = self
                .dropped_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            // Rate-limited warn: log the first drop, then once
            // every 1000 thereafter. Cheap integer check, no
            // panic risk on overflow.
            if total == 1 || total.is_multiple_of(1000) {
                log::warn!(
                    "bot_log: queue full (cap {MAX_QUEUE}); dropped oldest \
                     entry (total dropped: {total}). The writer is \
                     likely behind — check disk / fsync pressure."
                );
            }
        }
        self.notify.notify_one();
    }

    /// Process-lifetime count of entries the hot path had to drop
    /// because the queue was at [`MAX_QUEUE`]. Non-zero ⇒ the
    /// writer is falling behind; the operator should look at
    /// `current_size` / `fsync` pressure / disk throughput.
    pub fn dropped_total(&self) -> u64 {
        self.dropped_total
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The entries waiting in the queue, oldest first.
    ///
    /// Test-only: it is the proof that the writer queue holds the
    /// **same** allocation the ring buffer and the live channel got
    /// (issue #335) — a copy would be equal in every field, so only
    /// the allocation's identity tells the two designs apart.
    #[cfg(test)]
    pub fn queued(&self) -> Vec<Arc<BotLogEntry>> {
        let q = self.queue.lock();
        q.iter().cloned().collect()
    }

    /// Signal the background task to perform a final flush and exit.
    /// Called from `App::drop` / `main` graceful shutdown.
    pub fn shutdown(&self) {
        self.shutdown.notify_one();
    }

    /// Run the writer loop. Spawned exactly once by
    /// [`App::new`](crate::app::App::new). Returns when `shutdown`
    /// is signalled.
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
    async fn drain_and_write(&self) {
        // 1) Snapshot the queue (release the lock before any await).
        //    `VecDeque::drain(..)` returns an iterator that owns
        //    every element — equivalent to `mem::take` but without
        //    the type-inference ambiguity around `Default::default`.
        let batch: Vec<Arc<BotLogEntry>> = {
            let mut q = self.queue.lock();
            q.drain(..).collect()
        };
        if batch.is_empty() {
            return;
        }

        // 2) Decide which file to write to. Rotate if the date
        //    changed since last open.
        let today = Utc::now().date_naive();
        if let Err(e) = self.ensure_open(today).await {
            log::warn!("bot_log: ensure_open failed: {e}; dropping batch");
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
                log::warn!("bot_log: file handle disappeared mid-write");
                return;
            };
            for entry in &batch {
                open.scratch.clear();
                if let Err(e) = serde_json::to_writer(&mut open.scratch, &**entry) {
                    log::warn!("bot_log: serialise entry failed: {e}");
                    continue;
                }
                open.scratch.push(b'\n');
                if let Err(e) = open.writer.write_all(&open.scratch).await {
                    log::warn!("bot_log: write failed: {e}");
                    return;
                }
                written += open.scratch.len();
            }
            // One write syscall per batch: the buffer holds the
            // rows until the batch is done.
            if let Err(e) = open.writer.flush().await {
                log::warn!("bot_log: flush failed: {e}");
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
            log::warn!("bot_log: flush failed: {e}");
            return;
        }
        if let Err(e) = open.writer.get_ref().sync_data().await {
            log::warn!("bot_log: fdatasync failed: {e}");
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
    async fn ensure_open(&self, today: NaiveDate) -> std::io::Result<()> {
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

        let path = file_path_for(&self.dir, today);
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
                    format!("bot_log: open {} failed: {e}", path.display()),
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
            "bot_log: opened {} (existing size {} bytes)",
            path.display(),
            size
        );
        Ok(())
    }
}

/// Compute the JSONL file path for `today`. Pure function — used
/// by `ensure_open` and exposed for tests.
pub fn file_path_for(dir: &Path, today: NaiveDate) -> PathBuf {
    dir.join(format!("bot-{today}.jsonl"))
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

// ── History reader (stage-3) ──────────────────────────────────────
//
// Read-only side of the bot log: enumerate the `bot-YYYY-MM-DD.jsonl`
// files in `log.bot.dir`, and serve filtered + paginated queries
// against a single day's file. Powers the `/logs/bots/history` admin
// page, which reloads the full document for every filter change.
//
// Design constraints:
//   - No new dependencies. `serde_json` / `chrono` / `std::fs` already
//     in the tree.
//   - All blocking work uses `tokio::task::spawn_blocking` (see the
//     route handlers) so the read path doesn't stall the runtime.
//   - Pure functions where possible — easy to unit-test, no shared
//     state to thread through `App`.
//   - Read-only — no interaction with `BotLogWriter`. The writer is
//     append-only and `O_RDONLY` reads don't conflict with that.

/// A single filtered, paginated query against one day's JSONL file.
///
/// All filter fields are `Option<String>` so the query owns its
/// data — required because the typical caller is a
/// `tokio::task::spawn_blocking` closure (`'static` bound). The
/// borrow-vs-own cost is one small `String` per non-empty filter
/// per request, well under the JSONL read cost.
///
/// `bot_name` and `method` use exact-match (the values come from a
/// fixed taxonomy — the bot rule table and the HTTP method enum —
/// so substring matching would only cause noise); `host` / `path`
/// / `client_ip` use substring (these are operator-supplied free
/// text in the UI form).
#[derive(Debug, Clone, Default)]
pub struct BotHistoryQuery {
    /// UTC date of the file to read (`bot-YYYY-MM-DD.jsonl`).
    pub date: NaiveDate,
    /// Exact-match on `bot_name` (the registry id, e.g. `"googlebot"`).
    pub bot_name: Option<String>,
    /// Case-sensitive substring match on the SNI / `Host` header.
    pub host: Option<String>,
    /// Case-sensitive substring match on the request path.
    pub path: Option<String>,
    /// When `true`, `host` and `path` must equal the entry's value
    /// instead of being substrings of it. The stats page sets this
    /// on its `entries` links: its rows are exact host+path groups,
    /// so a substring match would also list `/xyz` under `/x` and
    /// `data.com` under `a.com`, and the rows would not add up to
    /// the number the operator just clicked.
    pub exact: bool,
    /// Exact-match on HTTP status code (404, 200, …).
    pub status: Option<u16>,
    /// Exact-match on HTTP method (`"GET"`, `"POST"`, …). Comparison
    /// is case-insensitive — the writer upper-cases via the proxy.
    pub method: Option<String>,
    /// Case-sensitive substring match on the client IP.
    pub client_ip: Option<String>,
    /// 1-based page number. Pages outside the valid range return an
    /// empty `entries` vector with the correct `total_after_filter`
    /// so the UI can show "no rows on this page" rather than 404.
    pub page: usize,
    /// Page size. The caller (the admin route) clamps this to a
    /// sane upper bound before calling — the reader trusts the input.
    pub page_size: usize,
}

/// Result of a [`query_history`] call.
#[derive(Debug, Clone)]
pub struct BotHistoryPage {
    /// Entries for the current page, **newest-first**. Empty if the
    /// page is past the end or the file had no matches.
    pub entries: Vec<BotLogEntry>,
    /// Total entries after filtering, **before** pagination. The UI
    /// uses this for "Showing 1-200 of N".
    pub total_after_filter: usize,
    /// Size of the source file in bytes. The UI shows this in the
    /// date sidebar so operators can see at a glance that a day was
    /// unusually busy.
    pub file_bytes: u64,
}

/// Substring match for the free-text filters, or equality when the
/// caller asked for exact rows (see [`BotHistoryQuery::exact`]).
fn text_matches(value: &str, want: &str, exact: bool) -> bool {
    if exact {
        value == want
    } else {
        value.contains(want)
    }
}

/// List the UTC dates that have a JSONL file in `dir`, newest first.
///
/// Cheap: one `read_dir` call, one `str::parse::<NaiveDate>` per
/// `bot-*.jsonl` filename. The writer's name format
/// (`bot-YYYY-MM-DD.jsonl`) is the only recognised prefix — anything
/// else (operator-dropped notes, logrotate leftovers, dotfiles) is
/// silently skipped so a stray `bot-2026-13-99.jsonl` from a typo
/// doesn't crash the page.
///
/// Returns an empty `Vec` if the directory doesn't exist (a fresh
/// install before the first bot hit).
pub fn list_dates(dir: &Path) -> std::io::Result<Vec<NaiveDate>> {
    let mut dates = Vec::new();
    if !dir.exists() {
        return Ok(dates);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // Skip directories (e.g. `.`, `..`, logrotate staging dirs).
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // bot-YYYY-MM-DD.jsonl — strip prefix + suffix, parse middle.
        let Some(date_str) = name
            .strip_prefix("bot-")
            .and_then(|s| s.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if let Ok(date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
            dates.push(date);
        }
    }
    // Newest first — the UI's date list expects reverse-chronological
    // order so today is at the top.
    dates.sort_by(|a, b| b.cmp(a));
    Ok(dates)
}

/// Size of the JSONL file for `date`, in bytes. Returns `Ok(0)` if
/// the file doesn't exist (the date list still surfaces the entry
/// — a deleted-after-listing file isn't worth a warning).
pub fn file_size_for(dir: &Path, date: NaiveDate) -> std::io::Result<u64> {
    let path = file_path_for(dir, date);
    match std::fs::metadata(&path) {
        Ok(m) => Ok(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

/// Read the day's JSONL file, apply the filters, paginate, return.
///
/// Returns `Ok(BotHistoryPage { entries: vec![], .. })` if the file
/// doesn't exist or is empty — never an error. Parse failures on
/// individual lines are skipped (counted in `dropped_lines`) so a
/// single bad row from a mid-write crash doesn't blank the page.
///
/// ## Sort order
///
/// Newest-first across the whole file, then paginated. The live tail
/// also prepends newest, so the operator's eye doesn't have to flip
/// directions between pages.
///
/// ## Cost
///
/// O(N) over the file's line count (one allocation per entry, one
/// `serde_json::from_str` per line, no extra indexing). For the
/// typical bot-volume dataset (~10k entries/day) this is sub-100ms
/// on a developer laptop and well under the 1-second HTMX request
/// budget. A 100k-entry busy day costs ~1s; if traffic ever crosses
/// that, swap the implementation for a `BufReader::lines()` stream
/// + binary search on timestamp boundaries.
pub fn query_history(dir: &Path, q: &BotHistoryQuery) -> std::io::Result<BotHistoryPage> {
    let path = file_path_for(dir, q.date);
    // `NotFound` collapses to "no data" rather than an error — the
    // operator-facing message is the same either way and an error
    // would force every caller to special-case it.
    let body = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BotHistoryPage {
                entries: Vec::new(),
                total_after_filter: 0,
                file_bytes: 0,
            });
        }
        Err(e) => {
            return Err(std::io::Error::new(
                e.kind(),
                format!("bot_history: read {} failed: {e}", path.display()),
            ));
        }
    };

    let file_bytes = body.len() as u64;
    let method_upper = q.method.as_deref().map(|m| m.to_ascii_uppercase());

    // Parse + filter + collect. Skipping a corrupt line is cheaper
    // than failing the whole page — the writer is append-only and a
    // partial last line is the realistic failure mode (process kill
    // between the write and the fdatasync).
    let mut all: Vec<BotLogEntry> = Vec::with_capacity(1024);
    for line in body.lines() {
        if line.is_empty() {
            continue;
        }
        let entry = match serde_json::from_str::<BotLogEntry>(line) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if let Some(bot) = q.bot_name.as_deref()
            && entry.bot_name.as_ref() != bot
        {
            continue;
        }
        if let Some(host) = q.host.as_deref()
            && !text_matches(&entry.host, host, q.exact)
        {
            continue;
        }
        if let Some(p) = q.path.as_deref()
            && !text_matches(&entry.path, p, q.exact)
        {
            continue;
        }
        if let Some(status) = q.status
            && entry.status != status
        {
            continue;
        }
        if let Some(method) = method_upper.as_deref()
            && entry.method.to_ascii_uppercase() != method
        {
            continue;
        }
        if let Some(ip) = q.client_ip.as_deref()
            && !entry.client_ip.contains(ip)
        {
            continue;
        }
        all.push(entry);
    }

    // Newest first — single pass, stable on equal timestamps so the
    // pagination is deterministic when many entries share a
    // millisecond.
    all.sort_by_key(|e| std::cmp::Reverse(e.timestamp));

    let total_after_filter = all.len();
    // Saturating math so `page = 0` (defensive — the UI starts at 1)
    // doesn't underflow. `skip` past the end returns an empty Vec.
    let page = q.page.max(1);
    let page_size = q.page_size.max(1);
    let start = (page - 1).saturating_mul(page_size);
    let entries: Vec<BotLogEntry> = all.into_iter().skip(start).take(page_size).collect();

    Ok(BotHistoryPage {
        entries,
        total_after_filter,
        file_bytes,
    })
}

/// Local-time rendering shared by the detail rows and the stats
/// tables, so a hit at the same instant reads the same in both views.
fn format_timestamp_local(ts: DateTime<Utc>) -> String {
    let d = ts.with_timezone(&chrono::Local);
    format!(
        "{}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        d.year(),
        d.month(),
        d.day(),
        d.hour(),
        d.minute(),
        d.second(),
        d.timestamp_subsec_millis(),
    )
}

/// Distinct `(bot, path)` keys retained while summarising one host
/// in one file. Bot hit counts stay exact past the cap; further
/// paths are dropped from the URL table and [`BotHistoryStats::urls_capped`]
/// is set. The cap exists so one host crawled across millions of
/// paths cannot OOM the admin process during a stats render.
pub const MAX_STATS_URLS_PER_HOST: usize = 50_000;

/// One UTC log file (`bot-YYYY-MM-DD.jsonl`) summarised for the
/// history stats view.
///
/// The file name is the date. Rows are not re-bucketed by the
/// timestamp inside the line: a batch flushed just after UTC
/// midnight counts toward the file it was written into. That is
/// the grain operators compare across days.
#[derive(Debug, Clone)]
pub struct BotHistoryStatsQuery {
    /// Which `bot-YYYY-MM-DD.jsonl` to summarise.
    pub date: NaiveDate,
    /// Exact `host` match. `None` summarises the whole file: bot
    /// rows merge one `bot_name` across hosts, and each path row
    /// stays tied to its own host so the same path on two hosts
    /// does not collapse.
    pub host: Option<String>,
    /// Exact `bot_name` match. Narrows the path table only; the
    /// bot table stays the full rollup unless [`Self::path`] is
    /// also set.
    pub bot_name: Option<String>,
    /// Exact `path` match. Bot rows then count hits on this path
    /// only, which is the bot breakdown opened from a path row.
    pub path: Option<String>,
    /// Max URL rows returned, after sorting by hits descending.
    /// `url_total` still counts every retained path.
    pub url_limit: usize,
}

/// Per-host totals inside one file. `distinct_bots` is the number
/// of different `bot_name` values that hit this host.
#[derive(Debug, Clone)]
pub struct BotDayHostRow {
    pub host: String,
    pub hits: u64,
    pub distinct_bots: usize,
}

/// One bot's activity against the selected host in this file.
#[derive(Debug, Clone)]
pub struct BotDayBotRow {
    pub bot_name: String,
    pub bot_vendor: String,
    pub hits: u64,
    pub unique_urls: usize,
    pub last_status: u16,
    pub last_seen: DateTime<Utc>,
}

impl BotDayBotRow {
    /// Same shape as [`BotLogEntry::timestamp_local`].
    pub fn last_seen_local(&self) -> String {
        format_timestamp_local(self.last_seen)
    }
}

/// One path inside the selected file, after merging every bot that
/// crawled it. `host` keeps two hosts' `/` from collapsing when the
/// query has no host filter. `bot_name` is set only when a single
/// bot owns the row (a bot filter, or only one bot hit the path);
/// `bots_label` always lists every bot and its hits.
#[derive(Debug, Clone)]
pub struct BotDayUrlRow {
    pub host: String,
    /// Single bot for this path, or empty when several bots share it.
    pub bot_name: String,
    /// `"googlebot 2 · bingbot 1"`, hits descending.
    pub bots_label: String,
    pub path: String,
    pub hits: u64,
    pub last_status: u16,
}

/// Result of [`query_history_stats`].
#[derive(Debug, Clone)]
pub struct BotHistoryStats {
    /// Every host in the selected file, hits descending.
    pub hosts: Vec<BotDayHostRow>,
    /// Bots in the selected file, optionally narrowed to
    /// [`BotHistoryStatsQuery::host`]. When [`BotHistoryStatsQuery::path`]
    /// is set, `hits` count that path only. One row per `bot_name`.
    pub bots: Vec<BotDayBotRow>,
    /// Paths after the optional bot filter and `url_limit`. One
    /// row per host+path, with every bot that hit it merged.
    /// On the summary, `/robots.txt`, `/sitemap.xml`, and every
    /// other non-200 path stay in this list even past `url_limit`.
    /// A bot's path list keeps every non-200 the same way, and
    /// sorts those rows ahead of 200s.
    pub urls: Vec<BotDayUrlRow>,
    /// URL rows matching the filters before the display limit.
    pub url_total: usize,
    /// Paths whose last status is 404. Counted before the display limit.
    pub paths_404: usize,
    /// Paths whose last status is 301.
    pub paths_301: usize,
    /// Paths whose last status is 500–599.
    pub paths_5xx: usize,
    /// `true` when new paths were dropped after
    /// [`MAX_STATS_URLS_PER_HOST`]. Bot `hits` are still exact.
    pub urls_capped: bool,
    /// Byte size of the selected file. `0` when the file is missing.
    pub file_bytes: u64,
}

/// Summarise one UTC bot-log file.
///
/// Host comparison is exact (the stats UI picks a host that
/// actually appears in the file). A missing file is an empty
/// summary, not an error — same contract as [`query_history`].
pub fn query_history_stats(
    dir: &Path,
    q: &BotHistoryStatsQuery,
) -> std::io::Result<BotHistoryStats> {
    let host = non_empty(q.host.as_deref());
    let bot = non_empty(q.bot_name.as_deref());
    let path = non_empty(q.path.as_deref());
    let body = read_jsonl(dir, q.date)?;
    let file_bytes = body.as_ref().map(|s| s.len() as u64).unwrap_or(0);
    let mut stats = summarize_lines(
        body.as_deref().unwrap_or(""),
        &SummarizeOpts {
            host,
            bot_name: bot,
            path,
            url_limit: q.url_limit,
            url_cap: MAX_STATS_URLS_PER_HOST,
        },
    );
    stats.file_bytes = file_bytes;

    Ok(stats)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

fn read_jsonl(dir: &Path, date: NaiveDate) -> std::io::Result<Option<String>> {
    let path = file_path_for(dir, date);
    match std::fs::read_to_string(&path) {
        Ok(body) => Ok(Some(body)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(std::io::Error::new(
            e.kind(),
            format!("bot_history: read {} failed: {e}", path.display()),
        )),
    }
}

struct SummarizeOpts<'a> {
    host: Option<&'a str>,
    bot_name: Option<&'a str>,
    path: Option<&'a str>,
    url_limit: usize,
    url_cap: usize,
}

struct HostAcc {
    hits: u64,
    bots: HashSet<String>,
}

struct BotAcc {
    vendor: String,
    hits: u64,
    last_status: u16,
    last_seen: DateTime<Utc>,
    paths: HashMap<String, PathAcc>,
}

struct PathAcc {
    hits: u64,
    last_status: u16,
    last_seen: DateTime<Utc>,
}

/// Paths merged across bots for one host+path key.
struct PathFold {
    hits: u64,
    last_status: u16,
    last_seen: DateTime<Utc>,
    bots: Vec<(String, u64)>,
}

/// Map key so the same path on two hosts stays two rows.
fn path_map_key(host: &str, path: &str) -> String {
    let mut key = String::with_capacity(host.len() + path.len() + 1);
    key.push_str(host);
    key.push('\0');
    key.push_str(path);
    key
}

fn split_path_key(key: &str) -> (&str, &str) {
    key.split_once('\0').unwrap_or(("", key))
}

fn summarize_lines(body: &str, opts: &SummarizeOpts<'_>) -> BotHistoryStats {
    let mut hosts: HashMap<String, HostAcc> = HashMap::new();
    let mut selected: HashMap<String, BotAcc> = HashMap::new();
    let mut path_total: usize = 0;
    let mut urls_capped = false;

    for line in body.lines() {
        if line.is_empty() {
            continue;
        }
        let entry = match serde_json::from_str::<BotLogEntry>(line) {
            Ok(entry) => entry,
            Err(_) => continue,
        };

        let host_acc = hosts.entry(entry.host.clone()).or_insert_with(|| HostAcc {
            hits: 0,
            bots: HashSet::new(),
        });
        host_acc.hits += 1;
        if !host_acc.bots.contains(entry.bot_name.as_ref()) {
            host_acc.bots.insert(entry.bot_name.to_string());
        }

        if let Some(want_host) = opts.host
            && entry.host != want_host
        {
            continue;
        }

        if let Some(bot) = selected.get_mut(entry.bot_name.as_ref()) {
            note_bot_hit(bot, &entry, &mut path_total, opts.url_cap, &mut urls_capped);
        } else {
            let mut bot = BotAcc {
                vendor: entry.bot_vendor.to_string(),
                hits: 0,
                last_status: entry.status,
                last_seen: entry.timestamp,
                paths: HashMap::new(),
            };
            note_bot_hit(
                &mut bot,
                &entry,
                &mut path_total,
                opts.url_cap,
                &mut urls_capped,
            );
            selected.insert(entry.bot_name.to_string(), bot);
        }
    }

    let mut host_rows: Vec<BotDayHostRow> = hosts
        .into_iter()
        .map(|(host, acc)| BotDayHostRow {
            host,
            hits: acc.hits,
            distinct_bots: acc.bots.len(),
        })
        .collect();
    host_rows.sort_by(|a, b| b.hits.cmp(&a.hits).then_with(|| a.host.cmp(&b.host)));

    let mut bot_rows = Vec::with_capacity(selected.len());
    let mut folded: HashMap<String, PathFold> = HashMap::new();
    for (bot_name, acc) in selected {
        let matched: Vec<(&str, &PathAcc)> = match opts.path {
            Some(want) => acc
                .paths
                .iter()
                .filter(|(key, _)| split_path_key(key).1 == want)
                .map(|(key, path_acc)| (key.as_str(), path_acc))
                .collect(),
            None => acc
                .paths
                .iter()
                .map(|(key, path_acc)| (key.as_str(), path_acc))
                .collect(),
        };
        if opts.path.is_some() && matched.is_empty() {
            continue;
        }
        let (hits, unique_urls, last_status, last_seen) = if opts.path.is_some() {
            let hits = matched.iter().map(|(_, path_acc)| path_acc.hits).sum();
            let latest = matched
                .iter()
                .max_by_key(|(_, path_acc)| path_acc.last_seen)
                .expect("matched path");
            (
                hits,
                matched.len(),
                latest.1.last_status,
                latest.1.last_seen,
            )
        } else {
            (acc.hits, acc.paths.len(), acc.last_status, acc.last_seen)
        };
        let include_urls = match opts.bot_name {
            Some(name) => name == bot_name,
            None => true,
        };
        if include_urls {
            for (key, path_acc) in matched {
                let fold = folded.entry(key.to_string()).or_insert_with(|| PathFold {
                    hits: 0,
                    last_status: path_acc.last_status,
                    last_seen: path_acc.last_seen,
                    bots: Vec::new(),
                });
                fold.hits += path_acc.hits;
                if path_acc.last_seen >= fold.last_seen {
                    fold.last_seen = path_acc.last_seen;
                    fold.last_status = path_acc.last_status;
                }
                fold.bots.push((bot_name.clone(), path_acc.hits));
            }
        }
        bot_rows.push(BotDayBotRow {
            bot_name,
            bot_vendor: acc.vendor,
            hits,
            unique_urls,
            last_status,
            last_seen,
        });
    }
    bot_rows.sort_by(|a, b| {
        b.hits
            .cmp(&a.hits)
            .then_with(|| a.bot_name.cmp(&b.bot_name))
    });
    let mut url_rows: Vec<BotDayUrlRow> = folded
        .into_iter()
        .map(|(key, fold)| {
            let (host, path) = split_path_key(&key);
            let mut bots = fold.bots;
            bots.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let bots_label = bots
                .iter()
                .map(|(name, hits)| format!("{name} {hits}"))
                .collect::<Vec<_>>()
                .join(" · ");
            let bot_name = if bots.len() == 1 {
                bots[0].0.clone()
            } else {
                String::new()
            };
            BotDayUrlRow {
                host: host.to_string(),
                path: path.to_string(),
                bot_name,
                bots_label,
                hits: fold.hits,
                last_status: fold.last_status,
            }
        })
        .collect();
    let bot_drill = opts.bot_name.is_some();
    let (paths_404, paths_301, paths_5xx) = status_tallies(&url_rows);
    url_rows.sort_by(|a, b| {
        url_display_rank(a, bot_drill)
            .cmp(&url_display_rank(b, bot_drill))
            .then(b.hits.cmp(&a.hits))
            .then(a.host.cmp(&b.host))
            .then(a.path.cmp(&b.path))
    });
    let url_total = url_rows.len();
    let mut kept = Vec::with_capacity(url_rows.len().min(opts.url_limit.saturating_add(64)));
    let mut healthy_kept = 0usize;
    for row in url_rows {
        if url_kept_past_limit(&row, bot_drill) {
            kept.push(row);
        } else if healthy_kept < opts.url_limit {
            kept.push(row);
            healthy_kept += 1;
        }
    }

    BotHistoryStats {
        hosts: host_rows,
        bots: bot_rows,
        urls: kept,
        url_total,
        paths_404,
        paths_301,
        paths_5xx,
        urls_capped,
        file_bytes: 0,
    }
}

/// `/robots.txt` and `/sitemap.xml` are the crawl files an
/// operator checks on every host, so the stats summary keeps
/// them pinned next to the other non-200 paths even past the
/// display limit. Public so the admin route can share the
/// definition instead of duplicating it.
pub fn is_seo_crawl_path(path: &str) -> bool {
    path == "/robots.txt" || path == "/sitemap.xml"
}

/// Lower ranks are listed first. A bot drill only lifts non-200
/// paths. The summary also pins the two crawl files, including when
/// their last status is 200.
fn url_display_rank(row: &BotDayUrlRow, bot_drill: bool) -> u8 {
    if bot_drill {
        return u8::from(row.last_status == 200);
    }
    match row.path.as_str() {
        "/robots.txt" => 0,
        "/sitemap.xml" => 1,
        _ if row.last_status != 200 => 2,
        _ => 3,
    }
}

fn url_kept_past_limit(row: &BotDayUrlRow, bot_drill: bool) -> bool {
    if bot_drill {
        row.last_status != 200
    } else {
        is_seo_crawl_path(&row.path) || row.last_status != 200
    }
}

fn status_tallies(urls: &[BotDayUrlRow]) -> (usize, usize, usize) {
    let mut paths_404 = 0usize;
    let mut paths_301 = 0usize;
    let mut paths_5xx = 0usize;
    for row in urls {
        if row.last_status == 404 {
            paths_404 += 1;
        } else if row.last_status == 301 {
            paths_301 += 1;
        } else if (500..600).contains(&row.last_status) {
            paths_5xx += 1;
        }
    }
    (paths_404, paths_301, paths_5xx)
}

fn note_bot_hit(
    bot: &mut BotAcc,
    entry: &BotLogEntry,
    path_total: &mut usize,
    url_cap: usize,
    urls_capped: &mut bool,
) {
    bot.hits += 1;
    if entry.timestamp >= bot.last_seen {
        bot.last_seen = entry.timestamp;
        bot.last_status = entry.status;
        bot.vendor = entry.bot_vendor.to_string();
    }
    let key = path_map_key(&entry.host, &entry.path);
    if let Some(path) = bot.paths.get_mut(&key) {
        path.hits += 1;
        if entry.timestamp >= path.last_seen {
            path.last_seen = entry.timestamp;
            path.last_status = entry.status;
        }
        return;
    }
    if *path_total >= url_cap {
        *urls_capped = true;
        return;
    }
    bot.paths.insert(
        key,
        PathAcc {
            hits: 1,
            last_status: entry.status,
            last_seen: entry.timestamp,
        },
    );
    *path_total += 1;
}

/// How many UTC files [`write_dev_fixture`] replaces, including today.
///
/// Seven days is enough for the dev dashboard to show a small
/// history, and short enough that `make start-ngx` does not
/// wipe an operator's older real logs sitting further back in
/// the same directory.
pub const DEV_FIXTURE_DAYS: usize = 7;

/// One crawl hit in the dev fixture. `'static` so the tables below
/// can live in the binary instead of being rebuilt per row.
struct FixtureHit {
    bot_name: &'static str,
    bot_vendor: &'static str,
    category: BotCategory,
    host: &'static str,
    path: &'static str,
    status: u16,
    method: &'static str,
    client_ip: &'static str,
}

/// Hits written into every fixture day. Today's file repeats this
/// table so the history table paginates (page size 50).
const FIXTURE_CORE: &[FixtureHit] = &[
    FixtureHit {
        bot_name: "googlebot",
        bot_vendor: "Google",
        category: BotCategory::SearchEngine,
        host: "www.example.com",
        path: "/",
        status: 200,
        method: "GET",
        client_ip: "66.249.66.1",
    },
    FixtureHit {
        bot_name: "googlebot",
        bot_vendor: "Google",
        category: BotCategory::SearchEngine,
        host: "www.example.com",
        path: "/robots.txt",
        status: 200,
        method: "HEAD",
        client_ip: "66.249.66.1",
    },
    FixtureHit {
        bot_name: "googlebot",
        bot_vendor: "Google",
        category: BotCategory::SearchEngine,
        host: "www.example.com",
        path: "/sitemap.xml",
        status: 200,
        method: "GET",
        client_ip: "66.249.66.1",
    },
    FixtureHit {
        bot_name: "googlebot",
        bot_vendor: "Google",
        category: BotCategory::SearchEngine,
        host: "www.example.com",
        path: "/docs/install",
        status: 200,
        method: "GET",
        client_ip: "66.249.66.1",
    },
    FixtureHit {
        bot_name: "googlebot",
        bot_vendor: "Google",
        category: BotCategory::SearchEngine,
        host: "www.example.com",
        path: "/missing",
        status: 404,
        method: "GET",
        client_ip: "66.249.66.1",
    },
    FixtureHit {
        bot_name: "bingbot",
        bot_vendor: "Microsoft",
        category: BotCategory::SearchEngine,
        host: "www.example.com",
        path: "/",
        status: 200,
        method: "GET",
        client_ip: "157.55.39.1",
    },
    FixtureHit {
        bot_name: "bingbot",
        bot_vendor: "Microsoft",
        category: BotCategory::SearchEngine,
        host: "www.example.com",
        path: "/sitemap.xml",
        status: 200,
        method: "GET",
        client_ip: "157.55.39.1",
    },
    FixtureHit {
        bot_name: "gptbot",
        bot_vendor: "OpenAI",
        category: BotCategory::AiBot,
        host: "www.example.com",
        path: "/blog/hello",
        status: 200,
        method: "GET",
        client_ip: "20.15.240.1",
    },
    FixtureHit {
        bot_name: "claudebot",
        bot_vendor: "Anthropic",
        category: BotCategory::AiBot,
        host: "www.example.com",
        path: "/docs/install",
        status: 200,
        method: "GET",
        client_ip: "160.79.104.1",
    },
    FixtureHit {
        bot_name: "adsbot",
        bot_vendor: "Google",
        category: BotCategory::AdsBot,
        host: "www.example.com",
        path: "/",
        status: 200,
        method: "GET",
        client_ip: "66.249.66.2",
    },
    FixtureHit {
        bot_name: "googlebot",
        bot_vendor: "Google",
        category: BotCategory::SearchEngine,
        host: "blog.example.com",
        path: "/",
        status: 200,
        method: "GET",
        client_ip: "66.249.66.1",
    },
    FixtureHit {
        bot_name: "googlebot",
        bot_vendor: "Google",
        category: BotCategory::SearchEngine,
        host: "blog.example.com",
        path: "/feed",
        status: 200,
        method: "GET",
        client_ip: "66.249.66.1",
    },
    FixtureHit {
        bot_name: "facebookexternalhit",
        bot_vendor: "Meta",
        category: BotCategory::Social,
        host: "blog.example.com",
        path: "/blog/hello",
        status: 200,
        method: "GET",
        client_ip: "173.252.64.1",
    },
    FixtureHit {
        bot_name: "uptimerobot",
        bot_vendor: "UptimeRobot",
        category: BotCategory::Monitoring,
        host: "status.example.com",
        path: "/health",
        status: 200,
        method: "GET",
        client_ip: "216.144.250.1",
    },
];

/// Shop traffic only on the three newest fixture days, so an
/// operator that opens `shop.example.com` on an older file sees
/// an empty stats panel (an easy regression to spot).
const FIXTURE_SHOP: &[FixtureHit] = &[
    FixtureHit {
        bot_name: "googlebot",
        bot_vendor: "Google",
        category: BotCategory::SearchEngine,
        host: "shop.example.com",
        path: "/products/widget",
        status: 200,
        method: "GET",
        client_ip: "66.249.66.1",
    },
    FixtureHit {
        bot_name: "amazonbot",
        bot_vendor: "Amazon",
        category: BotCategory::AiBot,
        host: "shop.example.com",
        path: "/products/widget",
        status: 301,
        method: "GET",
        client_ip: "3.224.220.1",
    },
];

fn fixture_entry(hit: &FixtureHit, timestamp: DateTime<Utc>, seq: u64) -> BotLogEntry {
    BotLogEntry {
        timestamp,
        host: hit.host.to_string(),
        method: hit.method.to_string(),
        path: hit.path.to_string(),
        status: hit.status,
        duration_ms: 8 + (seq % 40),
        backend: "direct:127.0.0.1:8080".to_string(),
        client_ip: hit.client_ip.to_string(),
        bot_name: Cow::Owned(hit.bot_name.to_string()),
        bot_vendor: Cow::Owned(hit.bot_vendor.to_string()),
        bot_category: hit.category,
        ua: format!(
            "Mozilla/5.0 (compatible; {}/1.0; +https://example.test/bot)",
            hit.bot_name
        ),
        referer: None,
    }
}

fn fixture_day(date: NaiveDate, age: usize) -> Vec<BotLogEntry> {
    // Six passes on the newest file: 14 core rows × 6 = 84, past
    // the history page size of 50. Older files are one pass so
    // the bot hit counts visibly decline as the operator scrolls
    // back through the date sidebar.
    let repeats = if age == 0 { 6 } else { 1 };
    let start = date
        .and_hms_opt(1, 0, 0)
        .expect("01:00 is a valid time")
        .and_utc();
    let mut hits: Vec<&FixtureHit> = FIXTURE_CORE.iter().collect();
    if age < 3 {
        hits.extend(FIXTURE_SHOP.iter());
    }
    let mut entries = Vec::with_capacity(repeats * hits.len());
    let mut seq = 0u64;
    for _ in 0..repeats {
        for hit in &hits {
            let timestamp = start + chrono::Duration::seconds((seq as i64) * 30);
            entries.push(fixture_entry(hit, timestamp, seq));
            seq += 1;
        }
    }
    entries
}

/// Replace the last [`DEV_FIXTURE_DAYS`] UTC bot-log files under `dir`.
///
/// Replace the last [`DEV_FIXTURE_DAYS`] UTC bot-log files under
/// `dir`.
///
/// `today` is the newest file name. Each file is a complete rewrite, so
/// running this again yields the same rows for those dates. Files older
/// than the window are not deleted. The rows are real [`BotLogEntry`]
/// JSONL: several hosts, every bot category, a 404, and enough lines on
/// `today` to paginate History. `www.example.com` is in every file;
/// `shop.example.com` is only in the three newest.
///
/// ## Safety: refuse to overwrite non-fixture data
///
/// Without `force`, an existing file is only overwritten when the
/// first JSONL line parses and its host matches the fixture's
/// known dev hosts (`*.example.com`, `*.example.org`, `*.test`).
/// A real bot log captured on this host — e.g. a production
/// domain in `./logs/bots` — fails the check and gets an
/// [`std::io::ErrorKind::AlreadyExists`] error instead of being
/// silently clobbered. Callers that genuinely want to replace
/// non-fixture data (the `make init-data` dev convenience) pass
/// `force = true`.
pub fn write_dev_fixture(dir: &Path, today: NaiveDate, force: bool) -> std::io::Result<usize> {
    std::fs::create_dir_all(dir)?;
    for age in 0..DEV_FIXTURE_DAYS {
        let date = today - chrono::Duration::days(age as i64);
        let path = file_path_for(dir, date);
        if !force && path.exists() {
            // Peek at the first JSONL line. An empty file or one
            // whose first line matches the fixture dev hosts is
            // safe to overwrite; anything else is real traffic.
            match std::fs::read_to_string(&path) {
                Ok(body) => {
                    let first = body.lines().find(|l| !l.is_empty());
                    if let Some(line) = first
                        && !is_fixture_host_line(line)
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            format!(
                                "bot_log: {} already contains non-fixture data; \
                                 refusing to overwrite (pass force=true to replace)",
                                path.display(),
                            ),
                        ));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Race: the file vanished between `path.exists()`
                    // and `read_to_string`. Treat as "no data yet" —
                    // the write below will create it.
                }
                Err(e) => return Err(e),
            }
        }
        let mut body = String::new();
        for entry in fixture_day(date, age) {
            let line = serde_json::to_string(&entry).map_err(|err| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string())
            })?;
            body.push_str(&line);
            body.push('\n');
        }
        std::fs::write(path, body)?;
    }
    Ok(DEV_FIXTURE_DAYS)
}

/// Heuristic: the dev fixture only writes entries under
/// `*.example.com`, `*.example.org`, and `*.test`. A real
/// production host (e.g. `shop.acme.com`) fails the check, and
/// `make init-data` will refuse to overwrite instead of
/// silently wiping it. False positives (a dev box that
/// actually uses example.com and has real bot traffic) cost
/// one `--force` round-trip — far better than the silent
/// overwrite we're avoiding.
fn is_fixture_host_line(line: &str) -> bool {
    let Ok(entry) = serde_json::from_str::<BotLogEntry>(line) else {
        // Unparseable: don't claim it's a fixture — let the
        // caller decide via `--force`.
        return false;
    };
    let host = entry.host.as_str();
    host.ends_with(".example.com") || host.ends_with(".example.org") || host.ends_with(".test")
}

#[cfg(test)]
mod tests;
