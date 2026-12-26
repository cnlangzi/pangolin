//! The catalog of the cached objects (issue #418).
//!
//! The two tiers keep their own index, keyed by digest. The catalog
//! **merges** them: one row per cached object, with the tiers marked
//! and the two tiers' hit counts summed. The operator thinks in
//! objects ("this URL"), not in tiers.
//!
//! The catalog is a **snapshot**. It is read without blocking the
//! data path: the scan holds the tiers' read lock only, no disk I/O
//! runs while a tier lock is held, and no entry's string is copied
//! while the lock is held — the label is behind a shared pointer, so
//! the snapshot clones the pointer and the text is copied only when
//! the page is built.

use std::collections::HashMap;
use std::sync::Arc;

use pangolin_core::cache::{
    CACHE_ENTRY_PAGE_SIZE, CacheEntry, CacheEntryLabel, CacheEntryPage, CacheEntryQuery,
    CacheEntrySort, CacheTier,
};

/// One object, as one tier sees it.
///
/// The label is behind a shared pointer: the tier's snapshot clones
/// the pointer, and the text is copied only when the page is built —
/// long after the tier's lock is gone.
#[derive(Debug, Clone)]
pub(crate) struct TierEntry {
    /// The digest the object is stored under.
    pub digest: u128,
    /// The object's address.
    pub label: Arc<CacheEntryLabel>,
    /// The bytes the object occupies in this tier.
    pub size: u64,
    /// When the object was created, in unix seconds.
    pub created: u64,
    /// When the object stays fresh until, in unix seconds.
    pub fresh_until: u64,
    /// When the object was last used, in unix seconds.
    pub last_used: u64,
    /// How often the object was served from this tier.
    pub hits: u64,
    /// Whether the object occupies its path's primary slot.
    pub is_primary: bool,
}

/// The page the catalog answers.
///
/// The two tiers' snapshots are merged by digest, filtered, sorted and
/// paged. The totals describe the **whole** filtered set: the
/// operator needs to know how much the filter matched and how many
/// bytes it holds, not only how much the page holds.
pub(crate) fn page(
    memory: Vec<TierEntry>,
    disk: Vec<TierEntry>,
    query: &CacheEntryQuery,
) -> CacheEntryPage {
    let mut rows: HashMap<u128, CacheEntry> = HashMap::new();
    for entry in memory {
        rows.insert(
            entry.digest,
            CacheEntry {
                digest: digest_hex(entry.digest),
                label: entry.label.as_ref().clone(),
                in_memory: true,
                on_disk: false,
                is_primary: entry.is_primary,
                size: entry.size,
                created: entry.created,
                fresh_until: entry.fresh_until,
                last_used: entry.last_used,
                hits: entry.hits,
            },
        );
    }
    for entry in disk {
        match rows.get_mut(&entry.digest) {
            Some(row) => {
                // The object sits in both tiers: one row, both tiers
                // marked, the sizes and the hit counts summed.
                row.on_disk = true;
                row.size += entry.size;
                row.hits += entry.hits;
                row.is_primary = row.is_primary || entry.is_primary;
                // The memory tier holds the copy the cache serves, so
                // its freshness wins; the last-use stamp is the newer
                // of the two.
                if entry.created > row.created {
                    row.created = entry.created;
                    row.fresh_until = entry.fresh_until;
                }
                row.last_used = row.last_used.max(entry.last_used);
            }
            None => {
                rows.insert(
                    entry.digest,
                    CacheEntry {
                        digest: digest_hex(entry.digest),
                        label: entry.label.as_ref().clone(),
                        in_memory: false,
                        on_disk: true,
                        is_primary: entry.is_primary,
                        size: entry.size,
                        created: entry.created,
                        fresh_until: entry.fresh_until,
                        last_used: entry.last_used,
                        hits: entry.hits,
                    },
                );
            }
        }
    }

    let mut matching: Vec<CacheEntry> = rows
        .into_values()
        .filter(|row| matches(row, query))
        .collect();
    sort(&mut matching, query.sort);

    let total = matching.len();
    let total_bytes: u64 = matching.iter().map(|row| row.size).sum();
    let page_count = total.div_ceil(CACHE_ENTRY_PAGE_SIZE);
    // A page past the last one is clamped to the last page that has
    // rows, the way the log pages clamp theirs.
    let page = query.page.min(page_count.saturating_sub(1));
    let start = page * CACHE_ENTRY_PAGE_SIZE;
    let entries = matching
        .into_iter()
        .skip(start)
        .take(CACHE_ENTRY_PAGE_SIZE)
        .collect();

    CacheEntryPage {
        entries,
        total,
        total_bytes,
        page,
        page_count,
    }
}

/// Whether a row passes the query's filters.
fn matches(row: &CacheEntry, query: &CacheEntryQuery) -> bool {
    if let Some(host) = &query.host
        && !host.is_empty()
        && !row.label.host.contains(host.as_str())
    {
        return false;
    }
    if let Some(path) = &query.path
        && !path.is_empty()
        && !row.label.path.contains(path.as_str())
    {
        return false;
    }
    match query.tier {
        Some(CacheTier::Memory) => row.in_memory,
        Some(CacheTier::Disk) => row.on_disk,
        None => true,
    }
}

/// Sort the rows the way the query asks for.
///
/// The digest breaks the tie, so the order is stable: two rows of the
/// same size do not swap places between two renders.
fn sort(rows: &mut [CacheEntry], order: CacheEntrySort) {
    match order {
        CacheEntrySort::Size => {
            rows.sort_by(|left, right| {
                right
                    .size
                    .cmp(&left.size)
                    .then_with(|| left.digest.cmp(&right.digest))
            });
        }
        CacheEntrySort::LastUsed => {
            rows.sort_by(|left, right| {
                right
                    .last_used
                    .cmp(&left.last_used)
                    .then_with(|| left.digest.cmp(&right.digest))
            });
        }
    }
}

/// The hex form of a digest.
///
/// The same rendering the disk tier's file names use: the digest is
/// the handle a deletion of a single entry takes.
fn digest_hex(digest: u128) -> String {
    format!("{digest:032x}")
}

#[cfg(test)]
mod tests;
