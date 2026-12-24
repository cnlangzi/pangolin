//! Access log side-channel — the per-day JSONL file of every proxied
//! request (issue #385), and the reader that serves the file back
//! (issue #403).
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
//!
//! ## The reader is a two-pass streaming read
//!
//! The access log records **every** request, so one day of a busy
//! gateway is orders of magnitude larger than one day of crawler
//! traffic. [`query_history`] therefore streams the day file twice
//! and never holds more than one page of entries: the first pass
//! counts the matching rows, the second one takes the page. The file
//! is never read into memory as a whole.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};

use crate::events::AccessLogEntry;
use crate::jsonl::JsonlWriter;
use crate::site_scope::SiteScope;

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

/// Compute the JSONL file path for `today`. Pure function.
///
/// The channel's path-name API: the file the writer appends to for
/// that UTC day. The writer itself resolves its path through
/// [`JsonlWriter`].
pub fn file_path_for(dir: &Path, today: NaiveDate) -> PathBuf {
    crate::jsonl::file_path_for(dir, "access", today)
}

// ── Display helpers ────────────────────────────────────────────────
//
// The live page formats the rows in the browser (the `formatTime()`,
// `statusClass()` and `formatDuration()` helpers in
// `pages/logs.html`). The history pages are server-rendered, so the
// same three formatters live on the entry — the two views must show
// the same instant, the same status colour and the same duration, or
// an operator comparing them sees a difference that is not there.

impl AccessLogEntry {
    /// Render the timestamp in the gateway's local timezone, e.g.
    /// `"2026-09-20 12:34:56.789"`. Same shape as the JS
    /// `formatTime()` used by the live-tail page, so the two views
    /// read the same.
    ///
    /// Stored as UTC (the JSONL wire format is UTC ISO-8601); the
    /// conversion to local happens here. The server-rendered pages
    /// therefore show the *gateway's* local time, while the live
    /// tail — which renders in the browser — shows the *operator's*
    /// local time. The two agree only when both are in the same
    /// zone; the day the row belongs to is the UTC day either way,
    /// and the pages label it as such.
    pub fn timestamp_local(&self) -> String {
        format_timestamp_local(self.timestamp)
    }

