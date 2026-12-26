//! The edge cache's storage: a memory tier in front of a disk tier.
//!
//! pingora's cache engine has **one** storage slot, so the two tiers
//! live inside one implementation (issue #259). A lookup walks the
//! memory tier first and falls through to the disk tier; a write lands
//! in the memory tier unless the object is too big for it, and an
//! object the memory tier has to drop lands in the disk tier.
//!
//! Two rules shape everything here:
//!
//! * **A storage failure never fails a request.** The cache is a
//!   data-plane component: when it cannot store or read something, the
//!   request goes to the origin and the answer is served from there.
//!   A failed disk write is a log line, not a 5xx. A poisoned lock
//!   makes the tier unavailable, which is a miss, not an error.
//! * **A disk write is atomic.** The bytes go to a temporary file and
//!   the file is renamed into place, so a process that is killed
//!   half-way through a write leaves a temporary file — never a
//!   half-written entry. The leftovers are swept at startup.
//! * **The disk is off the request's thread** (issue #334). Every
//!   disk operation a request causes runs on the blocking pool, and
//!   the write of an object the memory tier dropped runs in the
//!   *background*: a hit is answered without waiting for the disk.
//!   The startup sweep and the admin's clear are not on a request's
//!   path either, and they run where they are called.

use std::any::Any;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use http::header::CONTENT_LENGTH;
use log::{debug, error, warn};
use pangolin_core::cache::{
    CacheEntryLabel, CacheEntryPage, CacheEntryQuery, CachePurgeResult, CachePurgeScope,
};
use pingora::cache::key::CacheHashKey;
use pingora::cache::storage::{
    HandleHit, HandleMiss, HitHandler, MissFinishType, MissHandler, PurgeOutcome, PurgeTarget,
    PurgeType, Storage,
};
use pingora::cache::trace::SpanHandle;
use pingora::cache::{CacheKey, CacheMeta};
use pingora_core::prelude::*;
use tokio::sync::Semaphore;

use super::catalog::{self, TierEntry};
use super::key;
use super::stats::CacheCounters;

/// The size classes of the memory tier.
///
/// A class holds the objects up to its ceiling; the smallest class
/// comes first. The classes are the ones the design names (16 KiB,
/// 64 KiB, 256 KiB, 1 MiB) — the last one is the configured
/// `memory_max_object_size`, so an operator who shrinks the limit
/// gets the classes shrunk with it.
const SIZE_CLASSES: [u64; 4] = [16 * 1024, 64 * 1024, 256 * 1024, 1024 * 1024];

/// The size of one chunk of a body that is streamed from the disk.
///
/// An object bigger than `memory_max_object_size` never enters the
/// memory tier, so it is served straight from the disk — in pieces,
/// so that the request does not hold the whole object in memory.
const BODY_CHUNK: usize = 256 * 1024;

/// How many disk writes may run at the same time.
///
/// The permit is taken by the **background** task, so a request never
/// waits for it.
const SPILL_WRITES: usize = 4;

/// How many spills may be waiting to be written.
///
/// The request path takes a slot without waiting; a spill that finds
/// the gate full is dropped. The gate is wider than the write gate:
/// the writes queue up behind each other, and the queue is what the
/// drop protects.
const SPILL_SLOTS: usize = 16;

/// The magic at the head of an entry's metadata file.
///
/// The previous format's magic was `PGLM`. A file that does not
/// carry this one belongs to a format this gateway does not
/// understand, and the startup sweep discards it (issue #418).
const META_MAGIC: [u8; 4] = *b"PGLN";

/// The version of the metadata format.
///
/// The byte sits right after the magic: a format that changes bumps
/// it, and the sweep discards the files of the older versions.
const META_VERSION: u8 = 1;

/// The flag bit that says the entry occupies its path's primary slot.
///
/// The primary slot is the entry stored under the path's primary
/// digest — the first variant stored for that path. The other
/// encodings live under the combined digest, and the flag is what
/// tells the two apart after a restart (issue #418).
const META_FLAG_PRIMARY: u8 = 1;

/// The size of the header of an entry's metadata file: the magic, the
/// version, the flags, the label's length, the length of the body,
/// the creation time, the fresh-until time and the two metadata
/// lengths.
const META_HEADER_LEN: usize = 42;

/// The size of a label's own header: the three component lengths.
///
/// The components are length-prefixed, so no separator can be
/// ambiguous: a path may hold any byte a URL may hold.
const LABEL_HEADER_LEN: usize = 12;

/// The biggest label the tier accepts.
///
/// The length comes out of the file, so it is bounded before anything
/// is allocated for it: a corrupt file must not be able to make the
/// gateway reserve a gigabyte.
const MAX_LABEL_LEN: usize = 64 * 1024;

/// How many removals the storage remembers.
///
/// The set exists to stop a queued spill from writing a removed
/// object back. A spill lives for milliseconds, so a few thousand
/// entries are far more than the window it has to cover.
const REMOVED_TRACKED: usize = 4096;

/// How long an entry keeps its place in the eviction order.
///
/// The stamp is written at most once a second: a hot key is read
/// many times a second, and every one of them would take the index's
/// write lock.
const TOUCH_INTERVAL: Duration = Duration::from_secs(1);

/// What an entry carries besides its body.
///
/// The label and the two timestamps travel together: they are the
/// entry's own address and its freshness, and the disk tier writes
/// them into one header (issue #418).
///
/// They are one value so the storage's functions do not grow an
/// argument per field.
#[derive(Debug, Clone)]
struct EntryStamp {
    /// The object's own address.
    label: Arc<CacheEntryLabel>,
    /// When the object was created, in unix seconds.
    created: u64,
    /// When the object stays fresh until, in unix seconds.
    fresh_until: u64,
    /// Whether the object occupies its path's primary slot.
    is_primary: bool,
}

impl EntryStamp {
    /// The stamp of a stored object.
    fn new(label: Arc<CacheEntryLabel>, created: u64, fresh_until: u64, is_primary: bool) -> Self {
        Self {
            label,
            created,
            fresh_until,
            is_primary,
        }
    }
}

/// The edge cache's storage.
pub struct EdgeCacheStorage {
    memory: MemoryTier,
    disk: DiskTier,
    counters: Arc<CacheCounters>,
    /// The biggest object the cache stores at all.
    max_object_size: usize,
    /// The gate the background spill writes wait on.
    spill_writes: Arc<Semaphore>,
    /// The gate the request path takes a slot from to enqueue a spill.
    spill_slots: Arc<Semaphore>,
    /// The generation of the cache's contents.
    ///
    /// A purge or a clear bumps it. The spills that were queued
    /// before are dropped: an entry the operator removed must not
    /// come back from the background (issue #334).
    epoch: AtomicU64,
    /// The number of spills that were dropped.
    ///
    /// The first one is a warning, the rest are debug lines: a
    /// burst of evictions would otherwise write a warning per
    /// eviction.
    dropped_spills: AtomicU64,
    /// The digests a scoped removal took out of the cache.
    ///
    /// A spill that was queued before the removal must not write the
    /// removed object back to the disk tier. The **epoch** drops every
    /// queued spill — the right answer for a clear, but too coarse for
    /// a scoped removal: it would drop the spills of unrelated objects
    /// and lose them (issue #418).
    ///
    /// The set is bounded: it holds the last removals, which is far
    /// more than the window a queued spill can live in.
    removed: parking_lot::Mutex<std::collections::HashSet<u128>>,
}

impl EdgeCacheStorage {
    /// Open the storage.
    ///
    /// The disk tier is best-effort: a cache directory that cannot be
    /// created leaves the memory tier working on its own rather than
    /// stopping the gateway.
    pub fn new(
        dir: &Path,
        memory_size: u64,
        disk_size: u64,
        max_object_size: u64,
        memory_max_object_size: u64,
        counters: Arc<CacheCounters>,
    ) -> Self {
        let memory = MemoryTier::new(memory_size, memory_max_object_size);
        let disk = DiskTier::open(dir, disk_size);
        let storage = Self {
            memory,
            disk,
            counters,
            max_object_size: usize::try_from(max_object_size).unwrap_or(usize::MAX),
            spill_writes: Arc::new(Semaphore::new(SPILL_WRITES)),
            spill_slots: Arc::new(Semaphore::new(SPILL_SLOTS)),
            epoch: AtomicU64::new(0),
            dropped_spills: AtomicU64::new(0),
            removed: parking_lot::Mutex::new(std::collections::HashSet::new()),
        };
        storage.publish_usage();
        storage
    }

    /// The memory tier's occupancy.
    pub fn memory_usage(&self) -> (u64, u64) {
        (self.memory.bytes(), self.memory.entry_count())
    }

    /// The disk tier's occupancy.
    pub fn disk_usage(&self) -> (u64, u64) {
        (self.disk.bytes(), self.disk.entry_count())
    }

    /// Publish the tiers' occupancy to the counters.
    fn publish_usage(&self) {
        let (memory_bytes, memory_entries) = self.memory_usage();
        let (disk_bytes, disk_entries) = self.disk_usage();
        self.counters.set_memory_usage(memory_bytes, memory_entries);
        self.counters.set_disk_usage(disk_bytes, disk_entries);
    }

    /// Drop every entry the cache holds (issue #260).
    ///
    /// The memory tier is emptied in one go; the disk tier's files are
    /// deleted one by one. A file that cannot be deleted is **skipped
    /// and logged** — the rest of the cache is still emptied, and the
    /// request path is not affected.
    ///
    /// The counters are **not** reset: they are the cache's history,
    /// not its occupancy. The occupancy they publish *is* reset,
    /// because the tiers are empty afterwards.
    pub fn clear_all(&self) {
        self.memory.clear();
        self.disk.clear();
        // Every object is gone: the removals the set remembered are
        // part of it.
        self.removed.lock().clear();
        // The generation moves on: the spills that were queued before
        // the clear are dropped, so a cleared entry does not come
        // back from the background.
        self.epoch.fetch_add(1, Ordering::Relaxed);
        self.publish_usage();
    }

