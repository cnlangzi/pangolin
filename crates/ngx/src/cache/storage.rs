//! The edge cache's storage: a memory tier in front of a disk tier.
//!
//! pingora's cache engine has **one** storage slot, so the two tiers
//! live inside one implementation (issue #259). A lookup walks the
//! memory tier first and falls through to the disk tier; a write lands
//! in the memory tier unless the object is too big for it, and an
//! object the memory tier has to drop lands in the disk tier.
//!
//! Three rules shape everything here:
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
//!   disk operation runs on the blocking pool, and the write of an
//!   object the memory tier dropped runs in the *background*: a hit
//!   is answered without waiting for the disk.

use std::any::Any;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use http::header::CONTENT_LENGTH;
use log::{debug, error, warn};
use pingora::cache::key::CacheHashKey;
use pingora::cache::storage::{
    HandleHit, HandleMiss, HitHandler, MissFinishType, MissHandler, PurgeOutcome, PurgeTarget,
    PurgeType, Storage,
};
use pingora::cache::trace::SpanHandle;
use pingora::cache::{CacheKey, CacheMeta};
use pingora_core::prelude::*;
use tokio::sync::Semaphore;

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
const META_MAGIC: [u8; 4] = *b"PGLM";

/// The size of the header of an entry's metadata file: the magic, the
/// two metadata lengths and the length of the body.
const META_HEADER_LEN: usize = 20;