    /// Tailwind class token for the status code colour. Mirrors the
    /// live-tail page's `statusClass()` so a 404 row looks the same
    /// in both views.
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
    /// `"<seconds> s"` otherwise. Matches the live-tail page's
    /// `formatDuration()` output.
    pub fn duration_ms_human(&self) -> String {
        let n = self.duration_ms;
        if n < 1000 {
            format!("{n} ms")
        } else {
            format!("{:.2} s", n as f64 / 1000.0)
        }
    }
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

// ── History reader (issue #403) ─────────────────────────────────────
//
// Read-only side of the access log: enumerate the
// `access-YYYY-MM-DD.jsonl` files in `log.access_log_dir`, and serve
// filtered + paginated queries against a single day's file. Powers the
// `/logs/access/history` and `/logs/access/stats` admin pages.
//
// Design constraints:
//   - No new dependencies. `serde_json` / `chrono` / `std::fs`
//     already in the tree.
//   - All blocking work uses `tokio::task::spawn_blocking` (see the
//     route handlers) so the read path doesn't stall the runtime.
//   - Read-only — no interaction with `AccessLogWriter`. The writer
//     is append-only and `O_RDONLY` reads don't conflict with that.
//   - **Bounded memory**: the access log records every request, so a
//     busy day's file is orders of magnitude larger than a crawler's
//     day's. The detail reader streams the file twice and keeps one
//     page; the stats reader's tables are bounded by the caps below.

/// Maximum number of host rows the stats rollup keeps.
///
/// A day with more distinct hosts than this loses the extra hosts from
/// the summary table — the flag `hosts_capped` says so, and the hit
/// counts of the rows that *are* shown stay exact.
pub const MAX_STATS_HOSTS: usize = 1_000;

/// Maximum number of path rows the stats rollup keeps per host.
///
/// A host with more distinct paths than this loses the extra paths
/// from its path list — the flag `paths_capped` says so, and the
/// host's own hit count stays exact.
pub const MAX_STATS_PATHS_PER_HOST: usize = 5_000;

/// Maximum number of distinct client IPs counted per host.
///
/// A host with more distinct visitors than this stops counting them —
/// the flag `clients_capped` says so, and the hit counts stay exact.
pub const MAX_STATS_CLIENT_IPS_PER_HOST: usize = 20_000;

/// Maximum number of distinct client IPs counted across the day.
///
/// The global visitor count stops here — the flag `clients_capped`
/// says so, and the hit counts stay exact.
pub const MAX_STATS_CLIENT_IPS: usize = 100_000;

/// Maximum number of distinct client IPs counted per path.
///
/// The per-path visitor count is the smallest of the three IP caps: a
/// path is reached by fewer visitors than the host that serves it, so
/// a smaller cap buys the same bound for less memory.
pub const MAX_STATS_CLIENT_IPS_PER_PATH: usize = 2_000;

/// Maximum number of distinct paths the day-wide path table keeps.
///
/// A row's path is client-controlled — a scanner that sprays random
/// URLs creates a new distinct path per request — so this table is
/// capped **while** the day is read, not after the sort. Past the cap
/// the extra paths are dropped from the table; the flag
/// [`AccessHistoryStats::paths_capped`] says so, the day-wide hit
/// total stays exact, and the hit counts of the rows that *are* shown
/// stay exact.
pub const MAX_STATS_PATHS_TOTAL: usize = 50_000;

/// Maximum number of distinct host names the rollup counts.
///
/// The host *table* keeps [`MAX_STATS_HOSTS`] rows, but the "distinct
/// hosts" summary counts every distinct host name the day had, up to
/// this ceiling. Past it the count stops and the flag
/// [`AccessHistoryStats::hosts_capped`] says so.
pub const MAX_STATS_DISTINCT_HOSTS: usize = 10_000;

/// A filtered, paginated query against one day's access-log file.
///
/// All filter fields are `Option<String>` so the query owns its
/// data — required because the typical caller is a
/// `tokio::task::spawn_blocking` closure (`'static` bound).
#[derive(Debug, Clone, Default)]
pub struct AccessHistoryQuery {
    /// UTC date of the file to read (`access-YYYY-MM-DD.jsonl`).
    pub date: NaiveDate,
    /// Scope to one site. `None` ⇒ every site's rows.
    pub site: Option<SiteScope>,
    /// Case-sensitive substring match on the host, equality when
    /// `exact` is set.
    pub host: Option<String>,
    /// Case-sensitive substring match on the request path, equality
    /// when `exact` is set.
    pub path: Option<String>,
    /// Exact-match on the HTTP status code (404, 200, …).
    pub status: Option<u16>,
    /// Exact-match on the HTTP method (`"GET"`, `"POST"`, …).
    /// Comparison is case-insensitive.
    pub method: Option<String>,
    /// Case-sensitive substring match on the client IP.
    pub client_ip: Option<String>,
    /// Case-insensitive substring match on the user agent.
    pub user_agent: Option<String>,
    /// When `true`, `host` and `path` must equal the entry's
    /// value instead of being substrings of it. The stats page sets
    /// this on its drill-down links: its rows are exact host+path
    /// groups, so a substring match would also list `/xyz` under
    /// `/x`, and the rows would not add up to the number the
    /// operator just clicked.
    pub exact: bool,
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
pub struct AccessHistoryPage {
    /// Entries for the current page, **newest-first**. Empty if the
    /// file had no matches.
    pub entries: Vec<AccessLogEntry>,
    /// Total entries after filtering, **before** pagination. The UI
    /// uses this for "Showing 1-50 of N".
    pub total_after_filter: usize,
    /// Size of the source file in bytes.
    pub file_bytes: u64,
}

/// The compiled filter the detail reader, the stats reader and both
/// passes of the detail reader share.
///
/// One predicate, one set of semantics: the history page and the
/// stats page can never count different rows for the same query.
struct AccessFilter<'a> {
    site: Option<&'a SiteScope>,
    host: Option<&'a str>,
    path: Option<&'a str>,
    status: Option<u16>,
    method: Option<&'a str>,
    client_ip: Option<&'a str>,
    user_agent: Option<&'a str>,
    exact: bool,
}

impl<'a> AccessFilter<'a> {
    /// Build the filter of a detail query.
    ///
    /// An empty string is "no filter" — a caller that hands over an
    /// empty text box must not narrow the result to the rows whose
    /// field is empty.
    fn from_history(q: &'a AccessHistoryQuery) -> Self {
        Self {
            site: q.site.as_ref(),
            host: q.host.as_deref().filter(|s| !s.is_empty()),
            path: q.path.as_deref().filter(|s| !s.is_empty()),
            status: q.status,
            method: q.method.as_deref().filter(|s| !s.is_empty()),
            client_ip: q.client_ip.as_deref().filter(|s| !s.is_empty()),
            user_agent: q.user_agent.as_deref().filter(|s| !s.is_empty()),
            exact: q.exact,
        }
    }

