//! In-memory bot hit counters + TopN queries.
//!
//! Designed for the admin UI's `/logs/bots` summary card:
//! "Today, Googlebot hit `/sitemap.xml` 234 times; Baiduspider
//! 187 times; …". Cheap enough that [`record`] can be called from
//! the request hot path.
//!
//! ## Storage
//!
//! Single `parking_lot::RwLock<HashMap<…>>`, two levels deep: the
//! outer key is the `host`, the inner key is the `bot_name`. DashMap
//! would also work but the cardinality is small (one row per unique
//! `(bot, host)` pair) and a plain `RwLock` has lower per-op overhead
//! in the uncontended case — which is the steady state for a
//! low-volume bot stream.
//!
//! The two levels are what makes the hot path allocation-free
//! (issue #335): a row is found with two **borrowed** lookups, so a
//! hit no longer clones the two strings to build a composite key.
//! The cap counts *pairs*, not hosts — see [`BotStatsInner::pairs`].
//!
//! ## Totals
//!
//! Two process-lifetime counters ride alongside the per-(bot, host)
//! map: `total_bot_hits` and `total_records`. The latter counts
//! records dropped into the writer (== entries that the bot
//! detector identified). The ratio `total_records / total_bot_hits`
//! is a useful sanity check ("did all detected bots actually get
//! written?"); if the two diverge the writer is dropping.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;

use crate::bot::BotCategory;
use crate::bot_log::BotLogEntry;
use crate::topn::TopN;

/// Snapshot row for the admin UI: one per `(bot_name, host)`.
///
/// `bot_name` / `bot_vendor` are `Cow<'static, str>` for the same
/// reason as in [`BotLogEntry`](crate::bot_log::BotLogEntry):
/// borrowed from the static bot-rule table on the hot path, owned
/// `String` when re-hydrated from JSONL by the history reader. The
/// `Cow` deref means templates and string comparisons work
/// unchanged.
#[derive(Clone, Debug, Serialize)]
pub struct BotStatsRow {
    pub bot_name: Cow<'static, str>,
    pub bot_vendor: Cow<'static, str>,
    pub bot_category: BotCategory,
    pub host: String,
    pub hits: u64,
    /// Most-recent timestamp seen for this (bot, host) pair. Used
    /// to sort the UI's "recently active" list.
    pub last_seen: chrono::DateTime<chrono::Utc>,
}

/// Process-lifetime counters returned alongside the per-row
/// top-N. Cheap to compute (one pass over the row map, under the
/// same lock that already covers it).
#[derive(Clone, Debug, Default, Serialize)]
pub struct BotStatsSummary {
    /// Distinct `(bot_name, host)` pairs seen since process start.
    pub unique_pairs: usize,
    /// Total bot requests recorded (== enqueued into the writer).
    ///
    /// Process-wide: it counts the records the cap dropped too, so
    /// it is *not* the sum of the table's `hits`.
    pub total_records: u64,
    /// Cumulative `hits` across all rows — `total_records` minus the
    /// records the cap dropped.
    pub total_hits: u64,
    /// Records dropped because the unique-pair map hit
    /// [`MAX_UNIQUE_PAIRS`]. Non-zero ⇒ operators should pivot
    /// to the JSONL stream (`log.bot.dir/bot-*.jsonl`) for full
    /// per-host visibility.
    pub dropped_unique_pairs: u64,
}

/// Thread-safe bot stats store.
///
/// Cloned `Arc`'d handles share the same counters; cheap to put
/// on `App` as `Arc<BotStats>`.
pub struct BotStats {
    inner: parking_lot::RwLock<BotStatsInner>,
}

