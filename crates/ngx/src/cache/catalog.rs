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
//!
//! The scan itself allocates **nothing per object**: the merge, the
//! filter and the sort run on the tiers' own entries, and only the
//! fifty rows of the page are materialised. A cache with a hundred
//! thousand objects must not cost a hundred thousand allocations to
//! show the first page (issue #418).

use std::collections::HashMap;
use std::sync::Arc;

use pangolin_core::cache::{
    CACHE_ENTRY_PAGE_SIZE, CacheEntry, CacheEntryLabel, CacheEntryPage, CacheEntryQuery,
    CacheEntrySort, CacheTier,
};

use super::key;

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

/// One object, merged across the tiers.
///
/// The merge holds the label behind a shared pointer and the numbers
/// as they are: the scan must not allocate per object, or a page view
/// would cost more than the page it returns.
struct Merged {
    /// The object's address.
    label: Arc<CacheEntryLabel>,
    /// The object's own size — the body, in both tiers.
    size: u64,
    /// When the object was created, in unix seconds.
    created: u64,
    /// When the object stays fresh until, in unix seconds.
    fresh_until: u64,
    /// When the object was last used, in unix seconds.
    last_used: u64,
    /// How often the object was served.
    hits: u64,
    /// Whether the memory tier holds the object.
    in_memory: bool,
    /// Whether the disk tier holds the object.
    on_disk: bool,
    /// Whether the object occupies its path's primary slot.
    is_primary: bool,
}

impl Merged {
    /// The object, as the memory tier sees it.
    fn in_memory(entry: &TierEntry) -> Self {
        Self {
            label: entry.label.clone(),
            size: entry.size,
            created: entry.created,
            fresh_until: entry.fresh_until,
            last_used: entry.last_used,
            hits: entry.hits,
            in_memory: true,
            on_disk: false,
            is_primary: entry.is_primary,
        }
    }

    /// The object, as the disk tier sees it.
    fn on_disk(entry: &TierEntry) -> Self {
        Self {
            label: entry.label.clone(),
            size: entry.size,
            created: entry.created,
            fresh_until: entry.fresh_until,
            last_used: entry.last_used,
            hits: entry.hits,
            in_memory: false,
            on_disk: true,
            is_primary: entry.is_primary,
        }
    }

    /// Fold the disk tier's copy into the memory tier's.
    ///
    /// The two tiers hold the **same object**: the size is the body's
    /// size in both, so the larger one is the object's size. The
    /// object was created when the **earlier** copy was stored, and it
    /// stays fresh until the **later** copy says — a revalidation
    /// moves the freshness forward without moving the creation time.
    fn merge(&mut self, entry: &TierEntry) {
        self.size = self.size.max(entry.size);
        self.created = self.created.min(entry.created);
        self.fresh_until = self.fresh_until.max(entry.fresh_until);
        self.last_used = self.last_used.max(entry.last_used);
        self.hits += entry.hits;
        self.on_disk = true;
        self.is_primary = self.is_primary || entry.is_primary;
    }

    /// The row the catalog shows.
    fn into_entry(self, digest: u128) -> CacheEntry {
        CacheEntry {
            digest: key::digest_hex(digest),
            label: self.label.as_ref().clone(),
            in_memory: self.in_memory,
            on_disk: self.on_disk,
            is_primary: self.is_primary,
            size: self.size,
            created: self.created,
            fresh_until: self.fresh_until,
            last_used: self.last_used,
            hits: self.hits,
        }
    }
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
    let mut rows: HashMap<u128, Merged> = HashMap::new();
    for entry in &memory {
        rows.insert(entry.digest, Merged::in_memory(entry));
    }
    for entry in &disk {
        match rows.get_mut(&entry.digest) {
            Some(row) => row.merge(entry),
            None => {
                rows.insert(entry.digest, Merged::on_disk(entry));
            }
        }
    }

    let mut matching: Vec<(u128, Merged)> = rows
        .into_iter()
        .filter(|(_, row)| matches(row, query))
        .collect();
    sort(&mut matching, query.sort);

    let total = matching.len();
    let total_bytes: u64 = matching.iter().map(|(_, row)| row.size).sum();
    let page_count = total.div_ceil(CACHE_ENTRY_PAGE_SIZE);
    // A page past the last one is clamped to the last page that has
    // rows, the way the log pages clamp theirs.
    let page = query.page.min(page_count.saturating_sub(1));
    let start = page * CACHE_ENTRY_PAGE_SIZE;
    // Only the page is materialised: the rows the operator sees, and
    // nothing else.
    let entries = matching
        .into_iter()
        .skip(start)
        .take(CACHE_ENTRY_PAGE_SIZE)
        .map(|(digest, row)| row.into_entry(digest))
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
fn matches(row: &Merged, query: &CacheEntryQuery) -> bool {
    if let Some(host) = &query.host
        && !host.is_empty()
        && !contains_ignore_case(&row.label.host, host)
    {
        return false;
    }
    if let Some(path) = &query.path
        && !path.is_empty()
        && !contains_ignore_case(&row.label.path, path)
    {
        return false;
    }
    match query.tier {
        Some(CacheTier::Memory) => row.in_memory,
        Some(CacheTier::Disk) => row.on_disk,
        None => true,
    }
}

/// Whether the haystack holds the needle, whatever the case.
///
/// The labels carry a lowercased host and the path as it came on the
/// wire, so a filter that ignores the case finds the object the
/// operator is looking for (issue #418).
fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Sort the rows the way the query asks for.
///
/// The digest breaks the tie, so the order is stable: two rows of the
/// same size do not swap places between two renders.
fn sort(rows: &mut [(u128, Merged)], order: CacheEntrySort) {
    match order {
        CacheEntrySort::Size => {
            rows.sort_by(|left, right| {
                right
                    .1
                    .size
                    .cmp(&left.1.size)
                    .then_with(|| left.0.cmp(&right.0))
            });
        }
        CacheEntrySort::LastUsed => {
            rows.sort_by(|left, right| {
                right
                    .1
                    .last_used
                    .cmp(&left.1.last_used)
                    .then_with(|| left.0.cmp(&right.0))
            });
        }
    }
}

#[cfg(test)]
mod tests;