    /// Store an entry.
    ///
    /// An object that fits the memory tier goes there; an object that
    /// does not goes straight to the disk tier. Whatever the memory
    /// tier has to drop to stay inside its budget is spilled into the
    /// disk tier.
    ///
    /// The disk tier's write is **blocking I/O**, so it runs on the
    /// blocking pool: a slow disk must not stall the pingora worker
    /// that is serving the other requests. The memory tier's write
    /// takes the body as it is — no copy — and stays on the request's
    /// thread.
    async fn commit(
        &'static self,
        digest: u128,
        stamp: EntryStamp,
        meta: (Vec<u8>, Vec<u8>),
        body: Vec<u8>,
    ) -> Result<()> {
        let size = body.len();
        if size > self.max_object_size {
            // The engine refuses to hand us more than
            // `max_object_size`; this is the belt to its braces.
            return Ok(());
        }
        if self.memory.accepts(size as u64) {
            // The body becomes the tier's buffer as it is: the
            // accumulated `Vec` is handed over, not copied.
            let spilled = self.memory.store(digest, stamp, meta, Bytes::from(body));
            // The spill is a background write: the request that
            // emptied the memory tier is not held up by the disk.
            self.spill(spilled);
        } else {
            let hex = key::digest_hex(digest);
            let disk = &self.disk;
            let outcome =
                tokio::task::spawn_blocking(move || disk.put(&hex, &stamp, 0, &meta, &body)).await;
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(e) => {
                    self.counters.record_error();
                    return Error::e_explain(
                        ErrorType::InternalError,
                        format!("cache: the cache writer died: {e}"),
                    );
                }
            }
        }
        self.counters.record_store();
        self.publish_usage();
        Ok(())
    }

    /// The catalog of the cached objects (issue #418).
    ///
    /// The scan holds the two tiers' **read** locks, copies no
    /// entry's strings and does no disk I/O: the listing must not
    /// slow a hit down.
    pub fn catalog(&self, query: &CacheEntryQuery) -> CacheEntryPage {
        let memory = self.memory.snapshot();
        let disk = self.disk.snapshot();
        catalog::page(memory, disk, query)
    }

    /// Remove a set of digests from both tiers.
    ///
    /// One removal path serves the admin's three scopes and the
    /// engine's own purge (issue #418): the digests are taken out of
    /// the memory tier and out of the disk tier, the storage's
    /// generation moves on so a queued spill cannot bring a removed
    /// entry back, and the occupancy is republished.
    ///
    /// The disk deletion is **blocking I/O**: the caller runs this on
    /// the blocking pool, the way the admin's clear does.
    ///
    /// The answer is how many objects were removed and how many bytes
    /// they held.
    pub fn remove_digests(&self, digests: &[u128]) -> (usize, u64) {
        let mut removed = 0usize;
        let mut bytes = 0u64;
        let mut taken: Vec<u128> = Vec::new();
        for digest in digests {
            let in_memory = self.memory.remove(*digest);
            let hex = key::digest_hex(*digest);
            let on_disk = self.disk.remove(&hex);
            // The object is one object, even when both tiers hold it:
            // its size is counted once.
            let size = in_memory
                .map(|entry| entry.body.len() as u64)
                .into_iter()
                .chain(on_disk)
                .max();
            let Some(size) = size else {
                continue;
            };
            removed += 1;
            bytes += size;
            taken.push(*digest);
        }
        if !taken.is_empty() {
            // The removed digests are remembered: a spill that was
            // queued before the removal must not write them back, but
            // the spills of the **other** objects must go through.
            let mut known = self.removed.lock();
            if known.len() >= REMOVED_TRACKED {
                // The oldest removals are long past any queued spill.
                known.clear();
            }
            known.extend(taken);
        }
        self.publish_usage();
        (removed, bytes)
    }

    /// The digests a scope names, and how many objects the scope
    /// named.
    ///
    /// The path and the site scopes are resolved **by label**: the
    /// catalog knows each object's address, and the address is what
    /// the scope names. The path scope therefore reaches the path's
    /// primary slot and every one of its variants — a digest of a
    /// single object could not (issue #418).
    fn scope_digests(&self, scope: &CachePurgeScope) -> (Vec<u128>, usize) {
        match scope {
            CachePurgeScope::Entry { digest } => {
                match u128::from_str_radix(digest.trim(), 16) {
                    Ok(value) => (vec![value], 1),
                    // A digest that is not one is an object that is
                    // not there.
                    Err(_) => (Vec::new(), 1),
                }
            }
            CachePurgeScope::Path { host, path } => {
                let matching = self
                    .memory
                    .snapshot()
                    .into_iter()
                    .chain(self.disk.snapshot())
                    .filter(|entry| entry.label.host == *host && entry.label.path == *path)
                    .map(|entry| entry.digest)
                    .collect::<Vec<u128>>();
                let digests = dedup_digests(matching);
                let named = digests.len();
                (digests, named)
            }
            CachePurgeScope::Site { domains } => {
                let matching = self
                    .memory
                    .snapshot()
                    .into_iter()
                    .chain(self.disk.snapshot())
                    .filter(|entry| {
                        // The router's own wildcard rule: a wildcard
                        // domain covers the hosts under it.
                        pangolin_core::index::host_matches_domains(domains, &entry.label.host)
                    })
                    .map(|entry| entry.digest)
                    .collect::<Vec<u128>>();
                let digests = dedup_digests(matching);
                let named = digests.len();
                (digests, named)
            }
        }
    }

    /// Drop the cached objects the scope names.
    ///
    /// The call is **fail-safe by contract**: an object that is
    /// already gone is counted as missing, and the rest of the scope
    /// is still deleted.
    pub fn purge_scope(&self, scope: &CachePurgeScope) -> CachePurgeResult {
        let (digests, named) = self.scope_digests(scope);
        let (removed, bytes) = self.remove_digests(&digests);
        CachePurgeResult {
            removed,
            missing: named.saturating_sub(removed),
            bytes,
        }
    }

    /// Write the objects the memory tier dropped into the disk tier.
    ///
    /// The write is **not** on the request's path (issue #334): the hit
    /// that emptied the memory tier is answered without waiting for the
    /// disk, and the spill is written in the background.
    ///
    /// Two gates bound the background writes. The **slot gate** caps
    /// how many spills may be waiting; the request path takes a slot
    /// without waiting, and a spill that finds the gate full is
    /// **dropped** — the object is lost, which is one more miss later,
    /// not a failed request. The **write gate** caps how many disk
    /// writes run at the same time; the background task waits for its
    /// permit there, never on the request's thread.
    ///
    /// A dropped spill is not counted: `CacheStats` is a published
    /// contract and does not grow a counter for it. The first drop is
    /// a warning and the rest are debug lines: a burst of evictions
    /// would otherwise write a warning per eviction.
    fn spill(&'static self, spilled: Vec<SpilledEntry>) {
        if spilled.is_empty() {
            return;
        }
        let Ok(slot) = self.spill_slots.clone().try_acquire_owned() else {
            let dropped = self.dropped_spills.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped == 1 {
                warn!(
                    "cache: dropping spilled entries: the disk writer is busy \
                     ({} dropped so far)",
                    spilled.len()
                );
            } else {
                debug!(
                    "cache: dropping {} spilled entries ({} dropped so far)",
                    spilled.len(),
                    dropped
                );
            }
            return;
        };
        let storage = self;
        let disk = &self.disk;
        let counters = self.counters.clone();
        let writes = self.spill_writes.clone();
        let epoch = self.epoch.load(Ordering::Relaxed);
        tokio::spawn(async move {
            let _slot = slot;
            // The permit is taken here, in the background: the request
            // that emptied the memory tier never waits for the disk.
            let Ok(permit) = writes.acquire_owned().await else {
                return;
            };
            let _permit = permit;
            // A purge or a clear that landed while the spill waited
            // takes precedence: the entry the operator removed must
            // not come back from the background.
            if epoch != storage.epoch.load(Ordering::Relaxed) {
                debug!("cache: dropping a spill: the cache was purged");
                return;
            }
            let inner = counters.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                for victim in spilled {
                    // The object was removed while the spill waited:
                    // it must not come back from the background.
                    if storage.removed.lock().contains(&victim.digest) {
                        debug!("cache: dropping a spilled object: it was removed");
                        continue;
                    }
                    // An entry whose metadata cannot be read is dropped
                    // rather than spilled: the disk copy would be
                    // unreadable too.
                    let Some(meta) = victim.meta else { continue };
                    let hex = key::digest_hex(victim.digest);
                    match disk.put(&hex, &victim.stamp, victim.hits, &meta, &victim.body) {
                        Ok(()) => inner.record_eviction(),
                        Err(e) => {
                            inner.record_error();
                            warn!("cache: cannot spill an entry to the disk tier: {e}");
                        }
                    }
                }
            })
            .await;
            if let Err(e) = outcome {
                counters.record_error();
                warn!("cache: the cache writer died: {e}");
            }
            // The tiers' occupancy is published again: the spill
            // changed the disk tier's counters, and the card the
            // operator reads is fed by them.
            storage.publish_usage();
        });
    }
}

#[async_trait]
impl Storage for EdgeCacheStorage {
    async fn lookup(
        &'static self,
        key: &CacheKey,
        _trace: &SpanHandle,
    ) -> Result<Option<(CacheMeta, HitHandler)>> {
        let digest = key::digest(key);

        if let Some(entry) = self.memory.get(digest)
            && let Some(meta) = entry.meta()
        {
            // The entry is served: it earns the second chance of the
            // eviction.
            entry.mark_used();
            // The per-entry hit counter is a relaxed atomic: the hit
            // path adds one increment and takes no lock (issue #418).
            entry.record_hit();
            self.counters.record_hit();
            return Ok(Some((
                meta,
                Box::new(EdgeHitHandler::Memory(MemoryHit::new(entry))),
            )));
        }

        // The disk tier's read is **blocking I/O**: it runs on the
        // blocking pool, so a slow disk cannot stall the pingora
        // worker that is serving the other requests.
        //
        // The index answers first: a key the tier does not hold costs
        // nothing, and the common case — a miss in the memory tier
        // and a miss in the disk tier — never leaves the request's
        // thread.
        let hex = key::digest_hex(digest);
        if !self.disk.contains(&hex) {
            self.counters.record_miss();
            return Ok(None);
        }
        let disk = &self.disk;
        let memory_max = self.memory.max_object_size();
        let found = match tokio::task::spawn_blocking(move || disk.read(&hex, memory_max)).await {
            Ok(found) => found,
            Err(e) => {
                self.counters.record_error();
                warn!("cache: the cache reader died: {e}");
                DiskEntry::Missing
            }
        };
        match found {
            DiskEntry::Whole {
                meta,
                internal,
                header,
                body,
                label,
                created,
                fresh_until,
                is_primary,
            } => {
                // A disk hit warms the memory tier: the next read of
                // this key is served from RAM. An object the tier does
                // not take is served from here, and the tier is not
                // touched for it — not even for its write lock.
                let (entry, spilled) = self.memory.entry(
                    digest,
                    EntryStamp::new(label, created, fresh_until, is_primary),
                    (internal, header),
                    Bytes::from(body),
                );
                // The spill is a background write: this hit does not
                // wait for the disk.
                self.spill(spilled);
                self.counters.record_hit();
                self.publish_usage();
                Ok(Some((
                    meta,
                    Box::new(EdgeHitHandler::Memory(MemoryHit::new(entry))),
                )))
            }
            DiskEntry::Stream {
                meta,
                body_len,
                file,
            } => {
                // The body is too big for the memory tier: it is
                // served from the disk, in chunks.
                self.counters.record_hit();
                Ok(Some((
                    meta,
                    Box::new(EdgeHitHandler::Disk(DiskHit::new(file, body_len))),
                )))
            }
            DiskEntry::Damaged => {
                // The entry could not be read — it is from another
                // format or is damaged. It was deleted with the read,
                // so the cache heals itself.
                self.counters.record_error();
                self.counters.record_miss();
                self.publish_usage();
                Ok(None)
            }
            DiskEntry::Missing => {
                self.counters.record_miss();
                Ok(None)
            }
        }
    }