struct BotStatsInner {
    /// The rows, two levels deep: `host` → `bot_name` → the row.
    ///
    /// The two-level shape is what makes the hot path
    /// allocation-free (issue #335): the row is found with two
    /// borrowed lookups, so a hit copies neither the host nor the
    /// bot name. The flat composite key it replaces had to clone
    /// both strings to be looked up at all.
    rows: HashMap<String, HashMap<Cow<'static, str>, RowData>>,
    /// How many `(bot, host)` pairs the table holds — the sum of the
    /// inner maps' lengths.
    ///
    /// The cap counts pairs, not hosts: a table with 50 000 hosts
    /// and one bot each is as big as a table with one host and
    /// 50 000 bots. The counter is explicit because the outer map's
    /// length no longer answers the question.
    pairs: usize,
    total_records: u64,
    /// Number of records dropped because the `(bot, host)` map was
    /// already at [`MAX_UNIQUE_PAIRS`]. Pinned here (not just
    /// logged) so the admin UI can surface "stats are saturated;
    /// switch to JSONL for full coverage" rather than silently
    /// showing undercounts.
    dropped_unique_cap: u64,
}

/// Hard upper bound on distinct `(bot_name, host)` pairs kept in
/// memory. A bot scanning millions of random subdomains would
/// otherwise OOM the process — the per-row footprint is ~120 B
/// (the inner key + RowData) so `MAX_UNIQUE_PAIRS = 50_000` caps
/// memory at ≈ 6 MB. Once the cap is reached, further `(bot, host)`
/// combinations still increment `total_records` but the row is
/// dropped; operators can pivot to the JSONL stream (`jq`
/// aggregation) for full visibility.
pub const MAX_UNIQUE_PAIRS: usize = 50_000;

#[derive(Clone)]
struct RowData {
    bot_vendor: Cow<'static, str>,
    bot_category: BotCategory,
    hits: u64,
    last_seen: chrono::DateTime<chrono::Utc>,
}

