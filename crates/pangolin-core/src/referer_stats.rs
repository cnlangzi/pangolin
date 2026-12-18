//! In-memory referral hit counters.
//!
//! Companion to [`RefererStats`](crate::referer_stats::RefererStats):
//! keyed by `(referer_host, host)` — the external referrer and the
//! host of ours it linked to. Cheap enough that [`RefererStats::record`]
//! can be called from the request hot path.
//!
//! ## Storage
//!
//! Single `parking_lot::RwLock<HashMap<…>>`, two levels deep: the
//! outer key is the `host`, the inner key is the `referer_host`.
//! DashMap would also work but the cardinality is small (one row per
//! unique pair) and a plain `RwLock` has lower per-op overhead in the
//! uncontended case — which is the steady state for a low-volume
//! referral stream.
//!
//! The two levels are what makes the hot path allocation-free
//! (issue #335): a row is found with two **borrowed** lookups, so a
//! hit no longer clones the two strings to build a composite key.
//! The cap counts *pairs*, not hosts.
//!
//! ## Why a cap
//!
//! Unlike a bot stream, a referral stream is attacker-shaped: anyone
//! can send a `Referer` header naming a host of their choosing. The
//! map is therefore capped at [`MAX_UNIQUE_PAIRS`]; past the cap the
//! hit counters keep ticking but the new pairs are not stored, and
//! the saturation is visible to the operator via
//! [`RefererStatsSummary::dropped_unique_pairs`].

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::referer_log::RefererLogEntry;
use crate::topn::TopN;

/// Top-N row for the admin UI: one per `(referer_host, host)`.
#[derive(Clone, Debug, Serialize)]
pub struct RefererStatsRow {
    /// Lowercased hostname of the external referrer.
    pub referer_host: String,
    /// The host of ours the referral landed on.
    pub host: String,
    /// Number of referral hits for this pair.
    pub hits: u64,
    /// Most-recent timestamp seen for this pair.
    pub last_seen: DateTime<Utc>,
}

/// Process-lifetime counters returned alongside the per-row top-N.
///
/// The scope is the caller's: `unique_pairs` and `total_hits` count
/// the rows the caller asked for, `dropped_unique_pairs` is
/// process-wide and does not narrow with the scope.
#[derive(Clone, Debug, Default, Serialize)]
pub struct RefererStatsSummary {
    /// Distinct `(referer_host, host)` pairs in scope.
    pub unique_pairs: usize,
    /// Cumulative `hits` across the rows in scope.
    pub total_hits: u64,
    /// Records dropped because the unique-pair map hit
    /// [`MAX_UNIQUE_PAIRS`]. Non-zero ⇒ the operator should pivot to
    /// the JSONL stream (`log.referer.dir/referer-*.jsonl`) for full
    /// per-referrer visibility.
    ///
    /// Process-wide: the counter says "the table is saturated", not
    /// "this scope is missing rows" — the rows it dropped are not
    /// attributed to any host.
    pub dropped_unique_pairs: u64,
}

/// Thread-safe referral stats store.
///
/// Cloned `Arc`'d handles share the same counters; cheap to put on
/// `App` as `Arc<RefererStats>`.
pub struct RefererStats {
    inner: parking_lot::RwLock<RefererStatsInner>,
}

struct RefererStatsInner {
    /// The rows, two levels deep: `host` → `referer_host` → the row.
    ///
    /// The two-level shape is what makes the hot path
    /// allocation-free (issue #335): the row is found with two
    /// borrowed lookups, so a hit copies neither the host nor the
    /// referer host. The flat composite key it replaces had to
    /// clone both strings to be looked up at all.
    rows: HashMap<String, HashMap<Cow<'static, str>, RowData>>,
    /// How many `(referer_host, host)` pairs the table holds — the
    /// sum of the inner maps' lengths.
    ///
    /// The cap counts pairs, not hosts: a table with 50 000 hosts
    /// and one referrer each is as big as a table with one host and
    /// 50 000 referrers. The counter is explicit because the outer
    /// map's length no longer answers the question.
    pairs: usize,
    /// Number of records dropped because the pair map was already at
    /// [`MAX_UNIQUE_PAIRS`]. Pinned here (not just logged) so the
    /// admin UI can surface "stats are saturated; switch to JSONL for
    /// full coverage" rather than silently showing undercounts.
    dropped_unique_cap: u64,
}

/// Hard upper bound on distinct `(referer_host, host)` pairs kept in
/// memory. The per-row footprint is ~120 B (the inner key + RowData)
/// so `MAX_UNIQUE_PAIRS = 50_000` caps memory at ≈ 6 MB. Once the cap
/// is reached, further pairs are dropped — the dropped counter still
/// ticks, so the operator can see the saturation and pivot to the
/// JSONL stream (`jq` aggregation) for full visibility.
pub const MAX_UNIQUE_PAIRS: usize = 50_000;

#[derive(Clone)]
struct RowData {
    hits: u64,
    last_seen: DateTime<Utc>,
}

