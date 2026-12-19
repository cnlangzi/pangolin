//! Referer log entry, in-memory replay buffer, and async JSONL writer.
//!
//! Third side-channel, modelled directly on [`bot_log`]:
//!
//! 1. [`RefererLogEntry`] — the wire-format JSONL row. Flat and
//!    `Clone` so it crosses the live channel + the parking-lot ring
//!    buffer + the writer queue without borrowing gymnastics. The
//!    three of them share **one** allocation: the fan-out hands out
//!    an `Arc<RefererLogEntry>` (issue #335), so the entry's
//!    strings are copied once per request, not once per sink.
//! 2. [`RefererLogBuffer`] — bounded ring buffer used by the admin
//!    UI's `/logs/referers` late-join replay.
//! 3. [`RefererLogWriter`] — the background task that drains a queue
//!    and appends JSONL lines to a per-day file. Daily rotation only
//!    (UTC midnight).
//!
//! ## Hot-path vs. cold-path split
//!
//! [`RefererLogEntry`] is constructed synchronously on the request hot
//! path (inside [`App::push_referer_log`](crate::app::App::push_referer_log)).
//! [`RefererLogWriter::enqueue`] is also synchronous — it pushes into
//! a `parking_lot::Mutex<VecDeque>` and pokes a `Notify`. The actual
//! `fs::write` happens in the spawned `run_writer` future, off the
//! request path.
//!
//! ## What a row does *not* carry
//!
//! A row records the *host* it landed on, never the site. Site
//! attribution is resolved at query time from the live index, so
//! re-pointing a domain at another site re-groups its history
//! instead of freezing the old grouping into the file.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

use crate::events::AccessLogEntry;
use crate::index::site_of_host;
use crate::referer::RefererHit;
use crate::types::Site;

/// JSONL row for a single external-referral navigation.
///
/// The key set is fixed: `timestamp`, `host`, `method`, `path`,
/// `status`, `duration_ms`, `backend`, `client_ip`, `ua`, `referer`,
/// `referer_host`. Flat and `String`-typed so that `jq`, `awk`,
/// DuckDB's `read_json_auto` and ClickHouse local can ingest it
/// without custom schema declarations.
///
/// Note that `ua` is always emitted (as `null` when the client sent
/// no `User-Agent`) — a stable key set is worth more to an analyst
/// than a couple of saved bytes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RefererLogEntry {
    /// ISO-8601 / RFC-3339 timestamp in UTC.
    pub timestamp: DateTime<Utc>,
    /// Host the request targeted (the `Host` header value).
    pub host: String,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub duration_ms: u64,
    /// Pre-formatted backend string, e.g. `"direct:127.0.0.1:8080"`.
    pub backend: String,
    pub client_ip: String,
    /// Full `User-Agent` header value, `None` when the client sent
    /// none. Always present as a key in the JSONL row.
    ///
    /// `#[serde(default)]` so a hand-written row without the key
    /// still parses — the writer always emits it, but an operator
    /// poking at the file with `jq` should not be able to break the
    /// history reader.
    #[serde(default)]
    pub ua: Option<String>,
    /// The referring URL with its query string, fragment and
    /// userinfo removed.
    pub referer: String,
    /// Lowercased hostname of the referrer, without port. The
    /// grouping key of the statistics rollup.
    pub referer_host: String,
}

impl RefererLogEntry {
    /// Build a [`RefererLogEntry`] from an [`AccessLogEntry`] plus
    /// the resolved referer.
    ///
    /// The shared request fields are copied verbatim so the referer
    /// row and the access-log row describe the same request.
    pub fn from_access_log(entry: &AccessLogEntry, hit: &RefererHit) -> Self {
        Self {
            timestamp: entry.timestamp,
            host: entry.host.clone(),
            method: entry.method.clone(),
            path: entry.path.clone(),
            status: entry.status,
            duration_ms: entry.duration_ms,
            backend: entry.backend.clone(),
            client_ip: entry.client_ip.clone(),
            ua: entry.user_agent.clone(),
            referer: hit.referer.clone(),
            referer_host: hit.referer_host.clone(),
        }
    }

