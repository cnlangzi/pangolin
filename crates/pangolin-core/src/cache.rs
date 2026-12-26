//! The edge cache's public surface (issue #260).
//!
//! The cache itself lives in `crates/ngx/src/cache/` — it is built on
//! pingora's cache engine, and this crate does not depend on pingora.
//! What lives **here** is the part the admin UI needs to reach it:
//!
//! * [`CacheStats`] — a point-in-time copy of the cache's counters.
//! * [`CacheEntryLabel`] — the address a cached object carries.
//! * [`CacheEntry`] and [`CacheEntryPage`] — the catalog of the
//!   cached objects (issue #418).
//! * [`CachePurgeScope`] and [`CachePurgeResult`] — the three
//!   deletion scopes.
//! * [`CacheAdmin`] — the bridge that lets the admin UI empty the
//!   cache and read its counters.
//!
//! The bridge is a trait for the same reason [`crate::CertRetrier`] is
//! one: the admin crate cannot depend on `ngx` (that would pull
//! pingora and the TLS stack into the admin library), so `ngx`
//! implements the trait and registers the handle on the [`crate::App`].
//!
//! The rules the cache follows are in `docs/design/cache.md`.

use serde::Serialize;

/// How many rows one page of the catalog carries.
///
/// The page size is a presentation choice and not an operator-tunable
/// behaviour: the cache has no configuration key for it, and the
/// admin UI reads the number from the answer instead of carrying it
/// around (issue #418).
pub const CACHE_ENTRY_PAGE_SIZE: usize = 50;

/// A point-in-time copy of the edge cache's counters.
///
/// The counters are process-local and reset when the process
/// restarts. Every field is a plain number: the admin UI reads them
/// as they are, with no aggregation and no publishing thread.
///
/// A cache that is switched off reports zeros — the same shape, so
/// the reader does not have to know whether the cache exists.
///
/// The struct serializes as it is: the admin's JSON answer carries
/// the counters, and a counter added here shows up there without
/// anybody having to remember to add it (issue #260).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CacheStats {
    /// A request that was answered from the cache.
    pub hits: u64,
    /// A request that had to go to the origin.
    pub misses: u64,
    /// An entry that was stored.
    pub stores: u64,
    /// A miss that was **not** stored because the key was not hot
    /// enough yet.
    pub deferred: u64,
    /// A storage failure (a corrupt entry, a failed disk write).
    pub errors: u64,
    /// An entry that was evicted to stay inside a budget.
    pub evictions: u64,
    /// The bytes the memory tier holds.
    pub memory_bytes: u64,
    /// The entries the memory tier holds.
    pub memory_entries: u64,
    /// The bytes the disk tier holds.
    pub disk_bytes: u64,
    /// The entries the disk tier holds.
    pub disk_entries: u64,
}

impl CacheStats {
    /// The hit rate as a fraction of the lookups.
    ///
    /// Zero when nothing was looked up — a ratio of zero would read
    /// like "every request missed", which is not what happened.
    pub fn hit_rate(&self) -> f64 {
        let lookups = self.hits + self.misses;
        if lookups == 0 {
            0.0
        } else {
            self.hits as f64 / lookups as f64
        }
    }

    /// The hit rate, as a percentage.
    pub fn hit_rate_display(&self) -> String {
        format!("{:.1}%", self.hit_rate() * 100.0)
    }

    /// The memory tier's occupancy, as a human-readable size.
    pub fn memory_display(&self) -> String {
        // The traffic module's byte formatter: one implementation of
        // the rule, shared by every surface that shows a size.
        crate::traffic::format_bytes(self.memory_bytes)
    }

    /// The disk tier's occupancy, as a human-readable size.
    pub fn disk_display(&self) -> String {
        crate::traffic::format_bytes(self.disk_bytes)
    }
}

/// The address a cached object carries.
///
/// A cached object is identified by the triple the entry was stored
/// for: the **normalized host** the request carried, the **path**
/// without its query string, and the **encoding** the response was
/// stored for (the empty string when the request carried no
/// `Accept-Encoding`).
///
/// The label travels with the entry: the storage is keyed by a
/// 128-bit digest and by nothing else, so an entry that did not carry
/// its own address could not be listed — and the disk tier, the tier
/// that survives a restart, could not be listed at all (issue #418).
///
/// The label is **not** parsed back out of the cache key's framed
/// bytes: that would copy the key's encoding rule into a second
/// place, and the two could drift.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CacheEntryLabel {
    /// The normalized host the request carried.
    pub host: String,
    /// The path, without the query string.
    pub path: String,
    /// The `Accept-Encoding` the entry was stored for.
    ///
    /// Empty when the request carried no encoding header.
    pub encoding: String,
}

impl CacheEntryLabel {
    /// A label for a host, a path and an encoding.
    pub fn new(
        host: impl Into<String>,
        path: impl Into<String>,
        encoding: impl Into<String>,
    ) -> Self {
        Self {
            host: host.into(),
            path: path.into(),
            encoding: encoding.into(),
        }
    }
}

/// The tier of the cache an object sits in.
///
/// An object may sit in **both** tiers: the disk tier holds what the
/// memory tier dropped, and the memory tier is warmed again by the
/// next read of it. The tier is therefore a filter, not a place: the
/// catalog's row says which tiers hold the object (issue #418).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum CacheTier {
    /// The memory tier: the objects the cache keeps in RAM.
    Memory,
    /// The disk tier: the files under `cache.dir`.
    Disk,
}