    async fn get_miss_handler(
        &'static self,
        key: &CacheKey,
        meta: &CacheMeta,
        _trace: &SpanHandle,
    ) -> Result<MissHandler> {
        let digest = key::digest(key);
        let serialized = meta.serialize()?;
        // The body is allocated once: the `Content-Length` of the
        // response is the size of the body, so a body that arrives
        // in many chunks does not make the buffer grow. The
        // reservation is **best effort**: a response header must not
        // be able to abort the process.
        let mut body = Vec::new();
        let _ = body.try_reserve(self.expected_size(meta));
        // The label travels with the key: the entry has to know its
        // own address, and the key is the only place the address
        // exists at store time (issue #418).
        let label = Arc::new(key::label(key).cloned().unwrap_or_default());
        // A key without a variance names the path's **primary slot**;
        // a key that carries one names a variant.
        let stamp = EntryStamp::new(
            label,
            unix_secs(meta.created()),
            unix_secs(meta.fresh_until()),
            key::is_primary(key),
        );
        Ok(Box::new(EdgeMissHandler {
            storage: self,
            digest,
            stamp,
            meta: serialized,
            body,
            max_size: self.max_object_size,
        }))
    }

    async fn purge(
        &'static self,
        target: PurgeTarget<'_>,
        _purge_type: PurgeType,
        _trace: &SpanHandle,
    ) -> Result<PurgeOutcome> {
        let digest = u128::from_be_bytes(target.key().combined_bin());
        // The removal path is the shared one: the admin's three
        // scopes go through it as well (issue #418).
        //
        // The disk deletion is **blocking I/O**, so it runs on the
        // blocking pool.
        let storage = self;
        let outcome = tokio::task::spawn_blocking(move || storage.remove_digests(&[digest])).await;
        let removed = match outcome {
            Ok((removed, _bytes)) => removed,
            Err(e) => {
                self.counters.record_error();
                warn!("cache: the cache reader died: {e}");
                0
            }
        };
        if removed > 0 {
            Ok(PurgeOutcome::Purged(None))
        } else {
            Ok(PurgeOutcome::NotFound)
        }
    }

    async fn update_meta(
        &'static self,
        key: &CacheKey,
        meta: &CacheMeta,
        _trace: &SpanHandle,
    ) -> Result<bool> {
        let digest = key::digest(key);
        let serialized = meta.serialize()?;
        let fresh_until = unix_secs(meta.fresh_until());
        if self.memory.update_meta(digest, &serialized, fresh_until) {
            return Ok(true);
        }
        // The revalidation of an object on the disk rewrites its
        // metadata file and nothing else: the body is not read and
        // not written. The write is blocking I/O, so it runs on the
        // blocking pool.
        let hex = key::digest_hex(digest);
        let disk = &self.disk;
        let updated = match tokio::task::spawn_blocking(move || {
            disk.rewrite_meta(&hex, &serialized, fresh_until)
        })
        .await
        {
            Ok(updated) => updated?,
            Err(e) => {
                self.counters.record_error();
                return Error::e_explain(
                    ErrorType::InternalError,
                    format!("cache: the cache writer died: {e}"),
                );
            }
        };
        self.publish_usage();
        Ok(updated)
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

impl EdgeCacheStorage {
    /// The size the body of a response is expected to have.
    ///
    /// The `Content-Length` of the response is the size of the body,
    /// so the buffer of the miss handler is allocated once. A
    /// response without the header — a chunked one — is allocated as
    /// it arrives.
    fn expected_size(&self, meta: &CacheMeta) -> usize {
        meta.response_header()
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .map(|size| size.min(self.max_object_size))
            .unwrap_or(0)
    }
}

// ─────────────────────────────────────────────────────────────────
//  The memory tier
// ─────────────────────────────────────────────────────────────────

/// The slot of an entry that is not in a ring.
const SLOT_NONE: u64 = u64::MAX;

/// The number of bits the class index takes in a packed slot.
const SLOT_CLASS_SHIFT: u32 = 56;

/// The bits of a packed slot that hold the ring slot.
const SLOT_INDEX_MASK: u64 = (1 << SLOT_CLASS_SHIFT) - 1;

/// Pack the class index and the ring slot into the slot field.
///
/// There are four classes and a ring cannot hold 2^56 entries, so
/// both fit.
fn pack_slot(class: usize, slot: usize) -> u64 {
    debug_assert!(slot as u64 <= SLOT_INDEX_MASK);
    ((class as u64) << SLOT_CLASS_SHIFT) | (slot as u64 & SLOT_INDEX_MASK)
}

/// The class index of a packed slot.
fn slot_class(packed: u64) -> usize {
    (packed >> SLOT_CLASS_SHIFT) as usize
}

/// The ring slot of a packed slot.
fn slot_index(packed: u64) -> usize {
    (packed & SLOT_INDEX_MASK) as usize
}

/// An object the memory tier holds.
///
/// An entry belongs to **one** digest: the index and the ring have to
/// agree about where it sits, and the eviction takes the entry out of
/// the index by the digest it is filed under. The tier builds the
/// entry itself, so the two cannot disagree.
struct MemoryEntry {
    /// The digest of the key the object is stored under.
    ///
    /// The ring holds the entry and not the key, so the eviction
    /// needs the digest to take the object out of the index and to
    /// name the file it spills to.
    digest: u128,
    /// The object's own address.
    ///
    /// The label is behind a shared pointer: the catalog clones the
    /// pointer and copies no text while the tier's lock is held
    /// (issue #418).
    label: Arc<CacheEntryLabel>,
    /// The serialized metadata. It is behind a lock because a
    /// revalidation rewrites it in place.
    meta: RwLock<(Vec<u8>, Vec<u8>)>,
    /// The response body.
    ///
    /// It is one shared buffer: a hit hands out a **view** of it, so
    /// the bytes the client receives are the bytes the tier holds.
    body: Bytes,
    /// The CLOCK reference bit: a hit sets it, and the eviction scan
    /// clears it when it gives the entry its second chance.
    referenced: AtomicBool,
    /// Where the entry sits: the class index in the high bits, the
    /// ring slot in the low ones.
    ///
    /// A ring only grows and a freed slot is reused in place, so the
    /// slot of an entry never moves.
    slot: AtomicU64,
    /// When the object was created, in unix seconds.
    created: u64,
    /// When the object stays fresh until, in unix seconds.
    ///
    /// A revalidation rewrites it: the freshness the origin gave the
    /// new response replaces the old one.
    fresh_until: AtomicU64,
    /// When the object was last served, in unix seconds.
    ///
    /// The stamp is refreshed at most once a second: a hot key is
    /// read many times a second, and every one of them would write to
    /// the entry's cache line (issue #418).
    last_used: AtomicU64,
    /// How often the object was served.
    ///
    /// A relaxed atomic and no lock: the hit path must not take the
    /// tier's write lock (issue #418).
    hits: AtomicU64,
    /// Whether the object occupies its path's primary slot.
    is_primary: bool,
}

impl MemoryEntry {
    /// An entry for `digest`.
    fn new(digest: u128, stamp: EntryStamp, meta: (Vec<u8>, Vec<u8>), body: Bytes) -> Self {
        Self {
            digest,
            label: stamp.label,
            meta: RwLock::new(meta),
            body,
            referenced: AtomicBool::new(false),
            slot: AtomicU64::new(SLOT_NONE),
            created: stamp.created,
            fresh_until: AtomicU64::new(stamp.fresh_until),
            last_used: AtomicU64::new(stamp.created),
            hits: AtomicU64::new(0),
            is_primary: stamp.is_primary,
        }
    }

    /// The entry's metadata, deserialized.
    ///
    /// The metadata was serialized by this process, so it must decode;
    /// `None` means the entry is damaged or its lock is poisoned, and
    /// the caller treats it as a miss.
    ///
    /// The metadata is deserialized on **every** hit: `CacheMeta`
    /// cannot be cloned, so a parsed copy could not carry the
    /// provenance and the update time of the entry it stands for —
    /// see `docs/design/cache.md`.
    fn meta(&self) -> Option<CacheMeta> {
        let guard = self.meta.read().ok()?;
        CacheMeta::deserialize(&guard.0, &guard.1).ok()
    }

    /// Mark the entry as used.
    ///
    /// The eviction scan gives an entry that was used since the last
    /// look a second chance, and this is the bit that says so.
    ///
    /// The caller marks the entry when it is **served**: an entry
    /// whose metadata cannot be read is not served, and must not keep
    /// its bytes in the tier for ever.
    fn mark_used(&self) {
        self.referenced.store(true, Ordering::Relaxed);
        self.touch();
    }

    /// Record that the entry was served.
    ///
    /// The counter is a relaxed atomic: the hit path adds one
    /// increment and takes no lock (issue #418).
    fn record_hit(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Refresh the entry's last-use stamp, at most once a second.
    ///
    /// The stamp is what the catalog sorts by, and it is coarse on
    /// purpose: a hot key is read many times a second, and every one
    /// of them would write to the entry's cache line.
    fn touch(&self) {
        let now = now_secs();
        let last = self.last_used.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 1 {
            return;
        }
        self.last_used.store(now, Ordering::Relaxed);
    }
}

/// The memory tier: the objects the cache keeps in RAM.
///
/// The tier is **one map** from a digest to its entry, behind **one**
/// lock, and one **CLOCK ring** per size class (issue #333). A hit
/// takes the read lock and touches nothing but the map and the entry's
/// reference bit, so the readers of a hot asset never wait for each
/// other — and never for a writer either.
///
/// The tier is capped at its byte budget. When the cap is reached the
/// **largest** class is drained first: a small file earns its bytes
/// back far more often than a large one, so the large one is the first
/// to go (issue #259). Within a class the order is the CLOCK ring's,
/// which approximates a least-recently-used order.
struct MemoryTier {
    /// The tier's content: the index and the rings.
    state: RwLock<MemoryState>,
    /// The tier's byte budget.
    budget: u64,
    /// The biggest object the tier takes.
    ///
    /// The disk tier needs it: a body above it does not fit in
    /// memory and is streamed from the disk instead.
    max_object_size: u64,
    /// The tier's occupancy in bytes.
    bytes: AtomicU64,
    /// The number of objects the tier holds.
    entries: AtomicU64,
}

/// What the memory tier holds.
struct MemoryState {
    /// The index: a digest to its entry. One lookup serves a hit.
    entries: HashMap<u128, Arc<MemoryEntry>>,
    /// The ring of each size class, in the order of the classes.
    classes: Vec<MemoryClass>,
}

/// One size class of the memory tier.
struct MemoryClass {
    /// The biggest object this class takes.
    max_size: u64,
    /// The class's CLOCK ring.
    ring: ClassRing,
}

/// The CLOCK ring of a size class — the second-chance algorithm.
///
/// The ring is a list of slots, each holding the entry that occupies
/// it. A hit sets the entry's reference bit; the eviction walks the
/// ring from the hand, and an entry whose bit is set is given a
/// second chance (the bit is cleared and the walk moves on). A freed
/// slot goes to the free list and is reused, so the ring only grows
/// to the class's historical peak.
struct ClassRing {
    /// The slots of the ring. A free slot holds `None`.
    slots: Vec<Option<Arc<MemoryEntry>>>,
    /// The free slots, ready to be reused.
    free: Vec<usize>,
    /// The slot the eviction looks at next.
    hand: usize,
    /// The number of slots that hold an entry.
    len: usize,
}

impl ClassRing {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            hand: 0,
            len: 0,
        }
    }

    /// The slot a new entry takes.
    ///
    /// A freed slot is reused; the ring only grows when the class
    /// holds more entries than it ever did.
    fn allocate(&mut self) -> usize {
        match self.free.pop() {
            Some(slot) => slot,
            None => {
                self.slots.push(None);
                self.slots.len() - 1
            }
        }
    }

    /// Put an entry in the ring, in the slot it takes.
    fn put(&mut self, entry: Arc<MemoryEntry>) -> usize {
        let slot = self.allocate();
        self.slots[slot] = Some(entry);
        self.len += 1;
        slot
    }

    /// Free a slot.
    fn release(&mut self, slot: usize) {
        let Some(occupied) = self.slots.get_mut(slot) else {
            return;
        };
        if occupied.is_none() {
            return;
        }
        *occupied = None;
        self.free.push(slot);
        self.len -= 1;
    }

    /// The entry the ring evicts next.
    ///
    /// The walk starts at the hand and goes around the ring. An entry
    /// whose reference bit is set is given a second chance: the bit
    /// is cleared and the walk moves on. The first entry with a clear
    /// bit is the victim.
    ///
    /// The walk ends after two turns around the ring: the first turn
    /// clears the bit of every entry it meets, so the second turn
    /// finds one that is clear. The ring is compacted when it grows
    /// sparse, so a turn is over the entries the class holds and not
    /// over the slots it used to hold.
    fn victim(&mut self) -> Option<Arc<MemoryEntry>> {
        if self.len == 0 || self.slots.is_empty() {
            return None;
        }
        let limit = self.slots.len() * 2 + 2;
        for _ in 0..limit {
            let index = self.hand;
            self.hand = (self.hand + 1) % self.slots.len();
            let Some(entry) = self.slots[index].clone() else {
                continue;
            };
            if entry.referenced.swap(false, Ordering::Relaxed) {
                // The entry was used since the last look: it gets a
                // second chance.
                continue;
            }
            entry.slot.store(SLOT_NONE, Ordering::Relaxed);
            self.release(index);
            return Some(entry);
        }
        None
    }

    /// Whether the ring holds more free slots than occupied ones.
    ///
    /// A class that once held many entries keeps a long ring after
    /// they are gone, and the eviction would walk the empty slots one
    /// by one. The ring is compacted when it gets that sparse.
    fn is_sparse(&self) -> bool {
        self.len * 2 < self.slots.len()
    }

    /// Drop every entry the ring holds.
    fn clear(&mut self) {
        self.slots.clear();
        self.free.clear();
        self.hand = 0;
        self.len = 0;
    }
}

impl MemoryState {
    /// The class an object of this size belongs to.
    fn class_of(&self, size: u64) -> Option<usize> {
        self.classes.iter().position(|class| size <= class.max_size)
    }