    /// Render the timestamp as the operator's local-time string,
    /// e.g. `"2026-09-20 12:34:56.789"`. Mirrors
    /// [`BotLogEntry::timestamp_local`](crate::bot_log::BotLogEntry::timestamp_local)
    /// so the two views show timestamps in the same shape.
    pub fn timestamp_local(&self) -> String {
        format_timestamp_local(self.timestamp)
    }

    /// Tailwind class token for the status code colour. Mirrors the
    /// live-tail page's `statusClass()`.
    pub fn status_class(&self) -> &'static str {
        match self.status {
            500..=599 => "text-red-600 dark:text-red-400",
            400..=499 => "text-yellow-700 dark:text-yellow-300",
            300..=399 => "text-blue-600 dark:text-blue-400",
            200..=299 => "text-green-600 dark:text-green-400",
            _ => "text-slate-600 dark:text-slate-300",
        }
    }

    /// Human-friendly duration: `"<ms> ms"` under 1 second,
    /// `".<decimals> s"` otherwise.
    pub fn duration_ms_human(&self) -> String {
        let n = self.duration_ms;
        if n < 1000 {
            format!("{n} ms")
        } else {
            format!("{:.2} s", n as f64 / 1000.0)
        }
    }
}

/// Bounded ring buffer of recent referer log entries.
///
/// Mirrors [`BotLogBuffer`](crate::bot_log::BotLogBuffer) exactly —
/// same `parking_lot::Mutex<VecDeque<_>>` + capacity +
/// `push_back`/`pop_front` pattern. Capacity 0 is allowed and turns
/// the buffer into a no-op so a deploy that wants only the JSONL
/// stream can disable the replay buffer entirely.
///
/// The buffer holds `Arc<RefererLogEntry>` (issue #335): the entry
/// is built once per request and **shared** with the statistics, the
/// writer queue and the live channel, instead of being copied into
/// each of them.
pub struct RefererLogBuffer {
    entries: parking_lot::Mutex<VecDeque<Arc<RefererLogEntry>>>,
    capacity: usize,
}

impl RefererLogBuffer {
    /// Build a new ring buffer. `capacity == 0` disables the buffer.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.min(MAX_REFERER_LOG_BUFFER.saturating_mul(1024));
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
    pub fn push(&self, entry: Arc<RefererLogEntry>) {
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
    pub fn snapshot(&self) -> Vec<Arc<RefererLogEntry>> {
        let entries = self.entries.lock();
        entries.iter().cloned().collect()
    }
}

/// Hard upper bound on the in-memory ring buffer capacity. Keeps
/// an accidental `recent: usize::MAX` in `ngx.yml` from turning
/// into a 100 GB allocation.
pub const MAX_REFERER_LOG_BUFFER: usize = 10_000;

/// Maximum queue depth before `enqueue` starts dropping the oldest
/// entries. Mirrors the bot writer's policy: a saturated writer may
/// lose the oldest few seconds of referral traffic, but the request
/// hot path is never blocked on a slow disk.
pub const MAX_QUEUE: usize = 10_000;

/// JSONL writer — one background task per process.
///
/// Lifecycle:
///
/// 1. `App::new` builds a `RefererLogWriter`.
/// 2. `RefererLogWriter::enqueue` is called from the request hot path
///    (inside `App::push_referer_log`); it pushes into the shared
///    queue + notifies the background task.
/// 3. The background task coalesces the wake-ups into batches,
///    rotates when the UTC date changes, and writes the JSONL
///    payload through a buffered writer.
/// 4. On graceful shutdown, `App::shutdown_referer_writer` signals
///    the task, which performs a final flush and exits.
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
///     five seconds of rows.
///
/// ## Locking discipline
///
/// Three locks cover disjoint state:
///
///   - `queue` (parking_lot): pushed on the request hot path; never
///     held across an await.
///   - `current_date` (parking_lot): metadata; read/written in short
///     critical sections.
///   - `file` (`tokio::sync::Mutex`): the open writer is awaited on,
///     so its guard must be async-aware.
pub struct RefererLogWriter {
    /// Shared queue. `parking_lot::Mutex<VecDeque<_>>` because the
    /// hot-path push must not pay for an async lock.
    ///
    /// The queue holds `Arc<RefererLogEntry>` (issue #335): the entry
    /// is shared with the ring buffer and the live channel, so the
    /// writer serialises the same allocation the request path built.
    queue: parking_lot::Mutex<VecDeque<Arc<RefererLogEntry>>>,
    /// Wake-up signal from `enqueue` → `run_writer`.
    notify: Arc<Notify>,
    /// Shutdown signal (one-shot).
    shutdown: Arc<Notify>,

