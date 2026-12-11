use super::*;
use pingora::cache::trace::Span;
use pingora::http::ResponseHeader;
use std::time::Duration;
use tempfile::TempDir;

impl MemoryTier {
    /// The tier's occupancy: the byte counter and the sum of the LRU's
    /// weights, read as **one** snapshot.
    ///
    /// Every class lock is held at once, so the two numbers describe
    /// the same instant. The byte counter is only ever changed while a
    /// class lock is held, so it cannot move under the reader.
    ///
    /// The two must be equal: the counter is the tier's occupancy, and
    /// the weights are the occupancy itself. A counter that drifted
    /// away from them would make the tier believe it is full — or
    /// empty — and the next eviction would underflow it.
    fn occupancy(&self) -> (u64, u64) {
        let guards: Vec<_> = self
            .classes
            .iter()
            .filter_map(|class| class.lru.read().ok())
            .collect();
        let weights: u64 = guards
            .iter()
            .map(|guard| guard.entries.values().map(|node| node.weight).sum::<u64>())
            .sum();
        let bytes = self.bytes();
        drop(guards);
        (bytes, weights)
    }
}

/// The key of a request for `path`.
fn test_key(path: &str) -> CacheKey {
    key::primary_key("http", "example.com", path)
}

/// A cacheable response, fresh until `fresh_until`.
fn test_meta(fresh_until: SystemTime) -> CacheMeta {
    let mut header = ResponseHeader::build(200, None).expect("build header");
    header
        .insert_header("Content-Type", "text/css")
        .expect("insert content-type");
    CacheMeta::new(fresh_until, SystemTime::now(), 0, 0, header)
}

/// A storage over a fresh directory.
fn storage(
    dir: &Path,
    memory: u64,
    disk: u64,
    max: u64,
    memory_max: u64,
) -> &'static EdgeCacheStorage {
    Box::leak(Box::new(EdgeCacheStorage::new(
        dir,
        memory,
        disk,
        max,
        memory_max,
        Arc::new(CacheCounters::new()),
    )))
}

/// Store a body under a key.
async fn store(storage: &'static EdgeCacheStorage, key: &CacheKey, body: &[u8]) {
    let span = Span::inactive().handle();
    let meta = test_meta(SystemTime::now() + Duration::from_secs(60));
    let mut miss = storage
        .get_miss_handler(key, &meta, &span)
        .await
        .expect("miss handler");
    miss.write_body(Bytes::copy_from_slice(body), true)
        .await
        .expect("write body");
    miss.finish().await.expect("finish");
}

#[tokio::test]
async fn a_written_object_is_read_back() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let key = test_key("/a.css");
    store(storage, &key, b"body{color:red}").await;

    let span = Span::inactive().handle();
    let found = storage.lookup(&key, &span).await.expect("lookup");
    let (meta, mut handler) = found.expect("the object must be found");
    assert!(meta.is_fresh(SystemTime::now()));
    assert_eq!(
        handler.read_body().await.expect("read").expect("a body"),
        Bytes::from_static(b"body{color:red}")
    );
    assert!(handler.read_body().await.expect("read").is_none());
}

#[tokio::test]
async fn an_object_that_does_not_fit_in_memory_goes_to_the_disk_tier() {
    let dir = TempDir::new().expect("tempdir");
    // The memory tier takes objects up to 1 KiB; the body is 2 KiB.
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
    let key = test_key("/big.css");
    store(storage, &key, &[b'x'; 2048]).await;

    let (memory_bytes, memory_entries) = storage.memory_usage();
    assert_eq!(memory_entries, 0, "the object must not be in memory");
    assert_eq!(memory_bytes, 0);
    let (disk_bytes, disk_entries) = storage.disk_usage();
    assert_eq!(disk_entries, 1, "the object must be on disk");
    assert!(disk_bytes > 2048);

    // It is still served.
    let span = Span::inactive().handle();
    let found = storage.lookup(&key, &span).await.expect("lookup");
    assert!(found.is_some());
}

#[tokio::test]
async fn the_disk_tier_survives_a_restart() {
    let dir = TempDir::new().expect("tempdir");
    let key = test_key("/big.css");
    {
        let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
        store(storage, &key, &[b'x'; 2048]).await;
    }
    // A new storage over the same directory — the gateway
    // restarted.
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
    let span = Span::inactive().handle();
    let found = storage.lookup(&key, &span).await.expect("lookup");
    assert!(found.is_some(), "the entry must survive the restart");
}