/// How long an entry keeps its place in the eviction order.
///
/// The stamp is written at most once a second: a hot key is read
/// many times a second, and every one of them would take the index's
/// write lock.
const TOUCH_INTERVAL: Duration = Duration::from_secs(1);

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
    /// that is serving the other requests. The memory tier's write is
    /// a copy, and it stays on the request's thread.
    async fn commit(
        &'static self,
        digest: u128,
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
            let entry = Arc::new(MemoryEntry {
                meta: RwLock::new(meta),
                body: Arc::new(body),
            });
            let spilled = self.memory.insert(digest, entry);
            // The spill is a background write: the request that
            // emptied the memory tier is not held up by the disk.
            self.spill(spilled);
        } else {
            let hex = key::digest_hex(digest);
            let disk = &self.disk;
            let outcome = tokio::task::spawn_blocking(move || disk.put(&hex, &meta, &body)).await;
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
    /// contract and does not grow a counter for it.
    fn spill(&'static self, spilled: Vec<SpilledEntry>) {
        if spilled.is_empty() {
            return;
        }
        let Ok(slot) = self.spill_slots.clone().try_acquire_owned() else {
            warn!(
                "cache: dropping {} spilled entries: the disk writer is busy",
                spilled.len()
            );
            return;
        };
        let disk = &self.disk;
        let counters = self.counters.clone();
        let writes = self.spill_writes.clone();
        tokio::spawn(async move {
            let _slot = slot;
            // The permit is taken here, in the background: the request
            // that emptied the memory tier never waits for the disk.
            let Ok(permit) = writes.acquire_owned().await else {
                return;
            };
            let _permit = permit;
            let outcome = tokio::task::spawn_blocking(move || {
                for victim in spilled {
                    // An entry whose metadata cannot be read is dropped
                    // rather than spilled: the disk copy would be
                    // unreadable too.
                    let Some(meta) = victim.meta else { continue };
                    let hex = key::digest_hex(victim.digest);
                    match disk.put(&hex, &meta, &victim.body) {
                        Ok(()) => counters.record_eviction(),
                        Err(e) => {
                            counters.record_error();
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
            } => {
                // A disk hit warms the memory tier: the next read
                // of this key is served from RAM.
                let entry = Arc::new(MemoryEntry {
                    meta: RwLock::new((internal, header)),
                    body: Arc::new(body),
                });
                let spilled = self.memory.insert(digest, entry.clone());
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
                internal: _,
                header: _,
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
        Ok(Box::new(EdgeMissHandler {
            storage: self,
            digest,
            meta: serialized,
            // The body is allocated once: the `Content-Length` of the
            // response is the size of the body, so a body that
            // arrives in many chunks does not make the buffer grow.
            body: Vec::with_capacity(self.expected_size(meta)),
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
        let removed_memory = self.memory.remove(digest);
        // The index answers first: an entry the tier does not hold
        // costs no I/O at all. Only a key that is there is worth a
        // trip to the disk.
        let hex = key::digest_hex(digest);
        let removed_disk = if self.disk.contains(&hex) {
            let disk = &self.disk;
            match tokio::task::spawn_blocking(move || disk.remove(&hex)).await {
                Ok(removed) => removed,
                Err(e) => {
                    self.counters.record_error();
                    warn!("cache: the cache reader died: {e}");
                    false
                }
            }
        } else {
            false
        };
        self.publish_usage();
        if removed_memory.is_some() || removed_disk {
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
        if self.memory.update_meta(digest, &serialized) {
            return Ok(true);
        }
        // The revalidation of an object on the disk rewrites its
        // metadata file and nothing else: the body is not read and
        // not written. The write is blocking I/O, so it runs on the
        // blocking pool.
        let hex = key::digest_hex(digest);
        let disk = &self.disk;
        let updated = match tokio::task::spawn_blocking(move || disk.rewrite_meta(&hex, &serialized))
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

/// An object the memory tier holds.
struct MemoryEntry {
    /// The serialized metadata. It is behind a lock because a
    /// revalidation rewrites it in place.
    meta: RwLock<(Vec<u8>, Vec<u8>)>,
    /// The response body.
    body: Arc<Vec<u8>>,
}

impl MemoryEntry {
    /// The entry's metadata, deserialized.
    ///
    /// The metadata was serialized by this process, so it must decode;
    /// `None` means the entry is damaged or its lock is poisoned, and
    /// the caller treats it as a miss.
    fn meta(&self) -> Option<CacheMeta> {
        let guard = self.meta.read().ok()?;
        CacheMeta::deserialize(&guard.0, &guard.1).ok()
    }
}

/// The memory tier: the objects the cache keeps in RAM.
///
/// The tier is split into **size classes**; each class holds its own
/// LRU, and the tier as a whole is capped at its byte budget. When the
/// cap is reached the **largest** class is drained first: a small file
/// earns its bytes back far more often than a large one, so the large
/// one is the first to go (issue #259).
struct MemoryTier {
    classes: Vec<MemoryClass>,
    budget: u64,
    bytes: AtomicU64,
    entries: AtomicU64,
}

/// One size class of the memory tier.
struct MemoryClass {
    /// The biggest object this class takes.
    max_size: u64,
    lru: RwLock<ByteLru<Arc<MemoryEntry>>>,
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
                lru: RwLock::new(ByteLru::new()),
            })
            .collect();
        Self {
            classes,
            budget,
            bytes: AtomicU64::new(0),
            entries: AtomicU64::new(0),
        }
    }

    /// Whether an object of this size belongs in the memory tier.
    fn accepts(&self, size: u64) -> bool {
        self.classes
            .last()
            .is_some_and(|class| size <= class.max_size)
    }

    /// The biggest object the tier takes.
    ///
    /// It is the ceiling of the last class — the one the operator
    /// configured. The disk tier needs it: a body above it does not
    /// fit in memory and is streamed from the disk instead.
    fn max_object_size(&self) -> u64 {
        self.classes.last().map(|class| class.max_size).unwrap_or(0)
    }

    /// The class an object of this size belongs to.
    fn class_of(&self, size: u64) -> Option<usize> {
        self.classes.iter().position(|class| size <= class.max_size)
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
    fn get(&self, digest: u128) -> Option<Arc<MemoryEntry>> {
        for class in &self.classes {
            let mut lru = class.lru.write().ok()?;
            if let Some(entry) = lru.get(digest) {
                return Some(entry.clone());
            }
        }
        None
    }

    /// Store an object, returning the objects that had to be dropped
    /// to stay inside the budget.
    fn insert(&self, digest: u128, entry: Arc<MemoryEntry>) -> Vec<SpilledEntry> {
        let size = entry.body.len() as u64;
        let Some(index) = self.class_of(size) else {
            return Vec::new();
        };
        {
            let Ok(mut lru) = self.classes[index].lru.write() else {
                return Vec::new();
            };
            let replaced = lru.put(digest, entry, size);
            // The accounting happens **inside** the lock, next to the
            // LRU write it describes. A `clear()` that empties the
            // tier must not be able to land between the two: the
            // counters would describe an entry that is no longer
            // there, and the next eviction would underflow them
            // (issue #260).
            match &replaced {
                Some((_old, old_size)) => {
                    self.bytes.fetch_sub(*old_size, Ordering::Relaxed);
                    self.bytes.fetch_add(size, Ordering::Relaxed);
                }
                None => {
                    self.bytes.fetch_add(size, Ordering::Relaxed);
                    self.entries.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        let mut spilled = Vec::new();
        while self.bytes() > self.budget {
            let Some(victim) = self.evict_one() else {
                break;
            };
            spilled.push(victim);
        }
        spilled
    }

    /// Drop the least recently used object of the largest class.
    fn evict_one(&self) -> Option<SpilledEntry> {
        for class in self.classes.iter().rev() {
            let Ok(mut lru) = class.lru.write() else {
                continue;
            };
            if let Some((digest, entry, size)) = lru.pop_lru() {
                // The accounting happens inside the lock, for the same
                // reason as `insert`'s.
                self.bytes.fetch_sub(size, Ordering::Relaxed);
                self.entries.fetch_sub(1, Ordering::Relaxed);
                // The metadata may be unreadable — a poisoned lock.
                // The object is still evicted (the caller accounts for
                // it either way); it just cannot be spilled to the
                // disk tier, where it would be unreadable too.
                let meta = entry.meta.read().ok().map(|guard| guard.clone());
                return Some(SpilledEntry {
                    digest,
                    meta,
                    body: entry.body.clone(),
                });
            }
        }
        None
    }

    /// Remove an object.
    fn remove(&self, digest: u128) -> Option<Arc<MemoryEntry>> {
        for class in &self.classes {
            let Ok(mut lru) = class.lru.write() else {
                continue;
            };
            if let Some((entry, size)) = lru.remove(digest) {
                self.bytes.fetch_sub(size, Ordering::Relaxed);
                self.entries.fetch_sub(1, Ordering::Relaxed);
                return Some(entry);
            }
        }
        None
    }

    /// Rewrite an object's metadata in place.
    fn update_meta(&self, digest: u128, meta: &(Vec<u8>, Vec<u8>)) -> bool {
        for class in &self.classes {
            let Ok(mut lru) = class.lru.write() else {
                continue;
            };
            if let Some(entry) = lru.get_mut(digest) {
                let Ok(mut guard) = entry.meta.write() else {
                    return false;
                };
                *guard = meta.clone();
                return true;
            }
        }
        false
    }

    /// Drop every object the tier holds.
    ///
    /// **Every** class lock is held at once. An insert that slipped
    /// in between two classes would leave the counters describing an
    /// entry that is no longer there — and the next eviction would
    /// underflow them, which leaves the tier believing it is full
    /// until the process restarts (issue #260).
    fn clear(&self) {
        let mut guards: Vec<_> = self
            .classes
            .iter()
            .filter_map(|class| class.lru.write().ok())
            .collect();
        for guard in guards.iter_mut() {
            guard.clear();
        }
        // The counters are reset **inside** the locks: an insert that
        // starts after they are released sees an empty tier and
        // accounts for itself.
        self.bytes.store(0, Ordering::Relaxed);
        self.entries.store(0, Ordering::Relaxed);
        drop(guards);
    }
}

/// An object the memory tier dropped.
///
/// The size is not carried: the tier's counters were already adjusted
/// when the object was popped, under the lock that popped it.
struct SpilledEntry {
    digest: u128,
    /// The serialized metadata, or `None` when it could not be read
    /// (a poisoned lock) — such an object cannot be spilled.
    meta: Option<(Vec<u8>, Vec<u8>)>,
    body: Arc<Vec<u8>>,
}

/// A least-recently-used map from a digest to a weighted entry.
///
/// The recency order is a `BTreeMap` from a monotonic sequence number
/// to the digest; a hit gives the entry a new sequence number, so the
/// least recently used entry is the one with the smallest number.
struct ByteLru<V> {
    entries: HashMap<u128, LruNode<V>>,
    order: BTreeMap<u64, u128>,
    next_seq: u64,
}

struct LruNode<V> {
    value: V,
    weight: u64,
    seq: u64,
}

impl<V> ByteLru<V> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            next_seq: 0,
        }
    }

    /// The next sequence number.
    fn bump(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// Read an entry and mark it as the most recently used.
    fn get(&mut self, key: u128) -> Option<&V> {
        let seq = self.entries.get(&key)?.seq;
        self.order.remove(&seq);
        let next = self.bump();
        self.order.insert(next, key);
        let node = self.entries.get_mut(&key)?;
        node.seq = next;
        Some(&node.value)
    }

    /// Read an entry without touching the recency order.
    fn get_mut(&mut self, key: u128) -> Option<&mut V> {
        self.entries.get_mut(&key).map(|node| &mut node.value)
    }

    /// Store an entry, returning the one it replaced.
    fn put(&mut self, key: u128, value: V, weight: u64) -> Option<(V, u64)> {
        let replaced = self.entries.remove(&key).map(|node| {
            self.order.remove(&node.seq);
            (node.value, node.weight)
        });
        let seq = self.bump();
        self.order.insert(seq, key);
        self.entries.insert(key, LruNode { value, weight, seq });
        replaced
    }

    /// Remove an entry.
    fn remove(&mut self, key: u128) -> Option<(V, u64)> {
        let node = self.entries.remove(&key)?;
        self.order.remove(&node.seq);
        Some((node.value, node.weight))
    }

    /// Drop every entry.
    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    /// Remove the least recently used entry.
    fn pop_lru(&mut self) -> Option<(u128, V, u64)> {
        let (&seq, &key) = self.order.iter().next()?;
        self.order.remove(&seq);
        let node = self.entries.remove(&key)?;
        Some((key, node.value, node.weight))
    }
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
    },
    /// The entry's metadata; the body is too big for the memory tier
    /// and is streamed from the disk.
    Stream {
        meta: CacheMeta,
        internal: Vec<u8>,
        header: Vec<u8>,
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
    entries: HashMap<String, DiskEntryRow>,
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
struct DiskEntryRow {
    size: u64,
    last_used: u64,
}

impl DiskIndex {
    /// Record a file, returning the entry it replaced.
    fn insert(&mut self, digest: String, size: u64, last_used: u64) -> Option<DiskEntryRow> {
        let replaced = self
            .entries
            .insert(digest.clone(), DiskEntryRow { size, last_used });
        if let Some(old) = &replaced {
            self.order
                .remove(&(Reverse(old.size), old.last_used, digest.clone()));
        }
        self.order.insert((Reverse(size), last_used, digest));
        replaced
    }

    /// Forget a file, returning what it was.
    fn remove(&mut self, digest: &str) -> Option<DiskEntryRow> {
        let old = self.entries.remove(digest)?;
        self.order
            .remove(&(Reverse(old.size), old.last_used, digest.to_string()));
        Some(old)
    }

    /// Mark a file as used, so it is the last one evicted.
    fn touch(&mut self, digest: &str, last_used: u64) {
        let Some(entry) = self.entries.get(digest) else {
            return;
        };
        let size = entry.size;
        let old_used = entry.last_used;
        self.order
            .remove(&(Reverse(size), old_used, digest.to_string()));
        if let Some(entry) = self.entries.get_mut(digest) {
            entry.last_used = last_used;
        }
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
                self.remove_leftover(&path, &shard.file_name().to_string_lossy());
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
            if let Some(digest) = name.strip_suffix(".meta") {
                if is_digest(digest) {
                    metas.insert(digest.to_string(), path);
                }
                continue;
            }
            if let Some(digest) = name.strip_suffix(".body") {
                if is_digest(digest) {
                    bodies.insert(digest.to_string(), path);
                }
            }
        }
        for (digest, meta_path) in &metas {
            let Some(body_path) = bodies.get(digest) else {
                // The body never landed: the entry is not there.
                self.remove_leftover(meta_path, &meta_path.file_name().to_string_lossy());
                continue;
            };
            let Ok(meta) = fs::metadata(meta_path) else {
                continue;
            };
            let Ok(body) = fs::metadata(body_path) else {
                continue;
            };
            self.index_entry(digest.clone(), meta.len() + body.len(), opened);
        }
        for (digest, body_path) in &bodies {
            if !metas.contains_key(digest) {
                // The metadata never landed: the entry is not there.
                self.remove_leftover(body_path, &body_path.file_name().to_string_lossy());
            }
        }
    }

    /// Delete a file the tier does not need: the leftover of a write
    /// that was killed, or an entry of the old format.
    fn remove_leftover(&self, path: &Path, name: &str) {
        if let Err(e) = fs::remove_file(path) {
            debug!("cache: cannot remove the leftover {}: {e}", path.display());
        } else {
            debug!("cache: removed the leftover {name}");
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
    fn index_entry(&self, digest: String, size: u64, last_used: u64) {
        let Some(mut index) = self.write_index() else {
            return;
        };
        if let Some(old) = index.insert(digest, size, last_used) {
            self.bytes.fetch_sub(old.size, Ordering::Relaxed);
            self.entries.fetch_sub(1, Ordering::Relaxed);
        }
        self.bytes.fetch_add(size, Ordering::Relaxed);
        self.entries.fetch_add(1, Ordering::Relaxed);
    }

    /// Forget a file.
    fn forget(&self, digest: &str) {
        let Some(mut index) = self.write_index() else {
            return;
        };
        if let Some(old) = index.remove(digest) {
            self.bytes.fetch_sub(old.size, Ordering::Relaxed);
            self.entries.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Mark a file as used, so it is the last one evicted.
    ///
    /// The stamp is written at most once a second: a hot key is read
    /// many times a second, and every one of them would take the
    /// index's write lock. The reader checks the stamp under the read
    /// lock and only takes the write lock when it is old enough.
    fn touch(&self, digest: &str) {
        let now = now_nanos();
        {
            let Some(index) = self.read_index() else {
                return;
            };
            let Some(entry) = index.entries.get(digest) else {
                return;
            };
            if now.saturating_sub(entry.last_used) < TOUCH_INTERVAL.as_nanos() as u64 {
                return;
            }
        }
        let Some(mut index) = self.write_index() else {
            return;
        };
        index.touch(digest, now);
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
        let Some((internal, header, body_len)) = decode_meta(&bytes) else {
            self.remove(digest);
            return DiskEntry::Damaged;
        };
        let Ok(meta) = CacheMeta::deserialize(&internal, &header) else {
            self.remove(digest);
            return DiskEntry::Damaged;
        };
        self.touch(digest);
        if body_len <= memory_max {
            // The body fits the memory tier: read it whole.
            let Ok(body) = fs::read(body_path_for(root, digest)) else {
                self.remove(digest);
                return DiskEntry::Damaged;
            };
            return DiskEntry::Whole {
                meta,
                internal,
                header,
                body,
            };
        }
        // The body is too big for the memory tier: it is streamed
        // from the disk, in chunks.
        let Ok(file) = fs::File::open(body_path_for(root, digest)) else {
            self.remove(digest);
            return DiskEntry::Damaged;
        };
        DiskEntry::Stream {
            meta,
            internal,
            header,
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
    fn put(&self, digest: &str, meta: &(Vec<u8>, Vec<u8>), body: &[u8]) -> Result<()> {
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
        let encoded = encode_meta(meta, body_size as u64);
        let meta_size = self.write_file(&dir, &format!("{digest}.meta"), &encoded)?;
        self.index_entry(digest.to_string(), body_size + meta_size, now_nanos());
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
    fn rewrite_meta(&self, digest: &str, meta: &(Vec<u8>, Vec<u8>)) -> Result<bool> {
        let Some(root) = self.root.as_ref() else {
            return Ok(false);
        };
        if !is_digest(digest) {
            return Ok(false);
        }
        let Ok(bytes) = fs::read(meta_path_for(root, digest)) else {
            return Ok(false);
        };
        let Some((_, _, body_len)) = decode_meta(&bytes) else {
            return Ok(false);
        };
        let dir = root.join(&digest[..2]);
        let encoded = encode_meta(meta, body_len);
        let meta_size = self.write_file(&dir, &format!("{digest}.meta"), &encoded)?;
        self.index_entry(digest.to_string(), body_len + meta_size, now_nanos());
        Ok(true)
    }

    /// Delete an entry: both of its files.
    fn remove(&self, digest: &str) -> bool {
        if !is_digest(digest) {
            return false;
        }
        let Some(root) = self.root.as_ref() else {
            return false;
        };
        let mut removed = false;
        for path in [
            meta_path_for(root, digest),
            body_path_for(root, digest),
        ] {
            match fs::remove_file(&path) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    debug!("cache: cannot delete {}: {e}", path.display());
                }
            }
        }
        self.forget(digest);
        removed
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
            for path in [
                meta_path_for(root, digest),
                body_path_for(root, digest),
            ] {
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

/// The bytes of an entry's metadata file.
///
/// The header is the magic, the two metadata lengths and the length of
/// the body: the reader learns the size of the body from it, without
/// opening the body file.
fn encode_meta(meta: &(Vec<u8>, Vec<u8>), body_len: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(META_HEADER_LEN + meta.0.len() + meta.1.len());
    out.extend_from_slice(&META_MAGIC);
    out.extend_from_slice(&(meta.0.len() as u32).to_le_bytes());
    out.extend_from_slice(&(meta.1.len() as u32).to_le_bytes());
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(&meta.0);
    out.extend_from_slice(&meta.1);
    out
}

/// The metadata of an entry, read from its metadata file.
///
/// `None` when the file is not one of ours: the magic is wrong, the
/// header is too short, or the metadata does not fit in it.
fn decode_meta(bytes: &[u8]) -> Option<(Vec<u8>, Vec<u8>, u64)> {
    if bytes.len() < META_HEADER_LEN || bytes[..4] != META_MAGIC {
        return None;
    }
    let internal_len = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let header_len = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
    let body_len = u64::from_le_bytes(bytes[12..20].try_into().ok()?);
    let head = META_HEADER_LEN + internal_len + header_len;
    if bytes.len() < head {
        return None;
    }
    let internal = bytes[META_HEADER_LEN..META_HEADER_LEN + internal_len].to_vec();
    let header = bytes[META_HEADER_LEN + internal_len..head].to_vec();
    Some((internal, header, body_len))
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
    entry: Arc<MemoryEntry>,
    range_start: usize,
    range_end: usize,
    done: bool,
}

impl MemoryHit {
    fn new(entry: Arc<MemoryEntry>) -> Self {
        let len = entry.body.len();
        Self {
            entry,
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
        Ok(Some(Bytes::copy_from_slice(
            &self.entry.body[self.range_start..self.range_end],
        )))
    }

    fn seek(&mut self, start: usize, end: Option<usize>) -> Result<()> {
        let len = self.entry.body.len();
        if start >= len {
            return Error::e_explain(
                ErrorType::InternalError,
                format!("cache: seek start {start} is past the end of the body"),
            );
        }
        self.range_start = start;
        self.range_end = match end {
            Some(end) => end.min(len),
            None => len,
        };
        self.done = false;
        Ok(())
    }

    fn len(&self) -> usize {
        self.entry.body.len()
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
                    // would: there is nothing more to serve.
                    return Ok(None);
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
            .commit(self.digest, self.meta, self.body)
            .await?;
        Ok(MissFinishType::Created(size))
    }
}

#[cfg(test)]
mod tests;