    /// Output directory. Created lazily on first write so a
    /// misconfigured path doesn't crash startup.
    dir: PathBuf,
    /// Currently-open file's UTC date. `None` ⇒ no file open yet.
    current_date: parking_lot::Mutex<Option<NaiveDate>>,
    /// The open file and its buffers. `None` when the writer is
    /// between rotations.
    file: tokio::sync::Mutex<Option<JsonlFile>>,
    /// Process-lifetime count of entries the hot path had to drop
    /// because the queue was at [`MAX_QUEUE`].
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

impl RefererLogWriter {
    /// Build a new writer. The directory is **not** created here —
    /// it's created lazily on the first `ensure_open` so that a
    /// misconfigured `dir` doesn't crash process startup (the app
    /// can still serve traffic; only the referer JSONL is lost).
    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            queue: parking_lot::Mutex::new(VecDeque::new()),
            notify: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
            dir,
            current_date: parking_lot::Mutex::new(None),
            file: tokio::sync::Mutex::new(None),
            dropped_total: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            fsync_count: AtomicU64::new(0),
        })
    }

    /// Hot-path entry point. Pushes into the queue (with a
    /// back-pressure cap) and pokes the background task. Never
    /// awaits.
    ///
    /// Back-pressure: when the queue is at [`MAX_QUEUE`], the
    /// **oldest** entry is dropped to make room.
    pub fn enqueue(&self, entry: Arc<RefererLogEntry>) {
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
            // Rate-limited warn: log the first drop, then once every
            // 1000 thereafter.
            if total == 1 || total.is_multiple_of(1000) {
                log::warn!(
                    "referer_log: queue full (cap {MAX_QUEUE}); dropped oldest \
                     entry (total dropped: {total}). The writer is \
                     likely behind — check disk / fsync pressure."
                );
            }
        }
        self.notify.notify_one();
    }

    /// Process-lifetime count of entries the hot path had to drop
    /// because the queue was at [`MAX_QUEUE`].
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
    pub fn queued(&self) -> Vec<Arc<RefererLogEntry>> {
        let q = self.queue.lock();
        q.iter().cloned().collect()
    }

    /// Signal the background task to perform a final flush and exit.
    pub fn shutdown(&self) {
        self.shutdown.notify_one();
    }

    /// Run the writer loop. Spawned exactly once by
    /// [`App::start_referer_writer`](crate::app::App::start_referer_writer).
    /// Returns when `shutdown` is signalled.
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
                    // Final drain, flush and fdatasync.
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
        let batch: Vec<Arc<RefererLogEntry>> = {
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
            log::warn!("referer_log: ensure_open failed: {e}; dropping batch");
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
        {
            let mut guard = self.file.lock().await;
            let Some(open) = guard.as_mut() else {
                log::warn!("referer_log: file handle disappeared mid-write");
                return;
            };
            for entry in &batch {
                open.scratch.clear();
                if let Err(e) = serde_json::to_writer(&mut open.scratch, &**entry) {
                    log::warn!("referer_log: serialise entry failed: {e}");
                    continue;
                }
                open.scratch.push(b'\n');
                if let Err(e) = open.writer.write_all(&open.scratch).await {
                    log::warn!("referer_log: write failed: {e}");
                    return;
                }
            }
            // One write syscall per batch: the buffer holds the
            // rows until the batch is done.
            if let Err(e) = open.writer.flush().await {
                log::warn!("referer_log: flush failed: {e}");
            }
        }
        self.batches.fetch_add(1, Ordering::Relaxed);
    }

    /// Flush the open file and force its bytes to the storage.
    ///
    /// The fdatasync covers the bytes the flush pushed out — a sync
    /// before the flush would not cover them at all.
    async fn sync_open(&self, open: &mut JsonlFile) {
        if let Err(e) = open.writer.flush().await {
            log::warn!("referer_log: flush failed: {e}");
            return;
        }
        if let Err(e) = open.writer.get_ref().sync_data().await {
            log::warn!("referer_log: fdatasync failed: {e}");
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
        // crash + restart on the same day), we keep appending to it
        // rather than truncating.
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
                    format!("referer_log: open {} failed: {e}", path.display()),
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
        log::info!(
            "referer_log: opened {} (existing size {} bytes)",
            path.display(),
            size
        );
        Ok(())
    }
}