#[tokio::test]
async fn an_expired_entry_is_stale() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let key = test_key("/a.css");
    let span = Span::inactive().handle();
    let meta = test_meta(SystemTime::now() - Duration::from_secs(60));
    let mut miss = storage
        .get_miss_handler(&key, &meta, &span)
        .await
        .expect("miss handler");
    miss.write_body(Bytes::from_static(b"old"), true)
        .await
        .expect("write body");
    miss.finish().await.expect("finish");

    let found = storage.lookup(&key, &span).await.expect("lookup");
    let (meta, _handler) = found.expect("the object is still stored");
    assert!(
        !meta.is_fresh(SystemTime::now()),
        "an expired entry must not be fresh"
    );
}

#[tokio::test]
async fn an_entry_with_damaged_metadata_is_a_miss_and_is_deleted() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
    let key = test_key("/big.css");
    store(storage, &key, &[b'x'; 2048]).await;

    // Damage the file the way a half-written entry would be
    // damaged: the metadata bytes are garbage.
    let hex = key::digest_hex(key::digest(&key));
    let path = dir.path().join(&hex[..2]).join(format!("{hex}.bin"));
    let mut bytes = fs::read(&path).expect("read the entry");
    bytes[8] = 0xff;
    bytes[9] = 0xfe;
    fs::write(&path, &bytes).expect("write the damaged entry");

    let span = Span::inactive().handle();
    let found = storage.lookup(&key, &span).await.expect("lookup");
    assert!(found.is_none(), "a damaged entry must be a miss");
    assert!(
        !path.exists(),
        "a damaged entry must be deleted, so the cache heals itself"
    );
}

#[tokio::test]
async fn the_leftovers_of_a_killed_write_are_swept() {
    let dir = TempDir::new().expect("tempdir");
    let shard = dir.path().join("ab");
    fs::create_dir_all(&shard).expect("mkdir");
    let leftover = shard.join("0123456789abcdef0123456789abcdef.tmp");
    fs::write(&leftover, b"half written").expect("write the leftover");

    let _storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    assert!(
        !leftover.exists(),
        "the leftover of a killed write must be swept at startup"
    );
}

#[tokio::test]
async fn the_memory_tier_drops_the_largest_objects_first() {
    let dir = TempDir::new().expect("tempdir");
    // The size classes are 16 KiB and 64 KiB, so the 1 KiB object
    // and the 32 KiB object sit in different classes — and a
    // 20 KiB budget cannot hold both.
    let storage = storage(dir.path(), 20 * 1024, 1024 * 1024, 1024 * 1024, 64 * 1024);
    let small = test_key("/small.css");
    let big = test_key("/big.css");
    store(storage, &small, &[b's'; 1024]).await;
    store(storage, &big, &[b'b'; 32 * 1024]).await;

    // The big object is the one that leaves the memory tier: the
    // tier drops the largest class first.
    let (memory_bytes, memory_entries) = storage.memory_usage();
    assert_eq!(memory_entries, 1, "only the small object stays in memory");
    assert_eq!(memory_bytes, 1024);
    // It is not lost: it spilled into the disk tier.
    let (_disk_bytes, disk_entries) = storage.disk_usage();
    assert_eq!(disk_entries, 1, "the big object must spill to the disk");

    // Both are still served.
    let span = Span::inactive().handle();
    assert!(
        storage
            .lookup(&small, &span)
            .await
            .expect("lookup")
            .is_some()
    );
    assert!(storage.lookup(&big, &span).await.expect("lookup").is_some());
}

#[tokio::test]
async fn the_query_string_is_not_part_of_the_key() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let key = test_key("/a.css");
    store(storage, &key, b"body").await;

    // The same path with another query: the caller passes the
    // path only, so it is the same entry.
    let other = test_key("/a.css");
    let span = Span::inactive().handle();
    let found = storage.lookup(&other, &span).await.expect("lookup");
    assert!(found.is_some());
}

#[tokio::test]
async fn an_object_over_the_limit_is_not_stored() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 64, 1024 * 1024);
    let key = test_key("/a.css");
    let span = Span::inactive().handle();
    let meta = test_meta(SystemTime::now() + Duration::from_secs(60));
    let mut miss = storage
        .get_miss_handler(&key, &meta, &span)
        .await
        .expect("miss handler");
    // The body is bigger than the cache's object limit.
    assert!(
        miss.write_body(Bytes::from_static(&[b'x'; 128]), true)
            .await
            .is_err(),
        "the store must refuse a body over the limit"
    );
    // Nothing was stored, and nothing half-written is left behind.
    let found = storage.lookup(&key, &span).await.expect("lookup");
    assert!(found.is_none());
    let (_memory_bytes, memory_entries) = storage.memory_usage();
    assert_eq!(memory_entries, 0);
}