    /// Build the filter of a rollup query.
    ///
    /// The rollup honours the same exact mode as the detail reader: a
    /// history page that matched by equality must cross over to a
    /// rollup of the same rows, not a wider substring rollup.
    fn from_stats(q: &'a AccessStatsQuery) -> Self {
        Self {
            site: q.site.as_ref(),
            host: q.host.as_deref().filter(|s| !s.is_empty()),
            path: q.path.as_deref().filter(|s| !s.is_empty()),
            status: q.status,
            method: q.method.as_deref().filter(|s| !s.is_empty()),
            client_ip: q.client_ip.as_deref().filter(|s| !s.is_empty()),
            user_agent: q.user_agent.as_deref().filter(|s| !s.is_empty()),
            exact: q.exact,
        }
    }

    /// Does `entry` pass the filter?
    fn matches(&self, entry: &AccessLogEntry) -> bool {
        if let Some(scope) = self.site
            && !scope.matches(&entry.host)
        {
            return false;
        }
        if let Some(host) = self.host
            && !text_matches(&entry.host, host, self.exact)
        {
            return false;
        }
        if let Some(path) = self.path
            && !text_matches(&entry.path, path, self.exact)
        {
            return false;
        }
        if let Some(status) = self.status
            && entry.status != status
        {
            return false;
        }
        if let Some(method) = self.method
            && !entry.method.eq_ignore_ascii_case(method)
        {
            return false;
        }
        if let Some(ip) = self.client_ip
            && !entry.client_ip.contains(ip)
        {
            return false;
        }
        if let Some(ua) = self.user_agent
            && !entry
                .user_agent
                .as_deref()
                .is_some_and(|value| contains_ignore_ascii_case(value, ua))
        {
            return false;
        }
        true
    }
}

/// Substring match for the free-text filters, or equality when the
/// caller asked for exact rows (see [`AccessHistoryQuery::exact`]).
fn text_matches(value: &str, want: &str, exact: bool) -> bool {
    if exact {
        value == want
    } else {
        value.contains(want)
    }
}

/// Case-insensitive ASCII substring match that does not allocate.
///
/// The user agent is the one haystack that is long and free-form, so
/// lower-casing it per row would allocate once per row — a million
/// allocations on a million-row day file. The scan compares the bytes
/// instead.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let hay = haystack.as_bytes();
    let ned = needle.as_bytes();
    if ned.is_empty() {
        return true;
    }
    if ned.len() > hay.len() {
        return false;
    }
    hay.windows(ned.len())
        .any(|window| window.eq_ignore_ascii_case(ned))
}