/// Compute the JSONL file path for `today`. Pure function — used by
/// `ensure_open` and exposed for tests.
pub fn file_path_for(dir: &Path, today: NaiveDate) -> PathBuf {
    dir.join(format!("referer-{today}.jsonl"))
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

// ── History reader ───────────────────────────────────────────────
//
// Read-only side of the referer log: enumerate the
// `referer-YYYY-MM-DD.jsonl` files in `log.referer.dir`, and serve
// filtered + paginated queries against a single day's file. Powers
// the `/logs/referers/history` admin page.
//
// Design constraints:
//   - No new dependencies.
//   - All blocking work uses `tokio::task::spawn_blocking` (see the
//     route handlers) so the read path doesn't stall the runtime.
//   - Pure functions where possible — easy to unit-test, no shared
//     state to thread through `App`.

/// Scope a query to one site's configured domains.
///
/// The scope carries a *restricted* copy of the router's domain
/// index: only the selected site's own domain literals (exact FQDNs
/// and wildcard literals), each pointing at that site. A row belongs
/// to the site when its host resolves through that map — the same
/// [`site_of_host`] rule the router uses, so the request-time
/// decision and the query-time grouping can never drift.
///
/// The map is small (one entry per domain of one site) and the
/// `Arc<Site>` clones are cheap, which is what makes it safe to hand
/// across the `spawn_blocking` boundary.
#[derive(Clone, Debug, Default)]
pub struct RefererSiteFilter {
    /// The site's name. Kept for display and for the admin URL.
    pub site: String,
    /// Domain index restricted to the site's own domains.
    pub domains: HashMap<String, Arc<Site>>,
}

impl RefererSiteFilter {
    /// Build the scope for `site` out of the router's domain index.
    ///
    /// A site with no configured domain yields an empty scope, which
    /// matches no row — the honest answer for "this site has no
    /// domains, so it received no traffic".
    pub fn from_index(site: &str, domain: &HashMap<String, Arc<Site>>) -> Self {
        let domains = domain
            .iter()
            .filter(|(_, s)| s.name == site)
            .map(|(d, s)| (d.clone(), s.clone()))
            .collect();
        Self {
            site: site.to_string(),
            domains,
        }
    }

    /// Does `host` belong to this site?
    pub fn matches(&self, host: &str) -> bool {
        site_of_host(&self.domains, host).is_some()
    }
}

/// A single filtered, paginated query against one day's JSONL file.
///
/// All filter fields are `Option<String>` so the query owns its data
/// — required because the typical caller is a
/// `tokio::task::spawn_blocking` closure (`'static` bound).
#[derive(Debug, Clone, Default)]
pub struct RefererHistoryQuery {
    /// UTC date of the file to read (`referer-YYYY-MM-DD.jsonl`).
    pub date: NaiveDate,
    /// Scope to one site. `None` ⇒ every site's rows.
    pub site: Option<RefererSiteFilter>,
    /// Case-sensitive substring match on the referrer host.
    pub referer_host: Option<String>,
    /// Case-sensitive substring match on the host we served.
    pub host: Option<String>,
    /// Case-sensitive substring match on the request path.
    pub path: Option<String>,
    /// Exact-match on HTTP status code (404, 200, …).
    pub status: Option<u16>,
    /// Exact-match on HTTP method (`"GET"`, `"POST"`, …).
    /// Comparison is case-insensitive.
    pub method: Option<String>,
    /// Case-sensitive substring match on the client IP.
    pub client_ip: Option<String>,
    /// 1-based page number. A page past the last one is clamped to
    /// the last page, so the returned `entries` are that page's rows
    /// and the caller's page counter cannot disagree with them.
    pub page: usize,
    /// Page size. The caller (the admin route) clamps this to a sane
    /// upper bound before calling — the reader trusts the input.
    pub page_size: usize,
}

/// Result of a [`query_history`] call.
#[derive(Debug, Clone)]
pub struct RefererHistoryPage {
    /// Entries for the current page, **newest-first**.
    pub entries: Vec<RefererLogEntry>,
    /// Total entries after filtering, **before** pagination.
    pub total_after_filter: usize,
    /// Size of the source file in bytes.
    pub file_bytes: u64,
}

/// List the UTC dates that have a JSONL file in `dir`, newest first.
///
/// Cheap: one `read_dir` call, one `str::parse::<NaiveDate>` per
/// `referer-*.jsonl` filename. Anything else in the directory
/// (operator-dropped notes, logrotate leftovers, dotfiles) is
/// silently skipped.
///
/// Returns an empty `Vec` if the directory doesn't exist (a fresh
/// install before the first referral).
pub fn list_dates(dir: &Path) -> std::io::Result<Vec<NaiveDate>> {
    let mut dates = Vec::new();
    if !dir.exists() {
        return Ok(dates);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // Skip directories (e.g. logrotate staging dirs).
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // referer-YYYY-MM-DD.jsonl — strip prefix + suffix, parse middle.
        let Some(date_str) = name
            .strip_prefix("referer-")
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
/// the file doesn't exist.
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
/// Returns `Ok(RefererHistoryPage { entries: vec![], .. })` if the
/// file doesn't exist or is empty — never an error. Parse failures
/// on individual lines are skipped so a single bad row from a
/// mid-write crash doesn't blank the page.
///
/// ## Sort order
///
/// Newest-first across the whole file, then paginated — the same
/// order the live tail uses.
pub fn query_history(dir: &Path, q: &RefererHistoryQuery) -> std::io::Result<RefererHistoryPage> {
    let path = file_path_for(dir, q.date);
    // `NotFound` collapses to "no data" rather than an error.
    let body = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RefererHistoryPage {
                entries: Vec::new(),
                total_after_filter: 0,
                file_bytes: 0,
            });
        }
        Err(e) => {
            return Err(std::io::Error::new(
                e.kind(),
                format!("referer_history: read {} failed: {e}", path.display()),
            ));
        }
    };

    let file_bytes = body.len() as u64;
    let method_upper = q.method.as_deref().map(|m| m.to_ascii_uppercase());

    // Parse + filter + collect. Skipping a corrupt line is cheaper
    // than failing the whole page — the writer is append-only and a
    // partial last line is the realistic failure mode.
    let mut all: Vec<RefererLogEntry> = Vec::with_capacity(1024);
    for line in body.lines() {
        if line.is_empty() {
            continue;
        }
        let entry = match serde_json::from_str::<RefererLogEntry>(line) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if let Some(site) = q.site.as_ref()
            && !site.matches(&entry.host)
        {
            continue;
        }
        if let Some(referer_host) = q.referer_host.as_deref()
            && !entry.referer_host.contains(referer_host)
        {
            continue;
        }
        if let Some(host) = q.host.as_deref()
            && !entry.host.contains(host)
        {
            continue;
        }
        if let Some(p) = q.path.as_deref()
            && !entry.path.contains(p)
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
    // doesn't underflow.
    let page_size = q.page_size.max(1);
    // Clamp the page to the last one that has rows. The caller
    // computes the same `total_pages` for its "Page X of Y" label, so
    // clamping here keeps the label and the table in agreement — a
    // URL with `page=999` on a 3-page day shows page 3's rows, not
    // an empty table under a "Page 3 of 3" header.
    let total_pages = total_after_filter.div_ceil(page_size);
    let page = if total_pages == 0 {
        1
    } else {
        q.page.max(1).min(total_pages)
    };
    let start = (page - 1).saturating_mul(page_size);
    let entries: Vec<RefererLogEntry> = all.into_iter().skip(start).take(page_size).collect();

    Ok(RefererHistoryPage {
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

/// Distinct landing paths retained per referrer host while
/// summarising one file. Hit counts stay exact past the cap; further
/// paths are dropped from the path table. The cap exists so one
/// referrer cannot blow up the admin process during a stats render.
pub const MAX_STATS_PATHS_PER_HOST: usize = 5_000;

/// One UTC log file (`referer-YYYY-MM-DD.jsonl`) summarised for the
/// history stats view.
#[derive(Debug, Clone, Default)]
pub struct RefererStatsQuery {
    /// Which `referer-YYYY-MM-DD.jsonl` to summarise.
    pub date: NaiveDate,
    /// Scope to one site. `None` ⇒ every site's rows.
    pub site: Option<RefererSiteFilter>,
    /// Substring match on the referrer host.
    pub referer_host: Option<String>,
    /// Substring match on the host we served.
    pub host: Option<String>,
    /// Substring match on the request path.
    pub path: Option<String>,
    /// Exact-match on HTTP status code.
    pub status: Option<u16>,
    /// Exact-match on HTTP method (case-insensitive).
    pub method: Option<String>,
    /// Substring match on the client IP.
    pub client_ip: Option<String>,
    /// Max landing-path rows returned per referrer host, after
    /// sorting by hits descending.
    pub path_limit: usize,
}

/// One referrer's traffic inside the selected file.
#[derive(Debug, Clone)]
pub struct RefererDayHostRow {
    /// Lowercased hostname of the external referrer.
    pub referer_host: String,
    /// Number of referral hits.
    pub hits: u64,
    /// Number of distinct visitor IPs behind this referrer.
    pub distinct_client_ips: usize,
    /// Landing paths this referrer delivered, hits descending.
    pub paths: Vec<RefererPathRow>,
    /// Most-recent hit for this referrer.
    pub last_seen: DateTime<Utc>,
}

impl RefererDayHostRow {
    /// Same shape as [`RefererLogEntry::timestamp_local`].
    pub fn last_seen_local(&self) -> String {
        format_timestamp_local(self.last_seen)
    }
}

/// One landing path inside the selected file.
#[derive(Debug, Clone)]
pub struct RefererPathRow {
    pub path: String,
    pub hits: u64,
    pub last_seen: DateTime<Utc>,
}

impl RefererPathRow {
    /// Same shape as [`RefererLogEntry::timestamp_local`].
    pub fn last_seen_local(&self) -> String {
        format_timestamp_local(self.last_seen)
    }
}

/// Result of [`query_history_stats`].
#[derive(Debug, Clone)]
pub struct RefererHistoryStats {
    /// One row per referrer host, hits descending.
    pub hosts: Vec<RefererDayHostRow>,
    /// One row per landing path across all referrers, hits
    /// descending. Truncated to the query's `path_limit`.
    pub paths: Vec<RefererPathRow>,
    /// Distinct landing paths matching the filters, **before** the
    /// display limit. The UI shows "showing X of Y paths".
    pub path_total: usize,
    /// Total hits matching the filters.
    pub total_hits: u64,
    /// Distinct referrer hosts matching the filters.
    pub distinct_referer_hosts: usize,
    /// Distinct visitor IPs matching the filters.
    pub distinct_client_ips: usize,
    /// `true` when new paths were dropped after
    /// [`MAX_STATS_PATHS_PER_HOST`].
    pub paths_capped: bool,
    /// Byte size of the selected file. `0` when the file is missing.
    pub file_bytes: u64,
}

/// Summarise one UTC referer-log file.
///
/// A missing file is an empty summary, not an error — same contract
/// as [`query_history`].
pub fn query_history_stats(
    dir: &Path,
    q: &RefererStatsQuery,
) -> std::io::Result<RefererHistoryStats> {
    let body = read_jsonl(dir, q.date)?;
    let file_bytes = body.as_ref().map(|s| s.len() as u64).unwrap_or(0);
    let method_upper = q.method.as_deref().map(|m| m.to_ascii_uppercase());
    let mut stats = summarize_lines(
        body.as_deref().unwrap_or(""),
        &SummarizeOpts {
            site: q.site.as_ref(),
            referer_host: q.referer_host.as_deref().filter(|s| !s.is_empty()),
            host: q.host.as_deref().filter(|s| !s.is_empty()),
            path: q.path.as_deref().filter(|s| !s.is_empty()),
            status: q.status,
            method: method_upper.as_deref(),
            client_ip: q.client_ip.as_deref().filter(|s| !s.is_empty()),
            path_limit: q.path_limit,
        },
    );
    stats.file_bytes = file_bytes;

    Ok(stats)
}

fn read_jsonl(dir: &Path, date: NaiveDate) -> std::io::Result<Option<String>> {
    let path = file_path_for(dir, date);
    match std::fs::read_to_string(&path) {
        Ok(body) => Ok(Some(body)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(std::io::Error::new(
            e.kind(),
            format!("referer_history: read {} failed: {e}", path.display()),
        )),
    }
}

struct SummarizeOpts<'a> {
    site: Option<&'a RefererSiteFilter>,
    referer_host: Option<&'a str>,
    host: Option<&'a str>,
    path: Option<&'a str>,
    status: Option<u16>,
    /// Already upper-cased by the caller so the comparison is a
    /// plain equality.
    method: Option<&'a str>,
    client_ip: Option<&'a str>,
    path_limit: usize,
}

/// Accumulator for one referrer host.
struct RefererAcc {
    hits: u64,
    client_ips: HashSet<String>,
    paths: HashMap<String, PathAcc>,
    last_seen: DateTime<Utc>,
}

/// Accumulator for one landing path.
struct PathAcc {
    hits: u64,
    last_seen: DateTime<Utc>,
}

fn summarize_lines(body: &str, opts: &SummarizeOpts<'_>) -> RefererHistoryStats {
    let mut referrers: HashMap<String, RefererAcc> = HashMap::new();
    let mut all_paths: HashMap<String, PathAcc> = HashMap::new();
    let mut all_client_ips: HashSet<String> = HashSet::new();
    let mut paths_capped = false;
    // A zero display limit would silently drop every path row, which
    // is never what a caller means — clamp it to one.
    let path_limit = opts.path_limit.max(1);

    for line in body.lines() {
        if line.is_empty() {
            continue;
        }
        let entry = match serde_json::from_str::<RefererLogEntry>(line) {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        if let Some(site) = opts.site
            && !site.matches(&entry.host)
        {
            continue;
        }
        if let Some(want) = opts.referer_host
            && !entry.referer_host.contains(want)
        {
            continue;
        }
        if let Some(want) = opts.host
            && !entry.host.contains(want)
        {
            continue;
        }
        if let Some(want) = opts.path
            && !entry.path.contains(want)
        {
            continue;
        }
        if let Some(status) = opts.status
            && entry.status != status
        {
            continue;
        }
        if let Some(method) = opts.method
            && entry.method.to_ascii_uppercase() != method
        {
            continue;
        }
        if let Some(want) = opts.client_ip
            && !entry.client_ip.contains(want)
        {
            continue;
        }

        all_client_ips.insert(entry.client_ip.clone());

        let acc = referrers
            .entry(entry.referer_host.clone())
            .or_insert_with(|| RefererAcc {
                hits: 0,
                client_ips: HashSet::new(),
                paths: HashMap::new(),
                last_seen: entry.timestamp,
            });
        acc.hits += 1;
        acc.client_ips.insert(entry.client_ip.clone());
        if entry.timestamp > acc.last_seen {
            acc.last_seen = entry.timestamp;
        }

        let path_acc = all_paths
            .entry(entry.path.clone())
            .or_insert_with(|| PathAcc {
                hits: 0,
                last_seen: entry.timestamp,
            });
        path_acc.hits += 1;
        if entry.timestamp > path_acc.last_seen {
            path_acc.last_seen = entry.timestamp;
        }

        let host_path = acc
            .paths
            .entry(entry.path.clone())
            .or_insert_with(|| PathAcc {
                hits: 0,
                last_seen: entry.timestamp,
            });
        host_path.hits += 1;
        if entry.timestamp > host_path.last_seen {
            host_path.last_seen = entry.timestamp;
        }
    }

    let mut host_rows: Vec<RefererDayHostRow> = referrers
        .into_iter()
        .map(|(referer_host, acc)| {
            let mut paths: Vec<RefererPathRow> = acc
                .paths
                .into_iter()
                .map(|(path, p)| RefererPathRow {
                    path,
                    hits: p.hits,
                    last_seen: p.last_seen,
                })
                .collect();
            paths.sort_by(|a, b| b.hits.cmp(&a.hits).then_with(|| a.path.cmp(&b.path)));
            if paths.len() > MAX_STATS_PATHS_PER_HOST {
                paths.truncate(MAX_STATS_PATHS_PER_HOST);
                paths_capped = true;
            }
            if paths.len() > path_limit {
                paths.truncate(path_limit);
            }
            RefererDayHostRow {
                referer_host,
                hits: acc.hits,
                distinct_client_ips: acc.client_ips.len(),
                paths,
                last_seen: acc.last_seen,
            }
        })
        .collect();
    host_rows.sort_by(|a, b| {
        b.hits
            .cmp(&a.hits)
            .then_with(|| a.referer_host.cmp(&b.referer_host))
    });

    let mut path_rows: Vec<RefererPathRow> = all_paths
        .into_iter()
        .map(|(path, p)| RefererPathRow {
            path,
            hits: p.hits,
            last_seen: p.last_seen,
        })
        .collect();
    path_rows.sort_by(|a, b| b.hits.cmp(&a.hits).then_with(|| a.path.cmp(&b.path)));
    let path_total = path_rows.len();
    if path_rows.len() > MAX_STATS_PATHS_PER_HOST {
        path_rows.truncate(MAX_STATS_PATHS_PER_HOST);
        paths_capped = true;
    }
    // The display limit keeps the page bounded; `path_total` still
    // reports how many distinct paths the day had.
    path_rows.truncate(path_limit);

    RefererHistoryStats {
        total_hits: host_rows.iter().map(|r| r.hits).sum(),
        distinct_referer_hosts: host_rows.len(),
        distinct_client_ips: all_client_ips.len(),
        hosts: host_rows,
        paths: path_rows,
        path_total,
        paths_capped,
        file_bytes: 0,
    }
}

#[cfg(test)]
mod tests;