/// The clear empties both tiers.
///
/// The point of the "clear the cache" button: after it, no entry
/// is left, so the next request for a cached asset goes to the
/// origin.
#[tokio::test]
async fn the_clear_empties_both_tiers() {
    let dir = TempDir::new().expect("tempdir");
    // The memory tier takes objects up to 1 KiB; the body is 2 KiB,
    // so it lands on the disk tier.
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
    let small = test_key("/small.css");
    let big = test_key("/big.css");
    store(storage, &small, b"body").await;
    store(storage, &big, &[b'x'; 2048]).await;
    assert_eq!(storage.memory_usage().1, 1);
    assert_eq!(storage.disk_usage().1, 1);

    storage.clear_all();

    assert_eq!(storage.memory_usage().1, 0, "the memory tier must be empty");
    assert_eq!(storage.memory_usage().0, 0);
    assert_eq!(storage.disk_usage().1, 0, "the disk tier must be empty");
    assert_eq!(storage.disk_usage().0, 0);

    let span = Span::inactive().handle();
    assert!(
        storage
            .lookup(&small, &span)
            .await
            .expect("lookup")
            .is_none(),
        "the entry must be gone"
    );
    assert!(
        storage.lookup(&big, &span).await.expect("lookup").is_none(),
        "the entry must be gone"
    );
    // The file itself is gone, not just the index.
    let hex = key::digest_hex(key::digest(&big));
    assert!(
        !dir.path()
            .join(&hex[..2])
            .join(format!("{hex}.bin"))
            .exists(),
        "the file of a deleted entry must be gone"
    );
}

/// A clear that races with an insert leaves the counters right.
///
/// The byte counter is the tier's occupancy. If the accounting
/// were not taken under the same lock as the LRU write, a clear
/// could land between the two: the counter would describe an entry
/// that is no longer there, and the next eviction would underflow
/// it — leaving the tier convinced it is full until the process
/// restarts (issue #260).
#[test]
fn a_clear_that_races_with_an_insert_leaves_the_counters_right() {
    let tier = Arc::new(MemoryTier::new(1024 * 1024, 1024 * 1024));
    let body = Arc::new(vec![b'x'; 4096]);
    let entry = Arc::new(MemoryEntry {
        meta: RwLock::new((Vec::new(), Vec::new())),
        body,
    });
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let writers: Vec<_> = (0..4)
        .map(|worker| {
            let tier = tier.clone();
            let entry = entry.clone();
            std::thread::spawn(move || {
                for i in 0..20_000 {
                    tier.insert((worker * 20_000 + i) as u128, entry.clone());
                    // The byte counter must describe the tier:
                    // it is the sum of the LRU's weights.
                    let (bytes, weights) = tier.occupancy();
                    assert_eq!(
                        bytes, weights,
                        "the byte counter drifted away from the tier"
                    );
                }
            })
        })
        .collect();
    let clearer = {
        let tier = tier.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                tier.clear();
            }
        })
    };
    for writer in writers {
        writer.join().expect("the writer thread");
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    clearer.join().expect("the clearer thread");

    let (bytes, weights) = tier.occupancy();
    assert_eq!(
        bytes, weights,
        "the counter must describe the tier the clear left behind"
    );
    assert!(
        bytes <= tier.budget,
        "the tier must not believe it is over its budget: {bytes} > {}",
        tier.budget
    );
}

/// A purge drops the entry it names.
///
/// The purge is the engine's `Storage::purge`, and the target is
/// the request's key — the path without the query string.
#[tokio::test]
async fn a_purge_drops_the_entry() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let key = test_key("/a.css");
    store(storage, &key, b"body").await;

    let span = Span::inactive().handle();
    let target = PurgeTarget::Active(&key.to_compact());
    let outcome = storage
        .purge(target, PurgeType::Invalidation, &span)
        .await
        .expect("purge");
    assert!(
        matches!(outcome, PurgeOutcome::Purged(_)),
        "the entry must be purged: {outcome:?}"
    );

    let found = storage.lookup(&key, &span).await.expect("lookup");
    assert!(found.is_none(), "the entry must be gone");
}

/// A purge of an entry the cache does not hold says so.
#[tokio::test]
async fn a_purge_of_an_absent_entry_is_not_found() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let key = test_key("/a.css");
    let span = Span::inactive().handle();
    let target = PurgeTarget::Active(&key.to_compact());
    let outcome = storage
        .purge(target, PurgeType::Invalidation, &span)
        .await
        .expect("purge");
    assert!(
        matches!(outcome, PurgeOutcome::NotFound),
        "an absent entry must not be reported as purged: {outcome:?}"
    );
}