    /// Put an entry in the ring of its class, and tell the entry
    /// where it sits.
    fn place(&mut self, index: usize, entry: Arc<MemoryEntry>) {
        let ring = &mut self.classes[index].ring;
        let slot = ring.put(entry.clone());
        entry.slot.store(pack_slot(index, slot), Ordering::Relaxed);
    }

    /// Take an entry out of the ring it sits in.
    fn unplace(&mut self, entry: &MemoryEntry) {
        // The swap makes the call idempotent: an entry that is
        // already out of a ring must not free a slot another entry
        // has taken since.
        let packed = entry.slot.swap(SLOT_NONE, Ordering::Relaxed);
        if packed == SLOT_NONE {
            return;
        }
        let index = slot_class(packed);
        let Some(class) = self.classes.get_mut(index) else {
            return;
        };
        class.ring.release(slot_index(packed));
        self.compact(index);
    }

    /// Drop the free slots of a class and renumber the entries that
    /// stay.
    ///
    /// The renumbering moves the entries, so their slot fields follow
    /// them: an entry always knows the slot it occupies. The cost is
    /// one pass over the entries that stay, and it is paid only when
    /// the ring has become sparse — so it is amortized over the
    /// releases that emptied it.
    fn compact(&mut self, index: usize) {
        let ring = &mut self.classes[index].ring;
        if !ring.is_sparse() {
            return;
        }
        let mut kept: Vec<Option<Arc<MemoryEntry>>> = Vec::with_capacity(ring.len);
        for entry in ring.slots.drain(..).flatten() {
            kept.push(Some(entry));
        }
        for (slot, entry) in kept.iter().enumerate() {
            if let Some(entry) = entry {
                entry.slot.store(pack_slot(index, slot), Ordering::Relaxed);
            }
        }
        ring.slots = kept;
        ring.free.clear();
        ring.hand = 0;
    }

    /// Drop the entry the eviction takes next: the **largest** class
    /// first, and within the class the one the CLOCK ring points at.
    fn evict_one(&mut self) -> Option<Arc<MemoryEntry>> {
        let count = self.classes.len();
        let mut victim = None;
        let mut index = 0;
        for (offset, class) in self.classes.iter_mut().rev().enumerate() {
            if let Some(entry) = class.ring.victim() {
                victim = Some(entry);
                index = count - 1 - offset;
                break;
            }
        }
        let victim = victim?;
        self.compact(index);
        // The entry leaves the index too: the ring is where the
        // eviction finds it, and the index is where the hits find it.
        self.entries.remove(&victim.digest);
        Some(victim)
    }
}

impl MemoryTier {
    /// Build the tier with its size classes.
    fn new(budget: u64, memory_max_object_size: u64) -> Self {
        let mut ceilings: Vec<u64> = SIZE_CLASSES
            .iter()
            .copied()
            .filter(|ceiling| *ceiling < memory_max_object_size)
            .collect();
        ceilings.push(memory_max_object_size.max(1));
        ceilings.dedup();
        let classes = ceilings
            .into_iter()
            .map(|max_size| MemoryClass {
                max_size,
                ring: ClassRing::new(),
            })
            .collect();
        Self {
            state: RwLock::new(MemoryState {
                entries: HashMap::new(),
                classes,
            }),
            budget,
            max_object_size: memory_max_object_size.max(1),
            bytes: AtomicU64::new(0),
            entries: AtomicU64::new(0),
        }
    }

    /// The biggest object the tier takes.
    fn max_object_size(&self) -> u64 {
        self.max_object_size
    }

    /// Whether an object of this size belongs in the memory tier.
    fn accepts(&self, size: u64) -> bool {
        let Ok(state) = self.state.read() else {
            return false;
        };
        state
            .classes
            .last()
            .is_some_and(|class| size <= class.max_size)
    }

    /// The tier's occupancy in bytes.
    fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// The number of objects the tier holds.
    fn entry_count(&self) -> u64 {
        self.entries.load(Ordering::Relaxed)
    }

    /// Look an object up.
    ///
    /// The hit takes the **read** lock: one hash lookup. It never
    /// waits for another hit, and it waits for a writer only for as
    /// long as that writer holds the lock.
    ///
    /// The hit does **not** mark the entry as used: the caller marks
    /// it once the entry is known to be servable — see
    /// [`MemoryEntry::mark_used`].
    fn get(&self, digest: u128) -> Option<Arc<MemoryEntry>> {
        let state = self.state.read().ok()?;
        let entry = state.entries.get(&digest)?;
        Some(entry.clone())
    }

    /// The entry for `digest`.
    ///
    /// An object that fits in the tier is stored in it; an object that
    /// does not is only handed back, and the caller serves it from
    /// there. The objects the tier had to drop to stay inside its
    /// budget come back as the second value: they are spilled to the
    /// disk tier.
    ///
    /// The entry is built here and not by the caller, so it belongs to
    /// exactly one digest: the index and the ring must never disagree
    /// about where an entry sits.
    fn entry(
        &self,
        digest: u128,
        stamp: EntryStamp,
        meta: (Vec<u8>, Vec<u8>),
        body: Bytes,
    ) -> (Arc<MemoryEntry>, Vec<SpilledEntry>) {
        let entry = Arc::new(MemoryEntry::new(digest, stamp, meta, body));
        let mut victims = Vec::new();
        {
            let Ok(mut state) = self.state.write() else {
                return (entry, Vec::new());
            };
            let size = entry.body.len() as u64;
            let Some(index) = state.class_of(size) else {
                return (entry, Vec::new());
            };

            // The entry that was under this digest leaves the tier: its
            // slot is freed and its bytes come off the counter.
            if let Some(old) = state.entries.remove(&digest) {
                state.unplace(&old);
                self.bytes
                    .fetch_sub(old.body.len() as u64, Ordering::Relaxed);
                self.entries.fetch_sub(1, Ordering::Relaxed);
            }
            state.place(index, entry.clone());
            state.entries.insert(digest, entry.clone());
            // The accounting happens **inside** the lock, next to the
            // write it describes. A `clear()` that empties the tier must
            // not be able to land between the two: the counters would
            // describe an entry that is no longer there, and the next
            // eviction would underflow them (issue #260).
            self.bytes.fetch_add(size, Ordering::Relaxed);
            self.entries.fetch_add(1, Ordering::Relaxed);

            // The tier is over its budget: the largest class goes first.
            while self.bytes() > self.budget {
                let Some(victim) = state.evict_one() else {
                    break;
                };
                self.bytes
                    .fetch_sub(victim.body.len() as u64, Ordering::Relaxed);
                self.entries.fetch_sub(1, Ordering::Relaxed);
                victims.push(victim);
            }
        }

        // The metadata of the victims is read **outside** the lock: the
        // clone of it is two allocations per victim, and a sweep that
        // drops a hundred entries must not keep the hits waiting for
        // all of them.
        let spilled = victims
            .into_iter()
            .map(|victim| {
                // The metadata may be unreadable — a poisoned lock. The
                // object was evicted either way; it just cannot be
                // spilled to the disk tier, where it would be
                // unreadable too.
                let meta = victim.meta.read().ok().map(|guard| guard.clone());
                SpilledEntry {
                    digest: victim.digest,
                    stamp: EntryStamp::new(
                        victim.label.clone(),
                        victim.created,
                        victim.fresh_until.load(Ordering::Relaxed),
                        victim.is_primary,
                    ),
                    hits: victim.hits.load(Ordering::Relaxed),
                    meta,
                    body: victim.body.clone(),
                }
            })
            .collect();
        (entry, spilled)
    }