/// One cached object, as the catalog lists it.
///
/// A row is one **object**, not one tier: an object that sits in both
/// tiers appears once, with both tiers marked and the two tiers' hit
/// counts summed (issue #418).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheEntry {
    /// The 128-bit digest the object is stored under, in hex.
    ///
    /// The digest is the storage's own name for the object, and the
    /// handle a deletion of a single entry uses.
    pub digest: String,
    /// The object's address.
    pub label: CacheEntryLabel,
    /// Whether the memory tier holds the object.
    pub in_memory: bool,
    /// Whether the disk tier holds the object.
    pub on_disk: bool,
    /// Whether the object occupies its path's **primary slot**.
    ///
    /// The primary slot is the first variant stored for a path; the
    /// other encodings live under the combined digest. The primary
    /// slot's provenance is the tombstone of its variants.
    pub is_primary: bool,
    /// The object's size in bytes.
    pub size: u64,
    /// When the object was created, in unix seconds.
    pub created: u64,
    /// When the object stays fresh until, in unix seconds.
    pub fresh_until: u64,
    /// When the object was last used, in unix seconds.
    pub last_used: u64,
    /// How often the object was served.
    pub hits: u64,
}

/// How the catalog is sorted.
///
/// The two orders are the ones an operator asks for: "what is big"
/// and "what is hot" (issue #418).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CacheEntrySort {
    /// The biggest object first.
    #[default]
    Size,
    /// The most recently used object first.
    LastUsed,
}

/// The query the catalog answers.
///
/// An empty query lists everything: no filter, the biggest object
/// first, the first page.
#[derive(Debug, Clone, Default)]
pub struct CacheEntryQuery {
    /// Keep the objects whose host contains this text.
    pub host: Option<String>,
    /// Keep the objects whose path contains this text.
    pub path: Option<String>,
    /// Keep the objects this tier holds.
    pub tier: Option<CacheTier>,
    /// The order the rows come in.
    pub sort: CacheEntrySort,
    /// The page to answer — the first one is page 0.
    pub page: usize,
}

/// One page of the catalog.
///
/// The page carries the totals of the **whole** filtered set, not of
/// the page: the operator needs to know how much the filter matched
/// and how many bytes it holds (issue #418).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheEntryPage {
    /// The rows of this page.
    pub entries: Vec<CacheEntry>,
    /// How many objects the filter matched.
    pub total: usize,
    /// How many bytes the matched objects hold.
    pub total_bytes: u64,
    /// The page this is — the first one is page 0.
    pub page: usize,
    /// How many pages the filtered set has.
    pub page_count: usize,
}

/// What a deletion removes.
///
/// The three scopes are the three questions an operator asks: "drop
/// **this** object", "drop **this** path" and "drop **this** site"
/// (issue #418).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CachePurgeScope {
    /// One object, named by its digest.
    Entry {
        /// The digest of the object, in hex.
        digest: String,
    },
    /// One path, in every encoding.
    ///
    /// The scope names a host and a path: it removes the path's
    /// primary slot **and** every one of its variants, which the
    /// digest of a single object cannot reach.
    Path {
        /// The normalized host the path was stored for.
        host: String,
        /// The path, without the query string.
        path: String,
    },
    /// Every object whose host belongs to one of the site's domains.
    Site {
        /// The site's domain literals.
        ///
        /// The literals are the router's own — an exact FQDN or a
        /// wildcard — so a wildcard domain covers the hosts under it.
        domains: Vec<String>,
    },
}

/// What a deletion removed.
///
/// The result is a count, not an error: an object that was already
/// gone is counted as missing, and the rest of the scope is still
/// deleted (issue #418).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CachePurgeResult {
    /// How many objects were removed.
    pub removed: usize,
    /// How many objects the scope named that were not there.
    pub missing: usize,
    /// How many bytes the removed objects held.
    pub bytes: u64,
}

/// The bridge from the admin UI to the edge cache.
///
/// `ngx` implements it on the cache runtime and registers the handle
/// on the [`crate::App`]; the admin UI's "clear the cache" button,
/// its statistics card and its cache catalog go through it.
///
/// The calls are **fail-safe by contract**: the cache is a
/// data-plane component, and neither reading its counters nor
/// emptying it may turn into an error the operator has to interpret.
/// A cache that is not there answers with zeros, and emptying a cache
/// that is not there does nothing.
pub trait CacheAdmin: Send + Sync {
    /// Drop every entry the cache holds.
    ///
    /// The next request for a cached asset goes to the origin. A
    /// file that cannot be deleted is skipped and logged: the rest of
    /// the cache is still emptied, and the request path is not
    /// affected.
    fn clear_all(&self);

    /// The cache's counters, as they are right now.
    fn stats(&self) -> CacheStats;

    /// The catalog of the cached objects, as it is right now.
    ///
    /// The answer is a **snapshot**: the scan holds the tiers' read
    /// locks, copies no entry's strings and does no disk I/O, so the
    /// listing cannot slow a request down (issue #418).
    ///
    /// A gateway that runs without a cache answers with an empty
    /// page: there is nothing to list, and that is not a failure.
    fn entries(&self, query: &CacheEntryQuery) -> CacheEntryPage;

    /// Drop the cached objects the scope names.
    ///
    /// The three scopes are an entry (by its digest), a path (a host
    /// and a path, every encoding) and a site (every object whose
    /// host belongs to one of the site's domains).
    ///
    /// The call is **fail-safe by contract**: an object that is
    /// already gone is counted as missing, and the rest of the scope
    /// is still deleted. A gateway that runs without a cache removes
    /// nothing.
    fn purge(&self, scope: &CachePurgeScope) -> CachePurgeResult;
}

#[cfg(test)]
mod tests;