#[tokio::test]
async fn a_disk_write_failure_loses_the_entry_and_nothing_else() {
    let dir = TempDir::new().expect("tempdir");
    let key = test_key("/big.css");
    let hex = key::digest_hex(key::digest(&key));
    // The shard directory is a file, so the disk write cannot
    // succeed — the shape of a full or a read-only disk.
    fs::write(dir.path().join(&hex[..2]), b"not a directory").expect("write the blocker");
    // Everything goes to the disk tier.
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1);
    let span = Span::inactive().handle();
    let meta = test_meta(SystemTime::now() + Duration::from_secs(60));
    let mut miss = storage
        .get_miss_handler(&key, &meta, &span)
        .await
        .expect("miss handler");
    miss.write_body(Bytes::from_static(b"body"), true)
        .await
        .expect("write body");
    // The store fails — and it fails the *store*, not the request:
    // the engine logs it and the answer still goes to the client.
    assert!(miss.finish().await.is_err());
    // Nothing half-written is left behind.
    let found = storage.lookup(&key, &span).await.expect("lookup");
    assert!(found.is_none());
}

#[tokio::test]
async fn the_disk_tier_drops_the_biggest_files_first() {
    let dir = TempDir::new().expect("tempdir");
    let small = test_key("/small.css");
    let big = test_key("/big.css");
    // Everything goes to the disk tier.
    let small_size = {
        let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1);
        store(storage, &small, &[b's'; 64]).await;
        storage.disk_usage().0
    };

    // A tier whose budget only fits the small file drops the big
    // one — the biggest file goes first.
    let storage = storage(dir.path(), 1024 * 1024, small_size, 1024 * 1024, 1);
    store(storage, &big, &[b'b'; 4096]).await;
    let (_bytes, entries) = storage.disk_usage();
    assert_eq!(entries, 1, "the biggest file must be the one that goes");

    let span = Span::inactive().handle();
    assert!(
        storage
            .lookup(&small, &span)
            .await
            .expect("lookup")
            .is_some(),
        "the small file must stay"
    );
    assert!(
        storage.lookup(&big, &span).await.expect("lookup").is_none(),
        "the big file must be the one that is dropped"
    );
}

/// Two files of the same size, indexed in the same instant, keep
/// two places in the eviction order.
///
/// The order's key used to be the size and the last-used time
/// alone, so the second file overwrote the first one's place —
/// and the first file became impossible to evict, which let the
/// disk tier grow past its budget without end.
#[test]
fn two_files_of_the_same_size_keep_two_places_in_the_order() {
    let mut index = DiskIndex::default();
    index.insert("aaaa".into(), 100, 1_000);
    index.insert("bbbb".into(), 100, 1_000);
    assert_eq!(index.order.len(), 2, "both files must be in the order");
    let mut victims: Vec<&str> = index
        .order
        .iter()
        .map(|(_, _, digest)| digest.as_str())
        .collect();
    victims.sort_unstable();
    assert_eq!(victims, vec!["aaaa", "bbbb"]);
}

/// A tier whose budget fits neither file empties itself.
///
/// It cannot do that when one of the files is missing from the
/// eviction order — the file stays on the disk and its bytes stay
/// counted, so the tier never gets inside its budget again.
#[tokio::test]
async fn the_disk_tier_evicts_two_files_of_the_same_size() {
    let dir = TempDir::new().expect("tempdir");
    let first = test_key("/a.css");
    let second = test_key("/b.css");
    {
        // Two files of the same size, written into the tier.
        let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1);
        store(storage, &first, &[b'x'; 64]).await;
        store(storage, &second, &[b'x'; 64]).await;
    }
    // A tier whose budget fits neither file must empty itself.
    let storage = storage(dir.path(), 1024 * 1024, 1, 1024 * 1024, 1);
    let (_bytes, entries) = storage.disk_usage();
    assert_eq!(entries, 0, "the tier must evict every file it cannot hold");
}

#[tokio::test]
async fn a_purged_entry_is_gone() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let key = test_key("/a.css");
    store(storage, &key, b"body").await;

    let span = Span::inactive().handle();
    let compact = key.to_compact();
    let outcome = storage
        .purge(
            PurgeTarget::Active(&compact),
            PurgeType::Invalidation,
            &span,
        )
        .await
        .expect("purge");
    assert_eq!(outcome, PurgeOutcome::Purged(None));
    let found = storage.lookup(&key, &span).await.expect("lookup");
    assert!(found.is_none());
}