    /// Store an object, returning the objects that had to be dropped
    /// to stay inside the budget.
    fn store(
        &self,
        digest: u128,
        stamp: EntryStamp,
        meta: (Vec<u8>, Vec<u8>),
        body: Bytes,
    ) -> Vec<SpilledEntry> {
        let (_entry, spilled) = self.entry(digest, stamp, meta, body);
        spilled
    }

    /// Remove an object.
    fn remove(&self, digest: u128) -> Option<Arc<MemoryEntry>> {
        let Ok(mut state) = self.state.write() else {
            return None;
        };
        let entry = state.entries.remove(&digest)?;
        state.unplace(&entry);
        self.bytes
            .fetch_sub(entry.body.len() as u64, Ordering::Relaxed);
        self.entries.fetch_sub(1, Ordering::Relaxed);
        Some(entry)
    }

    /// Rewrite an object's metadata in place.
    ///
    /// The freshness moves with the metadata: a revalidation gives the
    /// object a new fresh-until, and the catalog has to show it.
    fn update_meta(&self, digest: u128, meta: &(Vec<u8>, Vec<u8>), fresh_until: u64) -> bool {
        let Ok(state) = self.state.read() else {
            return false;
        };
        let Some(entry) = state.entries.get(&digest) else {
            return false;
        };
        let Ok(mut guard) = entry.meta.write() else {
            return false;
        };
        *guard = meta.clone();
        entry.fresh_until.store(fresh_until, Ordering::Relaxed);
        true
    }

    /// The tier's entries, as a snapshot.
    ///
    /// The read lock is held while the **handles** are cloned, and the
    /// handles are shared pointers: no text is copied while the lock
    /// is held, so the listing cannot slow a hit down (issue #418).
    fn snapshot(&self) -> Vec<TierEntry> {
        let Ok(state) = self.state.read() else {
            return Vec::new();
        };
        state
            .entries
            .iter()
            .map(|(digest, entry)| TierEntry {
                digest: *digest,
                label: entry.label.clone(),
                size: entry.body.len() as u64,
                created: entry.created,
                fresh_until: entry.fresh_until.load(Ordering::Relaxed),
                last_used: entry.last_used.load(Ordering::Relaxed),
                hits: entry.hits.load(Ordering::Relaxed),
                is_primary: entry.is_primary,
            })
            .collect()
    }

    /// Drop every object the tier holds.
    ///
    /// The index and the rings are emptied under the tier's **write**
    /// lock, and the counters are reset with them: an insert that
    /// starts after they are released sees an empty tier and accounts
    /// for itself (issue #260).
    fn clear(&self) {
        let Ok(mut state) = self.state.write() else {
            return;
        };
        state.entries.clear();
        for class in state.classes.iter_mut() {
            class.ring.clear();
        }
        self.bytes.store(0, Ordering::Relaxed);
        self.entries.store(0, Ordering::Relaxed);
    }
}

/// An object the memory tier dropped.
///
/// The size is not carried: the tier's counters were already adjusted
/// when the object was popped, under the lock that popped it.
struct SpilledEntry {
    digest: u128,
    /// The object's own address and its freshness — the disk tier
    /// persists them.
    stamp: EntryStamp,
    /// How often the object was served before it was spilled.
    ///
    /// The counter travels with the object: the disk tier is where a
    /// hot object ends up, and a hot object that loses its count on
    /// the way is the one the operator wants to see (issue #418).
    hits: u64,
    /// The serialized metadata, or `None` when it could not be read
    /// (a poisoned lock) — such an object cannot be spilled.
    meta: Option<(Vec<u8>, Vec<u8>)>,
    body: Bytes,
}

// ─────────────────────────────────────────────────────────────────
//  The disk tier
// ─────────────────────────────────────────────────────────────────

/// The disk tier: the objects that do not fit in memory, and the ones
/// the memory tier pushed out.
///
/// The tier survives a restart — an entry carries its freshness, so a
/// read after the restart finds it stale and revalidates it against
/// the origin.
///
/// An entry is **two files**: the body, which is written once and
/// never changed, and the metadata, which a revalidation rewrites on
/// its own. See `docs/design/cache.md`.
struct DiskTier {
    /// The cache directory. `None` when the directory could not be
    /// created: the tier is then off and the memory tier carries the
    /// cache alone.
    root: Option<PathBuf>,
    budget: u64,
    bytes: AtomicU64,
    entries: AtomicU64,
    index: RwLock<DiskIndex>,
}

/// What the disk tier holds for a key.
enum DiskEntry {
    /// The entry, with its metadata and its whole body: the body
    /// fits the memory tier, so the entry is promoted to it.
    Whole {
        meta: CacheMeta,
        internal: Vec<u8>,
        header: Vec<u8>,
        body: Vec<u8>,
        /// The object's own address.
        label: Arc<CacheEntryLabel>,
        /// When the object was created, in unix seconds.
        created: u64,
        /// When the object stays fresh until, in unix seconds.
        fresh_until: u64,
        /// Whether the object occupies its path's primary slot.
        is_primary: bool,
    },
    /// The entry's metadata; the body is too big for the memory tier
    /// and is streamed from the disk.
    Stream {
        meta: CacheMeta,
        body_len: u64,
        file: Arc<Mutex<fs::File>>,
    },
    /// There is no entry for the key.
    Missing,
    /// The entry could not be read and was deleted.
    Damaged,
}

/// What the disk tier knows about its files.
#[derive(Default)]
struct DiskIndex {
    entries: HashMap<String, Arc<DiskEntryRow>>,
    /// The eviction order: the largest file first, and the oldest
    /// within the same size.
    ///
    /// The digest is **part of the key**: two files of the same size
    /// that were last used in the same instant would otherwise share
    /// a key, and the second one would overwrite the first one's place
    /// in the order — leaving that file impossible to evict, and the
    /// tier free to grow past its budget.
    order: BTreeSet<(Reverse<u64>, u64, String)>,
}

/// One file of the disk tier.
///
/// The row is behind a shared pointer: the hit counter and the
/// last-use stamp are atomics inside it, so the hit path can record a
/// use without taking the index's write lock (issue #418).
struct DiskEntryRow {
    /// The bytes the file occupies.
    ///
    /// The file is the body **and** the metadata, so this is the
    /// tier's occupancy — what the budget and the eviction order
    /// count.
    size: u64,
    /// The bytes the object's body occupies.
    ///
    /// This is the object's own size: the metadata file is the
    /// tier's overhead, not the object's. The catalog shows this one
    /// (issue #418).
    body_size: u64,
    /// When the file was last used, in nanoseconds since the epoch.
    ///
    /// The stamp is written at most once a second: a hot key is read
    /// many times a second, and every one of them would take the
    /// index's write lock.
    last_used: AtomicU64,
    /// The object's own address.
    label: Arc<CacheEntryLabel>,
    /// When the object was created, in unix seconds.
    created: u64,
    /// When the object stays fresh until, in unix seconds.
    fresh_until: u64,
    /// Whether the object occupies its path's primary slot.
    is_primary: bool,
    /// How often the object was served.
    ///
    /// A relaxed atomic and no lock: the hit path must not take the
    /// index's write lock.
    hits: AtomicU64,
}

impl DiskIndex {
    /// Record a file, returning the entry it replaced.
    fn insert(&mut self, digest: String, row: DiskEntryRow) -> Option<Arc<DiskEntryRow>> {
        let row = Arc::new(row);
        let order_key = (
            Reverse(row.size),
            row.last_used.load(Ordering::Relaxed),
            digest.clone(),
        );
        let replaced = self.entries.insert(digest.clone(), row);
        if let Some(old) = &replaced {
            self.order.remove(&(
                Reverse(old.size),
                old.last_used.load(Ordering::Relaxed),
                digest.clone(),
            ));
        }
        self.order.insert(order_key);
        replaced
    }

    /// Forget a file, returning what it was.
    fn remove(&mut self, digest: &str) -> Option<Arc<DiskEntryRow>> {
        let old = self.entries.remove(digest)?;
        self.order.remove(&(
            Reverse(old.size),
            old.last_used.load(Ordering::Relaxed),
            digest.to_string(),
        ));
        Some(old)
    }

    /// Mark a file as used, so it is the last one evicted.
    fn touch(&mut self, digest: &str, last_used: u64) {
        let Some(entry) = self.entries.get(digest) else {
            return;
        };
        let size = entry.size;
        let old_used = entry.last_used.load(Ordering::Relaxed);
        self.order
            .remove(&(Reverse(size), old_used, digest.to_string()));
        entry.last_used.store(last_used, Ordering::Relaxed);
        self.order
            .insert((Reverse(size), last_used, digest.to_string()));
    }

    /// The file that is evicted next: the largest, and the oldest
    /// within the same size.
    fn victim(&self) -> Option<&str> {
        self.order
            .iter()
            .next()
            .map(|(_, _, digest)| digest.as_str())
    }
}

impl DiskTier {
    /// Open the tier, sweeping the leftovers of a killed write.
    fn open(root: &Path, budget: u64) -> Self {
        if let Err(e) = fs::create_dir_all(root) {
            error!(
                "cache: cannot create the cache directory {}: {e} — the disk tier is off",
                root.display()
            );
            return Self {
                root: None,
                budget,
                bytes: AtomicU64::new(0),
                entries: AtomicU64::new(0),
                index: RwLock::new(DiskIndex::default()),
            };
        }
        let tier = Self {
            root: Some(root.to_path_buf()),
            budget,
            bytes: AtomicU64::new(0),
            entries: AtomicU64::new(0),
            index: RwLock::new(DiskIndex::default()),
        };
        tier.sweep();
        tier.enforce_budget();
        tier
    }

    /// Walk the cache directory: remove the leftovers of a killed
    /// write, discard the entries of the old format and take account
    /// of the entries that survived.
    ///
    /// An entry is a **pair** of files — the metadata and the body.
    /// A file without its partner is the leftover of a write that was
    /// killed, and it is deleted.
    ///
    /// The sweep may race with the **other generation** of the
    /// gateway: during a handover two generations share the cache
    /// directory, and the incoming one sweeps what the outgoing one
    /// is writing. The worst that can happen is a lost entry — the
    /// next read of it is a miss, never an error.
    fn sweep(&self) {
        let Some(root) = self.root.as_ref() else {
            return;
        };
        let Ok(shards) = fs::read_dir(root) else {
            return;
        };
        // One timestamp for the whole sweep: the files it finds were
        // all there when the tier opened, and one stamp keeps the
        // order's tie-break deterministic.
        let opened = now_nanos();
        for shard in shards.flatten() {
            let path = shard.path();
            if !path.is_dir() {
                // A file in the cache root is not an entry: the
                // tier's files live in a shard directory, and this
                // one could neither be read nor removed through
                // `path_for`. The only thing worth doing with it is
                // removing the leftover of a killed write.
                let name = shard.file_name().to_string_lossy().into_owned();
                self.remove_leftover(&path, &name);
                continue;
            }
            self.sweep_shard(&path, opened);
        }
    }