impl RefererStats {
    /// Build an empty stats store.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: parking_lot::RwLock::new(RefererStatsInner {
                rows: HashMap::new(),
                pairs: 0,
                dropped_unique_cap: 0,
            }),
        })
    }

    /// Record one referral hit. Hot path: takes the write lock for a
    /// single hashmap lookup + insert/update. The lock is held for
    /// sub-microsecond on a small map — well under the 5 µs budget.
    ///
    /// Capacity safeguard: when the row map is already at
    /// [`MAX_UNIQUE_PAIRS`], a *new* pair is dropped —
    /// `dropped_unique_cap` still ticks so operators see the
    /// saturation in the dashboard. Hits on already-known pairs
    /// continue to update normally.
    ///
    /// Lock discipline: the warn-log on cap-saturation runs **after**
    /// releasing the write guard so a slow stderr (file-backed
    /// logger, journald socket, etc.) can't stall every other
    /// `record()` writer or `top_n()` reader.
    pub fn record(&self, entry: &RefererLogEntry) {
        // Cold-path outcome (saturated cap) needs a separate signal
        // because we can't log under the lock.
        let mut should_warn = false;

        {
            let mut g = self.inner.write();
            // The referer host is borrowed, not copied (issue #335):
            // the hot path below looks it up without building a key.
            let referer_host: &str = &entry.referer_host;

            // Hot path: known pair — just bump counters. The borrow
            // of the row map ends with the last use of `row`, so the
            // counters below can take the guard itself.
            if let Some(rows) = g.rows.get_mut(entry.host.as_str())
                && let Some(row) = rows.get_mut(referer_host)
            {
                row.hits += 1;
                row.last_seen = entry.timestamp;
            } else if g.pairs >= MAX_UNIQUE_PAIRS {
                // Cold path, saturated cap.
                g.dropped_unique_cap += 1;
                // Capture the rate-limit trigger under the lock; the
                // actual log fires after the guard drops so a slow
                // stderr doesn't stall concurrent readers.
                if g.dropped_unique_cap % 1000 == 1 {
                    should_warn = true;
                }
            } else {
                // Cold path, new pair.
                g.rows.entry(entry.host.clone()).or_default().insert(
                    Cow::Owned(entry.referer_host.clone()),
                    RowData {
                        hits: 1,
                        last_seen: entry.timestamp,
                    },
                );
                g.pairs += 1;
            }
        }

        if should_warn {
            log::warn!(
                "referer_stats: (referer_host, host) cap {MAX_UNIQUE_PAIRS} \
                 reached; further unique pairs will be counted but not \
                 stored. Use the JSONL stream \
                 (`log.referer.dir/referer-YYYY-MM-DD.jsonl`) for full \
                 visibility."
            );
        }
    }

    /// The best `n` rows by hit count, plus a summary of the rows in
    /// scope.
    ///
    /// `in_scope` decides which rows count: it is called with the
    /// *host* of every row, and a row it rejects is in neither the
    /// result nor the summary. The predicate lives with the caller
    /// because "the selected site's domains" is the admin's notion,
    /// not the counter's.
    ///
    /// One pass over the map: the collector keeps the `n` best rows
    /// while the walk counts the pairs and the hits, so the read lock
    /// is taken once and no more than `n` rows are ever
    /// materialised.
    ///
    /// The order is `hits` descending, then `referer_host` ascending,
    /// then `host` ascending. The last two keys make the order total:
    /// without them two rows with the same hits would be ordered by
    /// the map's iteration order, and the page would shuffle between
    /// two renders.
    pub fn top_n(
        &self,
        n: usize,
        in_scope: impl Fn(&str) -> bool,
    ) -> (Vec<RefererStatsRow>, RefererStatsSummary) {
        let g = self.inner.read();
        let mut top = TopN::new(n);
        let mut unique_pairs = 0usize;
        let mut total_hits = 0u64;
        for (host, rows) in g.rows.iter() {
            // The scope is a property of the host, so a host that is
            // out of scope is skipped as a whole bucket (issue #335).
            if !in_scope(host.as_str()) {
                continue;
            }
            for (referer_host, data) in rows.iter() {
                unique_pairs += 1;
                total_hits += data.hits;
                top.offer(RankedRefererRow {
                    host: host.as_str(),
                    referer_host: referer_host.as_ref(),
                    data,
                });
            }
        }
        let rows = top
            .into_best_first()
            .into_iter()
            .map(|ranked| RefererStatsRow {
                referer_host: ranked.referer_host.to_string(),
                host: ranked.host.to_string(),
                hits: ranked.data.hits,
                last_seen: ranked.data.last_seen,
            })
            .collect();
        let summary = RefererStatsSummary {
            unique_pairs,
            total_hits,
            // Process-wide: the counter says "the table is saturated",
            // not "this scope is missing rows".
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
/// map, the referer host from the inner one (issue #335).
///
/// The `Ord` implementation ranks the better row as the greater one
/// — more hits, then a smaller referrer host, then a smaller host.
/// That is the convention [`TopN`] expects.
struct RankedRefererRow<'a> {
    host: &'a str,
    referer_host: &'a str,
    data: &'a RowData,
}

impl PartialEq for RankedRefererRow<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl PartialOrd for RankedRefererRow<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Eq for RankedRefererRow<'_> {}

impl Ord for RankedRefererRow<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.data
            .hits
            .cmp(&other.data.hits)
            .then_with(|| other.referer_host.cmp(self.referer_host))
            .then_with(|| other.host.cmp(self.host))
    }
}

#[cfg(test)]
mod tests;