/// List the UTC dates that have a JSONL file in `dir`, newest first.
///
/// Cheap: one `read_dir` call, one `str::parse::<NaiveDate>` per
/// `access-*.jsonl` filename. The writer's name format
/// (`access-YYYY-MM-DD.jsonl`) is the only recognised prefix —
/// anything else (operator-dropped notes, logrotate leftovers,
/// dotfiles) is silently skipped.
///
/// Returns an empty `Vec` if the directory doesn't exist (a fresh
/// install before the first request).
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
        // access-YYYY-MM-DD.jsonl — strip prefix + suffix, parse middle.
        let Some(date_str) = name
            .strip_prefix("access-")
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
/// the file doesn't exist (the date list still surfaces the entry —
/// a deleted-after-listing file isn't worth a warning).
pub fn file_size_for(dir: &Path, date: NaiveDate) -> std::io::Result<u64> {
    let path = file_path_for(dir, date);
    match std::fs::metadata(&path) {
        Ok(m) => Ok(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

/// Read the day's JSONL file line by line, handing every parsable
/// row to `visit`.
///
/// The file is **streamed**: `read_until` fills one reusable buffer,
/// so the reader's memory is O(1) plus the longest line. A line that
/// is not valid UTF-8, not valid JSON or empty is skipped — the
/// writer is append-only and a half-written last line is the
/// realistic failure mode (the process was killed between the write
/// and the fdatasync).
///
/// A missing file is not an error: the day simply has no rows.
fn for_each_line<F>(path: &Path, mut visit: F) -> std::io::Result<()>
where
    F: FnMut(&AccessLogEntry),
{
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(read_error(path, e)),
    };
    let mut reader = BufReader::new(file);
    let mut raw: Vec<u8> = Vec::new();
    loop {
        raw.clear();
        let read = reader.read_until(b'\n', &mut raw)?;
        if read == 0 {
            break;
        }
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        let line = text.trim_end_matches(['\n', '\r']);
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<AccessLogEntry>(line) else {
            continue;
        };
        visit(&entry);
    }
    Ok(())
}

/// The error the reader reports when the file itself cannot be read.
fn read_error(path: &Path, err: std::io::Error) -> std::io::Error {
    std::io::Error::new(
        err.kind(),
        format!("access_history: read {} failed: {err}", path.display()),
    )
}

/// Read the day's JSONL file, apply the filters, paginate, return.
///
/// Returns `Ok(AccessHistoryPage { entries: vec![], .. })` if the
/// file doesn't exist or is empty — never an error. Parse failures on
/// individual lines are skipped so a single bad row from a mid-write
/// crash doesn't blank the page.
///
/// ## Two passes
///
/// The access log records every request, so a busy day's file is
/// orders of magnitude larger than a crawler's day's. The reader
/// therefore streams the file twice and never holds more than one
/// page of entries:
///
/// 1. **Count** — stream the file, apply the filter, count the
///    matches. Memory: O(1) plus one line.
/// 2. `total_pages = total.div_ceil(page_size)`; `page = clamp(page,
///    1, total_pages)`; `skip = total - page * page_size`.
/// 3. **Take** — stream the file again, skip the first `skip`
///    matching rows, take the next `page_size` matching rows.
/// 4. Sort the page by timestamp descending.
///
/// The file is written in append order, which is chronological to
/// within the concurrency of in-flight requests, so pagination treats
/// file order as chronological and the page is sorted by timestamp
/// descending. A row whose timestamp is out of file order — two
/// requests finishing concurrently — can therefore land one row off a
/// page boundary. That is the price of not sorting the whole file.
pub fn query_history(dir: &Path, q: &AccessHistoryQuery) -> std::io::Result<AccessHistoryPage> {
    let path = file_path_for(dir, q.date);
    let file_bytes = file_size_for(dir, q.date)?;
    let page_size = q.page_size.max(1);
    let filter = AccessFilter::from_history(q);

    // Pass 1 — count the matching rows.
    let mut total_after_filter = 0usize;
    for_each_line(&path, |entry| {
        if filter.matches(entry) {
            total_after_filter += 1;
        }
    })?;

    // Clamp the page to the last one that has rows, so the caller's
    // "Page X of Y" label and the rows it shows agree.
    let total_pages = total_after_filter.div_ceil(page_size);
    let page = if total_pages == 0 {
        1
    } else {
        q.page.max(1).min(total_pages)
    };
    // The page is taken from the **end** of the file: the file is
    // chronological and the page shows the newest rows. The last page
    // holds the remainder, so its row count is clamped too.
    let skip = total_after_filter.saturating_sub(page.saturating_mul(page_size));
    let take =
        page_size.min(total_after_filter.saturating_sub((page - 1).saturating_mul(page_size)));

    // Pass 2 — take the page.
    let mut entries: Vec<AccessLogEntry> = Vec::with_capacity(take.min(1024));
    let mut skipped = 0usize;
    for_each_line(&path, |entry| {
        if !filter.matches(entry) {
            return;
        }
        if skipped < skip {
            skipped += 1;
            return;
        }
        if entries.len() < take {
            entries.push(entry.clone());
        }
    })?;

    // Newest first — stable on equal timestamps, so the pagination
    // is deterministic when many rows share a millisecond.
    entries.sort_by_key(|e| std::cmp::Reverse(e.timestamp));

    Ok(AccessHistoryPage {
        entries,
        total_after_filter,
        file_bytes,
    })
}

/// A filtered query against one day's access-log file, rolled up.
#[derive(Debug, Clone, Default)]
pub struct AccessStatsQuery {
    /// Which `access-YYYY-MM-DD.jsonl` to summarise.
    pub date: NaiveDate,
    /// Scope to one site. `None` ⇒ every site's rows.
    pub site: Option<SiteScope>,
    /// Case-sensitive substring match on the host.
    pub host: Option<String>,
    /// Case-sensitive substring match on the request path.
    pub path: Option<String>,
    /// Exact-match on the HTTP status code.
    pub status: Option<u16>,
    /// Exact-match on the HTTP method (case-insensitive).
    pub method: Option<String>,
    /// Case-sensitive substring match on the client IP.
    pub client_ip: Option<String>,
    /// Case-insensitive substring match on the user agent.
    pub user_agent: Option<String>,
    /// Match `host` and `path` by equality instead of by substring.
    /// The stats page's rows are groups, but the *filter* the
    /// operator set must mean the same thing on both pages.
    pub exact: bool,
    /// Max path rows returned in the day-wide path table, after
    /// sorting by hits descending.
    pub path_limit: usize,
}

/// The status-code families a day counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccessStatusCounts {
    pub s2xx: u64,
    pub s3xx: u64,
    pub s4xx: u64,
    pub s5xx: u64,
}

impl AccessStatusCounts {
    /// Count one status code into its family. A code outside the
    /// 2xx-5xx range belongs to no family and is not counted.
    fn add(&mut self, status: u16) {
        match status {
            200..=299 => self.s2xx += 1,
            300..=399 => self.s3xx += 1,
            400..=499 => self.s4xx += 1,
            500..=599 => self.s5xx += 1,
            _ => {}
        }
    }
}

/// One host's traffic inside the selected day.
#[derive(Debug, Clone)]
pub struct AccessDayHostRow {
    /// The host the request targeted.
    pub host: String,
    /// Number of requests for this host.
    pub hits: u64,
    /// Number of distinct visitor IPs behind this host.
    pub distinct_client_ips: usize,
    /// The paths this host served, hits descending. Capped at
    /// [`MAX_STATS_PATHS_PER_HOST`].
    pub paths: Vec<AccessPathRow>,
    /// The status-code families of this host's rows.
    pub status_counts: AccessStatusCounts,
    /// Most-recent request for this host.
    pub last_seen: DateTime<Utc>,
    /// The status of the most-recent request.
    pub last_status: u16,
}

impl AccessDayHostRow {
    /// Same shape as [`AccessLogEntry::timestamp_local`].
    pub fn last_seen_local(&self) -> String {
        format_timestamp_local(self.last_seen)
    }
}

/// One path inside the selected day.
#[derive(Debug, Clone)]
pub struct AccessPathRow {
    pub path: String,
    /// Number of requests for this path.
    pub hits: u64,
    /// Number of distinct visitor IPs behind this path.
    pub distinct_client_ips: usize,
    /// The status-code families of this path's rows.
    pub status_counts: AccessStatusCounts,
    /// Most-recent request for this path.
    pub last_seen: DateTime<Utc>,
    /// The status of the most-recent request.
    pub last_status: u16,
}

impl AccessPathRow {
    /// Same shape as [`AccessLogEntry::timestamp_local`].
    pub fn last_seen_local(&self) -> String {
        format_timestamp_local(self.last_seen)
    }
}

/// Result of [`query_history_stats`].
#[derive(Debug, Clone, Default)]
pub struct AccessHistoryStats {
    /// One row per host, hits descending. Capped at
    /// [`MAX_STATS_HOSTS`].
    pub hosts: Vec<AccessDayHostRow>,
    /// One row per path across all hosts, hits descending. Truncated
    /// to the query's `path_limit`.
    pub paths: Vec<AccessPathRow>,
    /// Distinct paths matching the filters, **before** the display
    /// limit. The UI shows "showing X of Y paths". Capped at
    /// [`MAX_STATS_PATHS_TOTAL`].
    pub path_total: usize,
    /// Total requests matching the filters.
    pub total_hits: u64,
    /// Distinct hosts matching the filters. Counted independently of
    /// the host table, so it stays exact past [`MAX_STATS_HOSTS`]
    /// until [`MAX_STATS_DISTINCT_HOSTS`] is reached.
    pub distinct_hosts: usize,
    /// Distinct visitor IPs matching the filters. Capped at
    /// [`MAX_STATS_CLIENT_IPS`].
    pub distinct_client_ips: usize,
    /// `true` when new paths were dropped past a cap.
    pub paths_capped: bool,
    /// `true` when a client-IP count stopped at its cap.
    pub clients_capped: bool,
    /// `true` when new hosts were dropped past [`MAX_STATS_HOSTS`],
    /// or when the distinct-host count stopped at
    /// [`MAX_STATS_DISTINCT_HOSTS`].
    pub hosts_capped: bool,
    /// Byte size of the selected file. `0` when the file is missing.
    pub file_bytes: u64,
}

/// Accumulator for one host.
struct HostAcc {
    hits: u64,
    client_ips: HashSet<String>,
    status_counts: AccessStatusCounts,
    last_seen: DateTime<Utc>,
    last_status: u16,
    paths: HashMap<String, PathAcc>,
}

/// Accumulator for one path.
struct PathAcc {
    hits: u64,
    client_ips: HashSet<String>,
    status_counts: AccessStatusCounts,
    last_seen: DateTime<Utc>,
    last_status: u16,
}

impl PathAcc {
    /// A fresh accumulator for the row that created it.
    ///
    /// The accumulator starts empty: the caller notes the creating
    /// row, so a path is counted exactly once.
    fn new(entry: &AccessLogEntry) -> Self {
        Self {
            hits: 0,
            client_ips: HashSet::new(),
            status_counts: AccessStatusCounts::default(),
            last_seen: entry.timestamp,
            last_status: entry.status,
        }
    }

    /// Count one request into the accumulator.
    fn note(&mut self, entry: &AccessLogEntry, clients_capped: &mut bool) {
        self.hits += 1;
        self.status_counts.add(entry.status);
        if entry.timestamp >= self.last_seen {
            self.last_seen = entry.timestamp;
            self.last_status = entry.status;
        }
        // The visitor set is checked before the insert so a repeated
        // visitor costs no allocation.
        if !self.client_ips.contains(&entry.client_ip) {
            if self.client_ips.len() < MAX_STATS_CLIENT_IPS_PER_PATH {
                self.client_ips.insert(entry.client_ip.clone());
            } else {
                *clients_capped = true;
            }
        }
    }
}

impl HostAcc {
    /// A fresh accumulator for the row that created it.
    fn new(entry: &AccessLogEntry) -> Self {
        Self {
            hits: 0,
            client_ips: HashSet::new(),
            status_counts: AccessStatusCounts::default(),
            last_seen: entry.timestamp,
            last_status: entry.status,
            paths: HashMap::new(),
        }
    }

    /// Count one request into the accumulator.
    fn note(&mut self, entry: &AccessLogEntry, paths_capped: &mut bool, clients_capped: &mut bool) {
        self.hits += 1;
        self.status_counts.add(entry.status);
        if entry.timestamp >= self.last_seen {
            self.last_seen = entry.timestamp;
            self.last_status = entry.status;
        }
        if !self.client_ips.contains(&entry.client_ip) {
            if self.client_ips.len() < MAX_STATS_CLIENT_IPS_PER_HOST {
                self.client_ips.insert(entry.client_ip.clone());
            } else {
                *clients_capped = true;
            }
        }
        // The per-host path list is capped **while** the day is read:
        // hosts × paths is the term that can explode on a busy gateway.
        if let Some(path) = self.paths.get_mut(&entry.path) {
            path.note(entry, clients_capped);
            return;
        }
        if self.paths.len() >= MAX_STATS_PATHS_PER_HOST {
            *paths_capped = true;
            return;
        }
        let mut path = PathAcc::new(entry);
        path.note(entry, clients_capped);
        self.paths.insert(entry.path.clone(), path);
    }
}

/// Summarise one UTC access-log file.
///
/// The day is streamed once and folded into the per-host, per-path and
/// per-visitor accumulators. Hit counts stay exact past every cap;
/// what a cap drops is reported through `paths_capped`,
/// `clients_capped` and `hosts_capped`, so the page can say so
/// instead of silently truncating.
///
/// A missing file is an empty summary, not an error — same contract
/// as [`query_history`].
pub fn query_history_stats(
    dir: &Path,
    q: &AccessStatsQuery,
) -> std::io::Result<AccessHistoryStats> {
    let path = file_path_for(dir, q.date);
    let file_bytes = file_size_for(dir, q.date)?;
    let filter = AccessFilter::from_stats(q);

    let mut hosts: HashMap<String, HostAcc> = HashMap::new();
    let mut distinct_hosts: HashSet<String> = HashSet::new();
    let mut all_paths: HashMap<String, PathAcc> = HashMap::new();
    let mut all_client_ips: HashSet<String> = HashSet::new();
    let mut total_hits = 0u64;
    let mut paths_capped = false;
    let mut clients_capped = false;
    let mut hosts_capped = false;

    for_each_line(&path, |entry| {
        if !filter.matches(entry) {
            return;
        }
        total_hits += 1;

        // The distinct-host counter is independent of the host table:
        // the table keeps the first `MAX_STATS_HOSTS` hosts, but the
        // summary card reports how many distinct hosts the day had.
        if !distinct_hosts.contains(&entry.host) {
            if distinct_hosts.len() < MAX_STATS_DISTINCT_HOSTS {
                distinct_hosts.insert(entry.host.clone());
            } else {
                hosts_capped = true;
            }
        }

        // The global visitor set.
        if !all_client_ips.contains(&entry.client_ip) {
            if all_client_ips.len() < MAX_STATS_CLIENT_IPS {
                all_client_ips.insert(entry.client_ip.clone());
            } else {
                clients_capped = true;
            }
        }

        // The day-wide path accumulator. The cap is enforced *while*
        // the day is read: a scanner spraying random URLs would
        // otherwise leave one accumulator per distinct path, and the
        // table would grow with the file instead of with the caps.
        if let Some(path_acc) = all_paths.get_mut(&entry.path) {
            path_acc.note(entry, &mut clients_capped);
        } else if all_paths.len() < MAX_STATS_PATHS_TOTAL {
            let mut path_acc = PathAcc::new(entry);
            path_acc.note(entry, &mut clients_capped);
            all_paths.insert(entry.path.clone(), path_acc);
        } else {
            paths_capped = true;
        }

        // The host accumulator. A host past the cap is dropped from
        // the table, but its rows still count towards the day.
        let host_count = hosts.len();
        if host_count >= MAX_STATS_HOSTS && !hosts.contains_key(&entry.host) {
            hosts_capped = true;
            return;
        }
        if let Some(host_acc) = hosts.get_mut(&entry.host) {
            host_acc.note(entry, &mut paths_capped, &mut clients_capped);
        } else {
            let mut host_acc = HostAcc::new(entry);
            host_acc.note(entry, &mut paths_capped, &mut clients_capped);
            hosts.insert(entry.host.clone(), host_acc);
        }
    })?;

    let mut host_rows: Vec<AccessDayHostRow> = hosts
        .into_iter()
        .map(|(host, acc)| {
            let mut paths: Vec<AccessPathRow> = acc
                .paths
                .into_iter()
                .map(|(path, p)| AccessPathRow {
                    path,
                    hits: p.hits,
                    distinct_client_ips: p.client_ips.len(),
                    status_counts: p.status_counts,
                    last_seen: p.last_seen,
                    last_status: p.last_status,
                })
                .collect();
            paths.sort_by(|a, b| b.hits.cmp(&a.hits).then_with(|| a.path.cmp(&b.path)));
            AccessDayHostRow {
                host,
                hits: acc.hits,
                distinct_client_ips: acc.client_ips.len(),
                paths,
                status_counts: acc.status_counts,
                last_seen: acc.last_seen,
                last_status: acc.last_status,
            }
        })
        .collect();
    host_rows.sort_by(|a, b| b.hits.cmp(&a.hits).then_with(|| a.host.cmp(&b.host)));

    let mut path_rows: Vec<AccessPathRow> = all_paths
        .into_iter()
        .map(|(path, p)| AccessPathRow {
            path,
            hits: p.hits,
            distinct_client_ips: p.client_ips.len(),
            status_counts: p.status_counts,
            last_seen: p.last_seen,
            last_status: p.last_status,
        })
        .collect();
    path_rows.sort_by(|a, b| b.hits.cmp(&a.hits).then_with(|| a.path.cmp(&b.path)));
    let path_total = path_rows.len();
    if path_rows.len() > MAX_STATS_PATHS_PER_HOST {
        path_rows.truncate(MAX_STATS_PATHS_PER_HOST);
        paths_capped = true;
    }
    // The display limit keeps the page bounded; `path_total` still
    // reports how many distinct paths were tracked (itself capped at
    // `MAX_STATS_PATHS_TOTAL`).
    path_rows.truncate(q.path_limit.max(1));

    Ok(AccessHistoryStats {
        distinct_hosts: distinct_hosts.len(),
        hosts: host_rows,
        paths: path_rows,
        path_total,
        total_hits,
        distinct_client_ips: all_client_ips.len(),
        paths_capped,
        clients_capped,
        hosts_capped,
        file_bytes,
    })
}

#[cfg(test)]
mod tests;