    /// Take account of the files of one shard.
    ///
    /// A `.meta` file and a `.body` file of the same digest are one
    /// entry; either of them alone is the leftover of a write that
    /// was killed.
    ///
    /// A `.meta` file of a **previous format** is discarded with its
    /// body: the label has to survive a restart, and an entry of the
    /// old format has no address — the same precedent as the change
    /// from the `.bin` format (issue #418).
    fn sweep_shard(&self, shard: &Path, opened: u64) {
        let Ok(files) = fs::read_dir(shard) else {
            return;
        };
        let mut metas: HashMap<String, PathBuf> = HashMap::new();
        let mut bodies: HashMap<String, PathBuf> = HashMap::new();
        for file in files.flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            let path = file.path();
            if name.ends_with(".tmp") {
                // A write that never reached its rename: not an entry.
                self.remove_leftover(&path, &name);
                continue;
            }
            if name.ends_with(".bin") {
                // The old format: the metadata and the body in one
                // file. It is discarded, not read — the upgrade
                // starts with a cold disk cache, and no request is
                // answered from a file the gateway does not
                // understand (issue #334).
                self.remove_leftover(&path, &name);
                continue;
            }
            if let Some(digest) = name.strip_suffix(".meta")
                && is_digest(digest)
            {
                metas.insert(digest.to_string(), path);
                continue;
            }
            if let Some(digest) = name.strip_suffix(".body")
                && is_digest(digest)
            {
                bodies.insert(digest.to_string(), path);
            }
        }
        for (digest, meta_path) in &metas {
            let Some(body_path) = bodies.get(digest) else {
                // The body never landed: the entry is not there.
                self.remove_entry_file(meta_path);
                continue;
            };
            // The header is a bounded prefix: the fixed header and
            // the label. The pingora blocks are never parsed by the
            // sweep — it has no use for them.
            let Some(header) = read_meta_header(meta_path) else {
                // A file of a format this gateway does not know: the
                // pair is discarded.
                self.remove_entry_file(meta_path);
                self.remove_entry_file(body_path);
                continue;
            };
            let Ok(meta) = fs::metadata(meta_path) else {
                continue;
            };
            let Ok(body) = fs::metadata(body_path) else {
                continue;
            };
            self.index_entry(
                digest.clone(),
                DiskEntryRow {
                    size: meta.len() + body.len(),
                    body_size: body.len(),
                    last_used: AtomicU64::new(opened),
                    label: Arc::new(header.label),
                    created: header.created,
                    fresh_until: header.fresh_until,
                    is_primary: header.is_primary,
                    hits: AtomicU64::new(0),
                },
            );
        }
        for (digest, body_path) in &bodies {
            if !metas.contains_key(digest) {
                // The metadata never landed: the entry is not there.
                self.remove_entry_file(body_path);
            }
        }
    }

    /// Delete a file the tier does not need: the leftover of a write
    /// that was killed, or an entry of the old format.
    ///
    /// Only the names the tier writes are removed. The cache
    /// directory may hold other files — the operator's own, or
    /// another component's — and the tier does not own them.
    fn remove_leftover(&self, path: &Path, name: &str) {
        if !name.ends_with(".tmp") && !name.ends_with(".bin") {
            return;
        }
        if let Err(e) = fs::remove_file(path) {
            debug!("cache: cannot remove the leftover {}: {e}", path.display());
        } else {
            debug!("cache: removed the leftover {name}");
        }
    }

    /// Delete one file of an entry that is not there.
    ///
    /// The file is one of the tier's own — a `<digest>.meta` or a
    /// `<digest>.body` — so it is removed whatever its name says.
    fn remove_entry_file(&self, path: &Path) {
        if let Err(e) = fs::remove_file(path) {
            debug!("cache: cannot remove {}: {e}", path.display());
        }
    }

    /// The tier's occupancy in bytes.
    fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// The number of files the tier holds.
    fn entry_count(&self) -> u64 {
        self.entries.load(Ordering::Relaxed)
    }

    /// Read the index.
    fn read_index(&self) -> Option<RwLockReadGuard<'_, DiskIndex>> {
        self.index.read().ok()
    }

    /// Write the index.
    fn write_index(&self) -> Option<RwLockWriteGuard<'_, DiskIndex>> {
        self.index.write().ok()
    }

    /// Whether the tier holds a file for this digest.
    ///
    /// The answer comes from the index, so a key the tier does not
    /// hold costs no I/O — the caller can skip the disk read
    /// entirely.
    fn contains(&self, digest: &str) -> bool {
        let Some(index) = self.read_index() else {
            return false;
        };
        index.entries.contains_key(digest)
    }

    /// Record a file in the index.
    fn index_entry(&self, digest: String, row: DiskEntryRow) {
        let Some(mut index) = self.write_index() else {
            return;
        };
        let size = row.size;
        // The object's hit count never goes down: a revalidation does
        // not un-serve the object, and a spill carries the count the
        // memory tier accumulated (issue #418).
        let hits = index
            .entries
            .get(&digest)
            .map(|old| old.hits.load(Ordering::Relaxed))
            .unwrap_or(0)
            + row.hits.load(Ordering::Relaxed);
        row.hits.store(hits, Ordering::Relaxed);
        if let Some(old) = index.insert(digest, row) {
            self.bytes.fetch_sub(old.size, Ordering::Relaxed);
            self.entries.fetch_sub(1, Ordering::Relaxed);
        }
        self.bytes.fetch_add(size, Ordering::Relaxed);
        self.entries.fetch_add(1, Ordering::Relaxed);
    }

    /// Forget a file.
    fn forget(&self, digest: &str) -> Option<Arc<DiskEntryRow>> {
        let mut index = self.write_index()?;
        let old = index.remove(digest)?;
        self.bytes.fetch_sub(old.size, Ordering::Relaxed);
        self.entries.fetch_sub(1, Ordering::Relaxed);
        Some(old)
    }

    /// Record a use of the file: the hit counter goes up, and the
    /// eviction order's stamp is refreshed.
    ///
    /// The counter is a relaxed atomic inside the row, so the hit
    /// path adds one increment and takes no lock. The stamp is
    /// written at most once a second: the reader checks it under the
    /// read lock and only takes the write lock when it is old enough.
    fn record_use(&self, digest: &str) {
        let now = now_nanos();
        {
            let Some(index) = self.read_index() else {
                return;
            };
            let Some(entry) = index.entries.get(digest) else {
                return;
            };
            entry.hits.fetch_add(1, Ordering::Relaxed);
            if now.saturating_sub(entry.last_used.load(Ordering::Relaxed))
                < TOUCH_INTERVAL.as_nanos() as u64
            {
                return;
            }
        }
        let Some(mut index) = self.write_index() else {
            return;
        };
        index.touch(digest, now);
    }

    /// The tier's entries, as a snapshot.
    ///
    /// The read lock is held while the **handles** are cloned, and the
    /// handles are shared pointers: no text is copied while the lock
    /// is held, so the listing cannot slow a hit down (issue #418).
    fn snapshot(&self) -> Vec<TierEntry> {
        let Some(index) = self.read_index() else {
            return Vec::new();
        };
        index
            .entries
            .iter()
            .filter_map(|(digest, row)| {
                let value = u128::from_str_radix(digest, 16).ok()?;
                Some(TierEntry {
                    digest: value,
                    label: row.label.clone(),
                    // The object's own size: the metadata file is the
                    // tier's overhead, not the object's.
                    size: row.body_size,
                    created: row.created,
                    fresh_until: row.fresh_until,
                    last_used: nanos_to_secs(row.last_used.load(Ordering::Relaxed)),
                    hits: row.hits.load(Ordering::Relaxed),
                    is_primary: row.is_primary,
                })
            })
            .collect()
    }

    /// Read an entry.
    ///
    /// The metadata is read first: it says how big the body is. A body
    /// that fits the memory tier is read whole, and the entry is
    /// promoted to it; a bigger one is left on the disk and streamed
    /// from there.
    ///
    /// A file that cannot be read — a damaged one, or one of a format
    /// this gateway does not know — is **deleted** here, in the same
    /// block as the read, so the cache heals itself.
    fn read(&self, digest: &str, memory_max: u64) -> DiskEntry {
        if !is_digest(digest) {
            return DiskEntry::Missing;
        }
        let Some(root) = self.root.as_ref() else {
            return DiskEntry::Missing;
        };
        let Ok(bytes) = fs::read(meta_path_for(root, digest)) else {
            return DiskEntry::Missing;
        };
        let Some(decoded) = decode_meta(&bytes) else {
            self.remove(digest);
            return DiskEntry::Damaged;
        };
        let Ok(meta) = CacheMeta::deserialize(&decoded.internal, &decoded.header_block) else {
            self.remove(digest);
            return DiskEntry::Damaged;
        };
        // The entry was served: the counter goes up and the eviction
        // order's stamp is refreshed.
        self.record_use(digest);
        let body_len = decoded.header.body_len;
        if body_len <= memory_max {
            // The body fits the memory tier: read it whole.
            let Ok(body) = fs::read(body_path_for(root, digest)) else {
                self.remove(digest);
                return DiskEntry::Damaged;
            };
            // The body must be as long as the metadata says: a body
            // that is shorter would be served under the stored
            // `Content-Length`, and the client would wait for bytes
            // that never come.
            if body.len() as u64 != body_len {
                self.remove(digest);
                return DiskEntry::Damaged;
            }
            return DiskEntry::Whole {
                meta,
                internal: decoded.internal,
                header: decoded.header_block,
                body,
                label: Arc::new(decoded.header.label),
                created: decoded.header.created,
                fresh_until: decoded.header.fresh_until,
                is_primary: decoded.header.is_primary,
            };
        }
        // The body is too big for the memory tier: it is streamed
        // from the disk, in chunks.
        let Ok(file) = fs::File::open(body_path_for(root, digest)) else {
            self.remove(digest);
            return DiskEntry::Damaged;
        };
        let Ok(stat) = file.metadata() else {
            self.remove(digest);
            return DiskEntry::Damaged;
        };
        // The same check as above, on the file the chunks come from.
        if stat.len() != body_len {
            self.remove(digest);
            return DiskEntry::Damaged;
        }
        DiskEntry::Stream {
            meta,
            body_len,
            file: Arc::new(Mutex::new(file)),
        }
    }

    /// Write an entry.
    ///
    /// The body and the metadata are **two files**. The body is
    /// written first: the metadata that names it appears only after
    /// the body is complete, so a reader never sees half an entry.
    /// Both writes go to a temporary file that is renamed into place.
    fn put(
        &self,
        digest: &str,
        stamp: &EntryStamp,
        hits: u64,
        meta: &(Vec<u8>, Vec<u8>),
        body: &[u8],
    ) -> Result<()> {
        let Some(root) = self.root.as_ref() else {
            // The disk tier is off: the entry is simply not stored.
            return Ok(());
        };
        if !is_digest(digest) {
            return Error::e_explain(
                ErrorType::InternalError,
                "cache: refusing to write an entry under a malformed name",
            );
        }
        let dir = root.join(&digest[..2]);
        if let Err(e) = fs::create_dir_all(&dir) {
            return Error::e_explain(
                ErrorType::FileCreateError,
                format!("cache: cannot create {}: {e}", dir.display()),
            );
        }
        let body_size = self.write_file(&dir, &format!("{digest}.body"), body)?;
        // The metadata names the body: it is written after it.
        let encoded = encode_meta(
            &stamp.label,
            stamp.created,
            stamp.fresh_until,
            stamp.is_primary,
            meta,
            body_size as u64,
        );
        let meta_size = self.write_file(&dir, &format!("{digest}.meta"), &encoded)?;
        self.index_entry(
            digest.to_string(),
            DiskEntryRow {
                size: body_size + meta_size,
                body_size: body_size as u64,
                last_used: AtomicU64::new(now_nanos()),
                label: stamp.label.clone(),
                created: stamp.created,
                fresh_until: stamp.fresh_until,
                is_primary: stamp.is_primary,
                hits: AtomicU64::new(hits),
            },
        );
        self.enforce_budget();
        Ok(())
    }

    /// Write a file of an entry: to a temporary file that is renamed
    /// into place.
    fn write_file(&self, dir: &Path, name: &str, bytes: &[u8]) -> Result<u64> {
        let temporary = dir.join(format!("{name}.tmp"));
        let target = dir.join(name);
        let written = match write_bytes(&temporary, bytes) {
            Ok(written) => written,
            Err(e) => {
                let _ = fs::remove_file(&temporary);
                return Error::e_explain(
                    ErrorType::FileWriteError,
                    format!("cache: cannot write {}: {e}", temporary.display()),
                );
            }
        };
        if let Err(e) = fs::rename(&temporary, &target) {
            let _ = fs::remove_file(&temporary);
            return Error::e_explain(
                ErrorType::FileWriteError,
                format!("cache: cannot publish {}: {e}", target.display()),
            );
        }
        Ok(written)
    }

    /// Rewrite an entry's metadata, keeping its body.
    ///
    /// The body is not read and not written: the revalidation of a
    /// big object must not cost a copy of it. The old metadata says
    /// how big the body is — the new metadata says the same.
    ///
    /// The **label** is kept: the rewrite reads the entry's header and
    /// writes it back with the new pingora blocks and the new
    /// freshness. An entry that lost its address could not be listed
    /// any more (issue #418).
    fn rewrite_meta(
        &self,
        digest: &str,
        meta: &(Vec<u8>, Vec<u8>),
        fresh_until: u64,
    ) -> Result<bool> {
        let Some(root) = self.root.as_ref() else {
            return Ok(false);
        };
        if !is_digest(digest) {
            return Ok(false);
        }
        let Some(header) = read_meta_header(&meta_path_for(root, digest)) else {
            return Ok(false);
        };
        // The body must be there: an entry whose body was removed is
        // not revalidated, it is dropped.
        let Ok(body) = fs::metadata(body_path_for(root, digest)) else {
            return Ok(false);
        };
        let dir = root.join(&digest[..2]);
        let encoded = encode_meta(
            &header.label,
            header.created,
            fresh_until,
            header.is_primary,
            meta,
            body.len(),
        );
        let meta_size = self.write_file(&dir, &format!("{digest}.meta"), &encoded)?;
        self.index_entry(
            digest.to_string(),
            DiskEntryRow {
                size: body.len() + meta_size,
                body_size: body.len(),
                last_used: AtomicU64::new(now_nanos()),
                label: Arc::new(header.label),
                created: header.created,
                fresh_until,
                is_primary: header.is_primary,
                hits: AtomicU64::new(0),
            },
        );
        self.enforce_budget();
        Ok(true)
    }

    /// Delete an entry: both of its files.
    ///
    /// The answer is the entry's size when the tier held it, and
    /// `None` when it did not: the caller counts the objects it
    /// removed, and an object that is already gone is not one of them.
    fn remove(&self, digest: &str) -> Option<u64> {
        if !is_digest(digest) {
            return None;
        }
        let root = self.root.as_ref()?;
        let mut deleted = false;
        for path in [meta_path_for(root, digest), body_path_for(root, digest)] {
            match fs::remove_file(&path) {
                Ok(()) => deleted = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    debug!("cache: cannot delete {}: {e}", path.display());
                }
            }
        }
        let row = self.forget(digest);
        match (deleted, row) {
            (true, Some(row)) => Some(row.body_size),
            (true, None) => Some(0),
            (false, Some(row)) => Some(row.body_size),
            (false, None) => None,
        }
    }

    /// Drop the biggest files until the tier is inside its budget.
    fn enforce_budget(&self) {
        while self.bytes() > self.budget {
            let victim = {
                let Some(index) = self.read_index() else {
                    break;
                };
                index.victim().map(|digest| digest.to_string())
            };
            let Some(victim) = victim else { break };
            self.remove(&victim);
        }
    }

    /// Delete every file the tier holds (issue #260).
    ///
    /// The index is **swapped out first** and the files are deleted
    /// afterwards. An entry written while the deletion runs is not in
    /// the old index: its file survives and its index row survives
    /// with it. An entry written before the swap is in the old index:
    /// its file is deleted and it is not served any more — a race the
    /// request that wrote it cannot tell, because it was answered
    /// anyway.
    ///
    /// A file that cannot be deleted is **skipped and logged**: the
    /// rest of the cache is still emptied, and the request path is
    /// not affected. The entry is not served any more — the index no
    /// longer knows it. It comes back when the process restarts and
    /// the startup sweep adopts the file (see [`Self::sweep`]).
    fn clear(&self) {
        let Some(root) = self.root.as_ref() else {
            // The disk tier is off: there is nothing to delete, and
            // the index is empty anyway.
            return;
        };
        let old = {
            let Some(mut index) = self.write_index() else {
                return;
            };
            let old = std::mem::take(&mut *index);
            // The counters are reset with the index: an entry stored
            // after the swap accounts for itself on top of them.
            self.bytes.store(0, Ordering::Relaxed);
            self.entries.store(0, Ordering::Relaxed);
            old
        };
        let mut failed = 0usize;
        for digest in old.entries.keys() {
            for path in [meta_path_for(root, digest), body_path_for(root, digest)] {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => {
                        failed += 1;
                        warn!(
                            "cache: cannot delete the entry {}: the file is still there",
                            digest
                        );
                    }
                }
            }
        }
        if failed > 0 {
            warn!(
                "cache: {failed} of {} files could not be deleted",
                old.entries.len()
            );
        }
    }
}