impl BotStats {
    /// Build an empty stats store.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: parking_lot::RwLock::new(BotStatsInner {
                rows: HashMap::new(),
                pairs: 0,
                total_records: 0,
                dropped_unique_cap: 0,
            }),
        })
    }

    /// Record one bot request. Hot-path: takes the write lock for
    /// a single hashmap lookup + insert/update. The lock is held
    /// for sub-microsecond on a small map — well under the 5 µs
    /// budget.
    ///
    /// Capacity safeguard: when the row map is already at
    /// [`MAX_UNIQUE_PAIRS`], a *new* `(bot, host)` pair is
    /// dropped — `total_records` and `dropped_unique_cap` still
    /// tick so operators see the saturation in the dashboard.
    /// Hits on already-known pairs continue to update normally
    /// (the common case where one bot hammers a few hosts).
    ///
    /// Lock discipline: the warn-log on cap-saturation runs
    /// **after** releasing the write guard so a slow stderr
    /// (file-backed logger, journald socket, etc.) can't stall
    /// every other `record()` writer or `top_n()` reader.
    pub fn record(&self, entry: &BotLogEntry) {
        // Cold-path outcome (saturated cap) needs a separate
        // signal because we can't log under the lock.
        let mut should_warn = false;

        {
            let mut g = self.inner.write();
            // The bot name is borrowed, not copied (issue #335): the
            // hot path below looks it up without building a key.
            let bot_name: &str = &entry.bot_name;

            // Hot path: known (bot, host) — just bump counters. The
            // borrow of the row map ends with the last use of `row`,
            // so the counters below can take the guard itself.
            if let Some(rows) = g.rows.get_mut(entry.host.as_str())
                && let Some(row) = rows.get_mut(bot_name)
            {
                row.hits += 1;
                row.last_seen = entry.timestamp;
                g.total_records += 1;
            } else if g.pairs >= MAX_UNIQUE_PAIRS {
                // Cold path, saturated cap.
                g.total_records += 1;
                g.dropped_unique_cap += 1;
                // Capture the rate-limit trigger under the lock;
                // the actual log fires after the guard drops so
                // a slow stderr doesn't stall concurrent readers.
                if g.dropped_unique_cap % 1000 == 1 {
                    should_warn = true;
                }
            } else {
                // Cold path, new pair.
                g.rows.entry(entry.host.clone()).or_default().insert(
                    entry.bot_name.clone(),
                    RowData {
                        bot_vendor: entry.bot_vendor.clone(),
                        bot_category: entry.bot_category,
                        hits: 1,
                        last_seen: entry.timestamp,
                    },
                );
                g.pairs += 1;
                g.total_records += 1;
            }
        }

        if should_warn {
            log::warn!(
                "bot_stats: (bot, host) cap {MAX_UNIQUE_PAIRS} reached; \
                 further unique pairs will be counted but not stored. \
                 Use the JSONL stream (`log.bot.dir/bot-YYYY-MM-DD.jsonl`) \
                 for full visibility."
            );
        }
    }

    /// The best `n` rows by hit count, plus a summary of the whole
    /// table.
    ///
    /// One pass over the map: the collector keeps the `n` best rows
    /// while the walk counts the pairs and the hits, so the read lock
    /// is taken once and no more than `n` rows are ever
    /// materialised. The summary describes the **whole** table — not
    /// the `n` rows that came back.
    ///
    /// The order is `hits` descending, then `host` ascending, then
    /// `bot_name` ascending. The last key is what makes the order
    /// total: without it two rows with the same hits and the same
    /// host would be ordered by the map's iteration order, and the
    /// page would shuffle between two renders.
    pub fn top_n(&self, n: usize) -> (Vec<BotStatsRow>, BotStatsSummary) {
        let g = self.inner.read();
        let mut top = TopN::new(n);
        let mut unique_pairs = 0usize;
        let mut total_hits = 0u64;
        for (host, rows) in g.rows.iter() {
            for (bot_name, data) in rows.iter() {
                unique_pairs += 1;
                total_hits += data.hits;
                top.offer(RankedBotRow {
                    host: host.as_str(),
                    bot_name: bot_name.as_ref(),
                    data,
                });
            }
        }
        let rows = top
            .into_best_first()
            .into_iter()
            .map(|ranked| BotStatsRow {
                bot_name: Cow::Owned(ranked.bot_name.to_string()),
                bot_vendor: ranked.data.bot_vendor.clone(),
                bot_category: ranked.data.bot_category,
                host: ranked.host.to_string(),
                hits: ranked.data.hits,
                last_seen: ranked.data.last_seen,
            })
            .collect();
        let summary = BotStatsSummary {
            unique_pairs,
            total_records: g.total_records,
            total_hits,
            dropped_unique_pairs: g.dropped_unique_cap,
        };
        (rows, summary)
    }
}

/// A borrowed view of one row, ranked for the top-N query.
///
/// The wrapper exists so the query can hand the collector a *borrow*
/// of the map's row instead of a clone of it: the table holds up to
/// [`MAX_UNIQUE_PAIRS`] rows, and cloning every one of them to sort
/// them is exactly the work the top-N query exists to avoid. Only
/// the rows that make it into the result are cloned.
///
/// The two keys are borrowed separately — the host from the outer
/// map, the bot name from the inner one (issue #335).
///
/// The `Ord` implementation ranks the better row as the greater one
/// — more hits, then a smaller host, then a smaller bot name. That
/// is the convention [`TopN`] expects.
struct RankedBotRow<'a> {
    host: &'a str,
    bot_name: &'a str,
    data: &'a RowData,
}

impl PartialEq for RankedBotRow<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl PartialOrd for RankedBotRow<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Eq for RankedBotRow<'_> {}

impl Ord for RankedBotRow<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.data
            .hits
            .cmp(&other.data.hits)
            .then_with(|| other.host.cmp(self.host))
            .then_with(|| other.bot_name.cmp(self.bot_name))
    }
}

#[cfg(test)]
mod tests;