/// The header of an entry's metadata file.
///
/// The header carries what the operator reads and what the startup
/// sweep needs: the object's **address**, the length of the body, the
/// creation time and the fresh-until time. The two pingora blocks
/// follow it, unchanged (issue #418).
#[derive(Debug, Clone)]
struct MetaHeader {
    /// The object's address.
    label: CacheEntryLabel,
    /// The length of the body.
    body_len: u64,
    /// When the object was created, in unix seconds.
    created: u64,
    /// When the object stays fresh until, in unix seconds.
    fresh_until: u64,
    /// Whether the object occupies its path's primary slot.
    is_primary: bool,
}

/// An entry's metadata file, decoded.
struct DecodedMeta {
    /// The header.
    header: MetaHeader,
    /// pingora's internal metadata block.
    internal: Vec<u8>,
    /// pingora's response-header block.
    header_block: Vec<u8>,
}

/// The bytes of an entry's metadata file.
///
/// The layout is the magic, the version, the flags, the label's
/// length, the length of the body, the creation time, the fresh-until
/// time, the two metadata lengths, the label and the two pingora
/// blocks. The label sits at the front, so the startup sweep reads a
/// bounded prefix and never parses the pingora blocks.
fn encode_meta(
    label: &CacheEntryLabel,
    created: u64,
    fresh_until: u64,
    is_primary: bool,
    meta: &(Vec<u8>, Vec<u8>),
    body_len: u64,
) -> Vec<u8> {
    let label_bytes = encode_label(label);
    let mut out =
        Vec::with_capacity(META_HEADER_LEN + label_bytes.len() + meta.0.len() + meta.1.len());
    out.extend_from_slice(&META_MAGIC);
    out.push(META_VERSION);
    out.push(if is_primary { META_FLAG_PRIMARY } else { 0 });
    out.extend_from_slice(&(label_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(&created.to_le_bytes());
    out.extend_from_slice(&fresh_until.to_le_bytes());
    out.extend_from_slice(&(meta.0.len() as u32).to_le_bytes());
    out.extend_from_slice(&(meta.1.len() as u32).to_le_bytes());
    out.extend_from_slice(&label_bytes);
    out.extend_from_slice(&meta.0);
    out.extend_from_slice(&meta.1);
    out
}

/// The bytes of an entry's label.
///
/// The three components are length-prefixed, so no separator can be
/// ambiguous: a path may hold any byte a URL may hold.
fn encode_label(label: &CacheEntryLabel) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        LABEL_HEADER_LEN + label.host.len() + label.path.len() + label.encoding.len(),
    );
    out.extend_from_slice(&(label.host.len() as u32).to_le_bytes());
    out.extend_from_slice(&(label.path.len() as u32).to_le_bytes());
    out.extend_from_slice(&(label.encoding.len() as u32).to_le_bytes());
    out.extend_from_slice(label.host.as_bytes());
    out.extend_from_slice(label.path.as_bytes());
    out.extend_from_slice(label.encoding.as_bytes());
    out
}

/// The label in a label block.
///
/// `None` when the block is too short or does not hold valid UTF-8.
fn decode_label(bytes: &[u8]) -> Option<CacheEntryLabel> {
    if bytes.len() < LABEL_HEADER_LEN {
        return None;
    }
    let host_len = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
    let path_len = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let encoding_len = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
    // The lengths come out of the file: their sum must not overflow,
    // or the slices below would panic on a corrupt entry.
    let head = LABEL_HEADER_LEN
        .checked_add(host_len)?
        .checked_add(path_len)?
        .checked_add(encoding_len)?;
    if bytes.len() < head {
        return None;
    }
    let host_end = LABEL_HEADER_LEN + host_len;
    let path_end = host_end + path_len;
    let host = std::str::from_utf8(&bytes[LABEL_HEADER_LEN..host_end]).ok()?;
    let path = std::str::from_utf8(&bytes[host_end..path_end]).ok()?;
    let encoding = std::str::from_utf8(&bytes[path_end..head]).ok()?;
    Some(CacheEntryLabel::new(host, path, encoding))
}

/// The header of an entry's metadata file, read from the file itself.
///
/// The read is a **bounded prefix**: the fixed header and the label.
/// The pingora blocks are not read and not parsed — the sweep has no
/// use for them, and a file of the previous format is rejected by the
/// magic before anything is allocated for it.
fn read_meta_header(path: &Path) -> Option<MetaHeader> {
    let mut file = fs::File::open(path).ok()?;
    let mut fixed = [0u8; META_HEADER_LEN];
    file.read_exact(&mut fixed).ok()?;
    if fixed[..4] != META_MAGIC || fixed[4] != META_VERSION {
        return None;
    }
    let flags = fixed[5];
    let label_len = u32::from_le_bytes(fixed[6..10].try_into().ok()?) as usize;
    if label_len > MAX_LABEL_LEN {
        return None;
    }
    let body_len = u64::from_le_bytes(fixed[10..18].try_into().ok()?);
    let created = u64::from_le_bytes(fixed[18..26].try_into().ok()?);
    let fresh_until = u64::from_le_bytes(fixed[26..34].try_into().ok()?);
    let mut label_bytes = vec![0u8; label_len];
    file.read_exact(&mut label_bytes).ok()?;
    let label = decode_label(&label_bytes)?;
    Some(MetaHeader {
        label,
        body_len,
        created,
        fresh_until,
        is_primary: flags & META_FLAG_PRIMARY != 0,
    })
}

/// The metadata of an entry, read from its metadata file.
///
/// `None` when the file is not one of ours: the magic is wrong, the
/// version is one we do not know, the header is too short, or the
/// blocks do not fit in it.
fn decode_meta(bytes: &[u8]) -> Option<DecodedMeta> {
    if bytes.len() < META_HEADER_LEN || bytes[..4] != META_MAGIC || bytes[4] != META_VERSION {
        return None;
    }
    let flags = bytes[5];
    let label_len = u32::from_le_bytes(bytes[6..10].try_into().ok()?) as usize;
    let body_len = u64::from_le_bytes(bytes[10..18].try_into().ok()?);
    let created = u64::from_le_bytes(bytes[18..26].try_into().ok()?);
    let fresh_until = u64::from_le_bytes(bytes[26..34].try_into().ok()?);
    let internal_len = u32::from_le_bytes(bytes[34..38].try_into().ok()?) as usize;
    let header_len = u32::from_le_bytes(bytes[38..42].try_into().ok()?) as usize;
    // The lengths come out of the file: their sum must not overflow,
    // or the slices below would panic on a corrupt entry.
    let label_end = META_HEADER_LEN.checked_add(label_len)?;
    let head = label_end
        .checked_add(internal_len)?
        .checked_add(header_len)?;
    if bytes.len() < head {
        return None;
    }
    let label = decode_label(&bytes[META_HEADER_LEN..label_end])?;
    let internal = bytes[label_end..label_end + internal_len].to_vec();
    let header_block = bytes[label_end + internal_len..head].to_vec();
    Some(DecodedMeta {
        header: MetaHeader {
            label,
            body_len,
            created,
            fresh_until,
            is_primary: flags & META_FLAG_PRIMARY != 0,
        },
        internal,
        header_block,
    })
}

/// Write bytes to a file.
fn write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<u64> {
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    Ok(bytes.len() as u64)
}

/// The path of an entry's metadata file.
fn meta_path_for(root: &Path, digest: &str) -> PathBuf {
    root.join(&digest[..2]).join(format!("{digest}.meta"))
}

/// The path of an entry's body file.
fn body_path_for(root: &Path, digest: &str) -> PathBuf {
    root.join(&digest[..2]).join(format!("{digest}.body"))
}

/// Whether a name is a well-formed digest.
fn is_digest(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The digests, without the repeats.
///
/// An object that sits in both tiers is listed twice by the two
/// snapshots; it is one object, and it is removed once.
fn dedup_digests(digests: Vec<u128>) -> Vec<u128> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(digests.len());
    for digest in digests {
        if seen.insert(digest) {
            out.push(digest);
        }
    }
    out
}

/// The current time in nanoseconds since the epoch.
///
/// The disk tier's eviction order breaks a tie between two files of
/// the same size by when they were last used, and a second is too
/// coarse for that: two files written in the same second would share
/// a place in the order.
fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// The current time in unix seconds.
///
/// The catalog shows the age and the freshness of an object, and a
/// second is the resolution an operator reads them at.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The unix seconds a nanosecond stamp names.
fn nanos_to_secs(nanos: u64) -> u64 {
    nanos / 1_000_000_000
}

/// The unix seconds a time names.
fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ─────────────────────────────────────────────────────────────────
//  The hit and miss handlers
// ─────────────────────────────────────────────────────────────────

/// A cache hit: the stored body, served once.
///
/// The body is either in memory — and served in one piece — or on the
/// disk, and served in chunks.
enum EdgeHitHandler {
    /// The body is in memory.
    Memory(MemoryHit),
    /// The body is on the disk.
    Disk(DiskHit),
}

/// A hit whose body is in memory.
struct MemoryHit {
    /// The stored body. The handler holds a **view** of the tier's
    /// buffer, not a copy of it.
    body: Bytes,
    range_start: usize,
    range_end: usize,
    done: bool,
}

impl MemoryHit {
    fn new(entry: Arc<MemoryEntry>) -> Self {
        let len = entry.body.len();
        Self {
            body: entry.body.clone(),
            range_start: 0,
            range_end: len,
            done: false,
        }
    }

    async fn read_body(&mut self) -> Result<Option<Bytes>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        // A **view** of the stored body: the bytes the client
        // receives are the bytes the tier holds, and the copy of the
        // body is gone (issue #333).
        Ok(Some(self.body.slice(self.range_start..self.range_end)))
    }

    fn seek(&mut self, start: usize, end: Option<usize>) -> Result<()> {
        if start >= self.body.len() {
            return Error::e_explain(
                ErrorType::InternalError,
                format!("cache: seek start {start} is past the end of the body"),
            );
        }
        self.range_start = start;
        self.range_end = match end {
            Some(end) => end.min(self.body.len()),
            None => self.body.len(),
        };
        self.done = false;
        Ok(())
    }

    fn len(&self) -> usize {
        self.body.len()
    }
}

/// A hit whose body is on the disk.
///
/// The body is read in chunks: an object that does not fit the
/// memory tier is never held in memory whole, and the first chunk
/// reaches the client while the rest is still being read.
struct DiskHit {
    /// The body file, open for reading.
    ///
    /// The handle is behind a lock because the read runs on the
    /// blocking pool: the closure that does the read has to own the
    /// file, and the handler keeps it for the next chunk.
    file: Arc<Mutex<fs::File>>,
    /// The size of the body.
    len: usize,
    range_start: usize,
    range_end: usize,
    /// Where the next chunk starts.
    pos: usize,
}

impl DiskHit {
    fn new(file: Arc<Mutex<fs::File>>, body_len: u64) -> Self {
        let len = usize::try_from(body_len).unwrap_or(usize::MAX);
        Self {
            file,
            len,
            range_start: 0,
            range_end: len,
            pos: 0,
        }
    }

    async fn read_body(&mut self) -> Result<Option<Bytes>> {
        if self.pos >= self.range_end {
            return Ok(None);
        }
        let want = (self.range_end - self.pos).min(BODY_CHUNK);
        let file = self.file.clone();
        let pos = self.pos;
        // The read is blocking I/O: it runs on the blocking pool, so
        // a slow disk does not stall the worker that is serving the
        // other requests.
        let outcome = tokio::task::spawn_blocking(move || {
            let mut file = file
                .lock()
                .map_err(|_| io::Error::other("the cache file's lock was poisoned"))?;
            file.seek(SeekFrom::Start(pos as u64))?;
            let mut buffer = vec![0u8; want];
            let read = file.read(&mut buffer)?;
            buffer.truncate(read);
            Ok::<Bytes, io::Error>(Bytes::from(buffer))
        })
        .await;
        match outcome {
            Ok(Ok(bytes)) => {
                if bytes.is_empty() {
                    // The file ended before the metadata said it
                    // would. The client must not be given a
                    // truncated body under the stored
                    // `Content-Length`: the read fails instead.
                    return Error::e_explain(
                        ErrorType::FileReadError,
                        "cache: the body of the entry ended before its length",
                    );
                }
                self.pos += bytes.len();
                Ok(Some(bytes))
            }
            Ok(Err(e)) => Error::e_explain(
                ErrorType::FileReadError,
                format!("cache: cannot read the body of the entry: {e}"),
            ),
            Err(e) => Error::e_explain(
                ErrorType::InternalError,
                format!("cache: the cache reader died: {e}"),
            ),
        }
    }

    fn seek(&mut self, start: usize, end: Option<usize>) -> Result<()> {
        if start >= self.len {
            return Error::e_explain(
                ErrorType::InternalError,
                format!("cache: seek start {start} is past the end of the body"),
            );
        }
        self.range_start = start;
        self.range_end = match end {
            Some(end) => end.min(self.len),
            None => self.len,
        };
        self.pos = self.range_start;
        Ok(())
    }

    fn len(&self) -> usize {
        self.len
    }
}

#[async_trait]
impl HandleHit for EdgeHitHandler {
    async fn read_body(&mut self) -> Result<Option<Bytes>> {
        match self {
            EdgeHitHandler::Memory(hit) => hit.read_body().await,
            EdgeHitHandler::Disk(hit) => hit.read_body().await,
        }
    }

    async fn finish(
        self: Box<Self>,
        _storage: &'static (dyn Storage + Sync),
        _key: &CacheKey,
        _trace: &SpanHandle,
    ) -> Result<()> {
        Ok(())
    }

    fn can_seek(&self) -> bool {
        true
    }

    fn seek(&mut self, start: usize, end: Option<usize>) -> Result<()> {
        match self {
            EdgeHitHandler::Memory(hit) => hit.seek(start, end),
            EdgeHitHandler::Disk(hit) => hit.seek(start, end),
        }
    }

    fn get_eviction_weight(&self) -> usize {
        match self {
            EdgeHitHandler::Memory(hit) => hit.len(),
            EdgeHitHandler::Disk(hit) => hit.len(),
        }
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }

    fn as_any_mut(&mut self) -> &mut (dyn Any + Send + Sync) {
        self
    }
}

/// A cache miss: the body that is being stored.
struct EdgeMissHandler {
    storage: &'static EdgeCacheStorage,
    digest: u128,
    /// The object's own address and its freshness.
    stamp: EntryStamp,
    meta: (Vec<u8>, Vec<u8>),
    body: Vec<u8>,
    max_size: usize,
}

#[async_trait]
impl HandleMiss for EdgeMissHandler {
    async fn write_body(&mut self, data: Bytes, _eof: bool) -> Result<()> {
        if self.body.len() + data.len() > self.max_size {
            return Error::e_explain(
                ErrorType::InternalError,
                "cache: the response is bigger than the cache's object limit",
            );
        }
        self.body.extend_from_slice(&data);
        Ok(())
    }

    async fn finish(self: Box<Self>) -> Result<MissFinishType> {
        let size = self.body.len();
        // A failed write is reported, but it never fails the request:
        // the response has already been sent to the client.
        self.storage
            .commit(self.digest, self.stamp, self.meta, self.body)
            .await?;
        Ok(MissFinishType::Created(size))
    }
}

#[cfg(test)]
mod tests;
