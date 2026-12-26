use super::*;
use pingora::cache::trace::Span;
use pingora::http::ResponseHeader;
use std::time::Duration;
use tempfile::TempDir;

impl MemoryTier {
    /// The tier's occupancy: the byte counter and the sum of the
    /// entries' sizes, read as **one** snapshot.
    ///
    /// The tier's lock is held at once, so the two numbers describe
    /// the same instant. The byte counter is only ever changed while
    /// that lock is held, so it cannot move under the reader.
    ///
    /// The two must be equal: the counter is the tier's occupancy, and
    /// the sizes are the occupancy itself. A counter that drifted away
    /// from them would make the tier believe it is full — or empty —
    /// and the next eviction would underflow it.
    fn occupancy(&self) -> (u64, u64) {
        let Ok(state) = self.state.read() else {
            return (self.bytes(), 0);
        };
        let sizes: u64 = state
            .entries
            .values()
            .map(|entry| entry.body.len() as u64)
            .sum();
        let bytes = self.bytes();
        drop(state);
        (bytes, sizes)
    }
}

/// The key of a request for `path`.
///
/// The key carries the label: the entry has to know its own address
/// (issue #418).
fn test_key(path: &str) -> CacheKey {
    test_key_with(path, "")
}

/// The key of a request for `path`, stored for an encoding.
fn test_key_with(path: &str, encoding: &str) -> CacheKey {
    let mut key = key::primary_key("http", "example.com", path);
    key::set_label(
        &mut key,
        CacheEntryLabel::new("example.com", path, encoding),
    );
    key
}

/// The label of a test entry.
///
/// The label is the entry's own address: the host, the path and the
/// encoding the entry was stored for (issue #418).
fn test_label(path: &str) -> Arc<CacheEntryLabel> {
    Arc::new(CacheEntryLabel::new("example.com", path, ""))
}

/// The stamp of a test entry: its address and its freshness.
fn test_stamp(path: &str) -> EntryStamp {
    EntryStamp::new(test_label(path), test_created(), test_fresh_until(), true)
}

/// The creation time of a test entry.
fn test_created() -> u64 {
    now_secs()
}

/// The fresh-until time of a test entry.
fn test_fresh_until() -> u64 {
    now_secs() + 60
}

/// An index row for a test.
fn test_row(size: u64, last_used: u64) -> DiskEntryRow {
    DiskEntryRow {
        size,
        body_size: size,
        last_used: AtomicU64::new(last_used),
        label: test_label("/a.css"),
        created: test_created(),
        fresh_until: test_fresh_until(),
        is_primary: true,
        hits: AtomicU64::new(0),
    }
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

/// Wait for the disk tier to hold `count` entries.
///
/// The spill is a **background** write: the entry lands a moment
/// after the request that dropped it was answered.
async fn wait_for_disk_entries(storage: &'static EdgeCacheStorage, count: u64) {
    for _ in 0..200 {
        if storage.disk_usage().1 == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "the disk tier must hold {count} entries, it holds {}",
        storage.disk_usage().1
    );
}

/// The two files of an entry: the metadata and the body.
fn entry_paths(dir: &Path, key: &CacheKey) -> (PathBuf, PathBuf) {
    let hex = key::digest_hex(key::digest(key));
    let shard = dir.join(&hex[..2]);
    (
        shard.join(format!("{hex}.meta")),
        shard.join(format!("{hex}.body")),
    )
}

/// What tells an untouched file from a rewritten one.
///
/// A rewrite renames a new file into place, so the file's identity
/// changes: the inode on unix, the modification time elsewhere.
fn identity(path: &Path) -> String {
    let meta = fs::metadata(path).expect("stat");
    // The identity is a `let` on each side of the `cfg`: a `cfg` on
    // the tail expression of a function would leave the function
    // without one on the other platform.
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    #[cfg(not(unix))]
    let id = meta
        .modified()
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{id}:{}", meta.len())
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

/// A body that does not fit the memory tier is served in chunks.
///
/// The object is never held in memory whole: it is read from the
/// disk piece by piece, and the pieces are the body.
#[tokio::test]
async fn a_big_body_is_served_in_chunks() {
    let dir = TempDir::new().expect("tempdir");
    // The memory tier takes objects up to 1 KiB; the body is 512 KiB,
    // so it is served straight from the disk.
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
    let key = test_key("/big.css");
    let body = vec![b'x'; 512 * 1024];
    store(storage, &key, &body).await;

    let span = Span::inactive().handle();
    let found = storage.lookup(&key, &span).await.expect("lookup");
    let (_meta, mut handler) = found.expect("the object must be found");
    let mut served = Vec::new();
    let mut chunks = 0;
    while let Some(chunk) = handler.read_body().await.expect("read") {
        chunks += 1;
        served.extend_from_slice(&chunk);
    }
    assert_eq!(served, body, "the chunks must be the whole body");
    assert!(
        chunks > 1,
        "the body must be served in more than one piece: {chunks}"
    );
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
    let (meta_path, body_path) = entry_paths(dir.path(), &key);
    let mut bytes = fs::read(&meta_path).expect("read the entry");
    bytes[8] = 0xff;
    bytes[9] = 0xfe;
    fs::write(&meta_path, &bytes).expect("write the damaged entry");

    let span = Span::inactive().handle();
    let found = storage.lookup(&key, &span).await.expect("lookup");
    assert!(found.is_none(), "a damaged entry must be a miss");
    assert!(
        !meta_path.exists() && !body_path.exists(),
        "a damaged entry must be deleted, so the cache heals itself"
    );
}

/// An entry of the old format is discarded, not read.
///
/// The old format held the metadata and the body in one `.bin` file.
/// The upgrade starts with a cold disk cache: the file is deleted at
/// the sweep, and the key is a miss — not an error.
#[tokio::test]
async fn legacy_disk_entry_is_read_or_discarded_safely() {
    let dir = TempDir::new().expect("tempdir");
    let key = test_key("/legacy.css");
    let hex = key::digest_hex(key::digest(&key));
    let shard = dir.path().join(&hex[..2]);
    fs::create_dir_all(&shard).expect("mkdir");

    // A file of the old format: the two metadata lengths, the
    // metadata and the body.
    let mut legacy = Vec::new();
    legacy.extend_from_slice(&4u32.to_le_bytes());
    legacy.extend_from_slice(&4u32.to_le_bytes());
    legacy.extend_from_slice(b"meta");
    legacy.extend_from_slice(b"head");
    legacy.extend_from_slice(b"body");
    let legacy_path = shard.join(format!("{hex}.bin"));
    fs::write(&legacy_path, &legacy).expect("write the legacy entry");

    // The gateway starts: the sweep discards the file.
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    assert!(
        !legacy_path.exists(),
        "the entry of the old format must be discarded at the sweep"
    );

    // The key is a miss, and the miss is not an error.
    let span = Span::inactive().handle();
    let found = storage.lookup(&key, &span).await.expect("lookup");
    assert!(
        found.is_none(),
        "the entry of the old format must not be served"
    );
}

#[tokio::test]
async fn the_leftovers_of_a_killed_write_are_swept() {
    let dir = TempDir::new().expect("tempdir");
    let shard = dir.path().join("ab");
    fs::create_dir_all(&shard).expect("mkdir");
    let leftover = shard.join("0123456789abcdef0123456789abcdef.body.tmp");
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

/// An entry whose body never landed is not an entry.
///
/// The metadata is written after the body, so a `.meta` file without
/// its `.body` is the leftover of a write that was killed.
#[tokio::test]
async fn an_entry_without_its_body_is_swept() {
    let dir = TempDir::new().expect("tempdir");
    let key = test_key("/half.css");
    let (meta_path, body_path) = entry_paths(dir.path(), &key);
    fs::create_dir_all(meta_path.parent().expect("the shard")).expect("mkdir");
    fs::write(&meta_path, b"a metadata without its body").expect("write the metadata");

    let _storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    assert!(
        !meta_path.exists(),
        "the half-written entry must be swept at startup"
    );
    assert!(!body_path.exists());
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
    // It is not lost: it spilled into the disk tier — in the
    // background, so the entry lands a moment later.
    wait_for_disk_entries(storage, 1).await;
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

/// A hit does not wait for the spill it causes.
///
/// The promotion of a disk entry into the memory tier can push
/// another entry out, and that entry goes to the disk. The write is
/// a background one: the hit is answered without waiting for it.
#[tokio::test]
async fn disk_hit_promotion_does_not_await_spill() {
    let dir = TempDir::new().expect("tempdir");
    // The memory tier takes objects up to 1 KiB and holds 1 KiB: the
    // promotion of the disk entry pushes the one that is in memory
    // out, and that one goes to the disk.
    let storage = storage(dir.path(), 1024, 1024 * 1024, 1024 * 1024, 1024);
    let in_memory = test_key("/in-memory.css");
    store(storage, &in_memory, &[b'm'; 1024]).await;

    // An entry that is on the disk and fits the memory tier: a hit
    // on it promotes it.
    let on_disk = test_key("/on-disk.css");
    let meta = test_meta(SystemTime::now() + Duration::from_secs(60));
    let serialized = meta.serialize().expect("serialize");
    let hex = key::digest_hex(key::digest(&on_disk));
    storage
        .disk
        .put(
            &hex,
            &test_stamp("/on-disk.css"),
            0,
            &serialized,
            &[b'd'; 512],
        )
        .expect("write the entry to the disk");

    // Every permit of the write gate is held: the background spill
    // waits for one of them.
    let gate = storage.spill_writes.clone();
    let mut permits = Vec::new();
    for _ in 0..SPILL_WRITES {
        permits.push(gate.clone().acquire_owned().await.expect("a permit"));
    }

    // The hit is answered even though the spill cannot start.
    let span = Span::inactive().handle();
    let found = tokio::time::timeout(Duration::from_secs(5), storage.lookup(&on_disk, &span))
        .await
        .expect("the lookup must not wait for the spill")
        .expect("lookup");
    assert!(found.is_some(), "the entry must be found");

    // The spill is waiting, not lost: the file is not there yet.
    let (_, body_path) = entry_paths(dir.path(), &in_memory);
    assert!(
        !body_path.exists(),
        "the spill must still be waiting for the write gate"
    );

    // The gate opens: the spill lands.
    drop(permits);
    for _ in 0..100 {
        if body_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        body_path.exists(),
        "the spill must be written once the write gate opens"
    );
}

/// The hit count survives a spill.
///
/// The disk tier is where a hot object ends up, and a hot object
/// that loses its count on the way is the one the operator wants to
/// see (issue #418).
#[tokio::test]
async fn the_hit_count_survives_a_spill() {
    let dir = TempDir::new().expect("tempdir");
    // The memory tier takes objects up to 1 KiB and holds 1 KiB: the
    // promotion of the disk entry pushes the one that is in memory
    // out, and that one goes to the disk.
    let storage = storage(dir.path(), 1024, 1024 * 1024, 1024 * 1024, 1024);
    let in_memory = test_key("/in-memory.css");
    store(storage, &in_memory, &[b'm'; 1024]).await;

    // The object is served three times: the counter goes up.
    let span = Span::inactive().handle();
    for _ in 0..3 {
        let found = storage.lookup(&in_memory, &span).await.expect("lookup");
        assert!(found.is_some(), "the object must be found");
    }

    // A disk hit promotes the disk entry and pushes the memory tier
    // over its budget. The first eviction gives the hot object a
    // second chance — the reference bit — and the second one takes
    // it: its spill is on its way to the disk tier.
    let on_disk = test_key("/on-disk.css");
    let meta = test_meta(SystemTime::now() + Duration::from_secs(60));
    let serialized = meta.serialize().expect("serialize");
    let hex = key::digest_hex(key::digest(&on_disk));
    storage
        .disk
        .put(
            &hex,
            &test_stamp("/on-disk.css"),
            0,
            &serialized,
            &[b'd'; 512],
        )
        .expect("write the entry to the disk");
    for _ in 0..2 {
        let _ = storage.lookup(&on_disk, &span).await.expect("lookup");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The spill lands.
    let (_, body_path) = entry_paths(dir.path(), &in_memory);
    for _ in 0..100 {
        if body_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(body_path.exists(), "the spill must land");

    // The catalog still knows how often the object was served.
    let page = storage.catalog(&CacheEntryQuery::default());
    let row = page
        .entries
        .iter()
        .find(|row| row.label.path == "/in-memory.css")
        .expect("the spilled object must be listed");
    assert_eq!(row.hits, 3, "the hit count must survive the spill");
}

/// A removal does not drop the spills of the other objects.
///
/// A spill that was queued before the removal must not write the
/// **removed** object back — but the spills of the objects that are
/// still there must go through (issue #418).
#[tokio::test]
async fn a_removal_does_not_drop_the_spills_of_the_other_objects() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(dir.path(), 1024, 1024 * 1024, 1024 * 1024, 1024);
    let in_memory = test_key("/in-memory.css");
    store(storage, &in_memory, &[b'm'; 1024]).await;

    // Every permit of the write gate is held: the background spill
    // waits for one of them.
    let gate = storage.spill_writes.clone();
    let mut permits = Vec::new();
    for _ in 0..SPILL_WRITES {
        permits.push(gate.clone().acquire_owned().await.expect("a permit"));
    }

    // The promotion pushes the in-memory object out: its spill is
    // queued behind the gate.
    let on_disk = test_key("/on-disk.css");
    let meta = test_meta(SystemTime::now() + Duration::from_secs(60));
    let serialized = meta.serialize().expect("serialize");
    let hex = key::digest_hex(key::digest(&on_disk));
    storage
        .disk
        .put(
            &hex,
            &test_stamp("/on-disk.css"),
            0,
            &serialized,
            &[b'd'; 512],
        )
        .expect("write the entry to the disk");
    let span = Span::inactive().handle();
    let _ = storage.lookup(&on_disk, &span).await.expect("lookup");

    // The promoted object is removed while the spill waits.
    let digest = u128::from_str_radix(&key::digest_hex(key::digest(&on_disk)), 16).expect("digest");
    let (removed, _) = storage.remove_digests(&[digest]);
    assert_eq!(removed, 1, "the promoted object must be removed");

    // The gate opens: the spill of the **other** object lands.
    drop(permits);
    let (_, body_path) = entry_paths(dir.path(), &in_memory);
    for _ in 0..100 {
        if body_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        body_path.exists(),
        "the spill of an object that is still there must not be dropped"
    );
}

/// A revalidation rewrites the metadata and nothing else.
///
/// The body of a big object is not read and not written: the file
/// itself is untouched — its bytes, its identity and its size — and
/// the metadata file beside it changed.
#[tokio::test]
async fn update_meta_rewrites_header_only() {
    let dir = TempDir::new().expect("tempdir");
    // The memory tier takes objects up to 1 KiB; the body is 64 KiB,
    // so the entry lives on the disk.
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
    let key = test_key("/big.css");
    store(storage, &key, &[b'x'; 64 * 1024]).await;

    let (meta_path, body_path) = entry_paths(dir.path(), &key);
    let body_before = fs::read(&body_path).expect("read the body");
    let body_identity = identity(&body_path);
    let meta_before = fs::read(&meta_path).expect("read the metadata");

    // The revalidation: the same body, a new freshness.
    let span = Span::inactive().handle();
    let fresh = test_meta(SystemTime::now() + Duration::from_secs(120));
    let updated = storage
        .update_meta(&key, &fresh, &span)
        .await
        .expect("update meta");
    assert!(updated, "the metadata must be rewritten");

    assert_eq!(
        fs::read(&body_path).expect("read the body"),
        body_before,
        "the body must not change"
    );
    assert_eq!(
        identity(&body_path),
        body_identity,
        "the body file must not be rewritten"
    );
    assert_ne!(
        fs::read(&meta_path).expect("read the metadata"),
        meta_before,
        "the metadata must change"
    );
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
    // The files themselves are gone, not just the index.
    let (meta_path, body_path) = entry_paths(dir.path(), &big);
    assert!(
        !meta_path.exists() && !body_path.exists(),
        "the files of a deleted entry must be gone"
    );
}

/// A clear that races with an insert leaves the counters right.
///
/// The byte counter is the tier's occupancy. If the accounting
/// were not taken under the same lock as the write it describes, a
/// clear could land between the two: the counter would describe an
/// entry that is no longer there, and the next eviction would
/// underflow it — leaving the tier convinced it is full until the
/// process restarts (issue #260).
#[test]
fn a_clear_that_races_with_an_insert_leaves_the_counters_right() {
    let tier = Arc::new(MemoryTier::new(1024 * 1024, 1024 * 1024));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // One body for every store: a `Bytes` clone is a refcount bump
    // and not a copy.
    let body = Bytes::from(vec![b'x'; 4096]);

    let writers: Vec<_> = (0..4)
        .map(|worker| {
            let tier = tier.clone();
            let body = body.clone();
            std::thread::spawn(move || {
                for i in 0..20_000 {
                    // Every digest gets its own entry: an entry
                    // belongs to exactly one digest, and the index
                    // and the ring have to agree about where it
                    // sits.
                    let digest = (worker * 20_000 + i) as u128;
                    tier.store(
                        digest,
                        test_stamp("/a.css"),
                        (Vec::new(), Vec::new()),
                        body.clone(),
                    );
                    // The byte counter must describe the tier:
                    // it is the sum of the entries' sizes.
                    let (bytes, sizes) = tier.occupancy();
                    assert_eq!(bytes, sizes, "the byte counter drifted away from the tier");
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

    let (bytes, sizes) = tier.occupancy();
    assert_eq!(
        bytes, sizes,
        "the counter must describe the tier the clear left behind"
    );
    assert!(
        bytes <= tier.budget,
        "the tier must not believe it is over its budget: {bytes} > {}",
        tier.budget
    );
}

/// A hit hands out a view of the stored body, not a copy of it.
///
/// The bytes the client receives are the bytes the tier holds: the
/// two hits of an entry point at the same buffer, and at the buffer
/// the tier stored. A copy would put the body at another address —
/// and the copy is what a 1 MiB asset costs on every hit.
#[tokio::test]
async fn memory_tier_hit_does_not_copy_body() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let key = test_key("/a.css");
    let body = b"body{color:red}";
    store(storage, &key, body).await;

    let span = Span::inactive().handle();
    let (_meta, mut first) = storage
        .lookup(&key, &span)
        .await
        .expect("lookup")
        .expect("hit");
    let first_body = first.read_body().await.expect("read").expect("a body");
    let (_meta, mut second) = storage
        .lookup(&key, &span)
        .await
        .expect("lookup")
        .expect("hit");
    let second_body = second.read_body().await.expect("read").expect("a body");

    // The body the tier holds.
    let stored = storage.memory.get(key::digest(&key)).expect("the entry");
    assert_eq!(
        first_body.as_ptr(),
        stored.body.as_ptr(),
        "the served body must be the stored body"
    );
    assert_eq!(
        second_body.as_ptr(),
        stored.body.as_ptr(),
        "the served body must be the stored body"
    );
    assert_eq!(first_body.len(), body.len());
    assert_eq!(first_body, second_body);

    // A range of the body is a view of the same buffer: it starts
    // four bytes into the stored body, not at another address.
    let (_meta, mut ranged) = storage
        .lookup(&key, &span)
        .await
        .expect("lookup")
        .expect("hit");
    ranged.seek(4, Some(8)).expect("seek");
    let ranged_body = ranged.read_body().await.expect("read").expect("a body");
    let offset = (ranged_body.as_ptr() as usize).wrapping_sub(stored.body.as_ptr() as usize);
    assert_eq!(offset, 4, "the range must be a view of the stored body");
    assert_eq!(&ranged_body[..], &body[4..8]);
}

/// A hit does not take the write lock.
///
/// The reader below holds the tier's read lock. A hit that took the
/// write lock would wait for it — forever, as far as the hit is
/// concerned. The hit must answer while the lock is held: the
/// timeout is what the assertion is about, not the answer.
#[test]
fn memory_tier_concurrent_hits_do_not_take_write_lock() {
    let tier = Arc::new(MemoryTier::new(1024 * 1024, 1024 * 1024));
    let digest = 1u128;
    tier.store(
        digest,
        test_stamp("/a.css"),
        (Vec::new(), Vec::new()),
        Bytes::from_static(b"body"),
    );

    // One thread holds the read lock.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let reader_tier = tier.clone();
    let reader = std::thread::spawn(move || {
        let _guard = reader_tier.state.read().expect("the read lock");
        held_tx.send(()).expect("signal");
        // The lock is held until the release arrives. The sender is
        // dropped when the test fails, and the wait ends with it.
        let _ = release_rx.recv();
    });
    held_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the reader must hold the lock");

    // The hit must answer while the read lock is held.
    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
    let hit_tier = tier.clone();
    let hit = std::thread::spawn(move || {
        let found = hit_tier.get(digest);
        hit_tx.send(found.is_some()).expect("signal");
    });
    let answered = hit_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("a hit must not wait for the write lock");
    assert!(answered, "the hit must find the entry");

    release_tx.send(()).expect("release");
    reader.join().expect("the reader thread");
    hit.join().expect("the hit thread");
}

/// The eviction keeps the entry that was hit.
///
/// The tier is over its budget and the eviction walks the ring: an
/// entry that was used since the last look gets a second chance (the
/// CLOCK's second chance), and the entry that was not used is the one
/// that goes.
///
/// The hit goes through the storage, because that is where an entry
/// earns its second chance: a **served** entry is marked, and an
/// entry whose metadata cannot be read is not served.
#[tokio::test]
async fn memory_tier_keeps_a_hot_entry_while_the_cold_ones_go() {
    let dir = TempDir::new().expect("tempdir");
    // The budget holds three of the four entries.
    let storage = storage(dir.path(), 3 * 16, 1024 * 1024, 1024 * 1024, 1024 * 1024);
    let body = b"0123456789abcdef";
    let keys: Vec<CacheKey> = (0..3)
        .map(|index| test_key(&format!("/a{index}.css")))
        .collect();
    for key in &keys {
        store(storage, key, body).await;
    }

    // The first entry is served: the eviction has to give it a second
    // chance.
    let span = Span::inactive().handle();
    assert!(
        storage
            .lookup(&keys[0], &span)
            .await
            .expect("lookup")
            .is_some(),
        "the entry must be there"
    );

    // The fourth entry does not fit: one of the three has to go.
    let fourth = test_key("/a3.css");
    store(storage, &fourth, body).await;

    assert!(
        storage.memory.get(key::digest(&keys[0])).is_some(),
        "the hot entry must stay"
    );
    assert!(
        storage.memory.get(key::digest(&keys[1])).is_none(),
        "the cold entry must go"
    );
    assert!(
        storage.memory.get(key::digest(&keys[2])).is_some(),
        "the other cold entry stays this once"
    );
    assert!(
        storage.memory.get(key::digest(&fourth)).is_some(),
        "the new entry must be there"
    );
    assert_eq!(
        storage.memory_usage().1,
        3,
        "the tier must hold three entries"
    );
    assert_eq!(
        storage.memory_usage().0,
        3 * 16,
        "the tier must hold three bodies"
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
    index.insert("aaaa".into(), test_row(100, 1_000));
    index.insert("bbbb".into(), test_row(100, 1_000));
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

/// The catalog carries the entry's label.
///
/// The label is the entry's own address: the request's normalized
/// host, its path and the encoding the entry was stored for
/// (issue #418).
#[tokio::test]
async fn the_catalog_carries_the_entry_label() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let key = test_key_with("/css/a.css", "gzip");
    store(storage, &key, b"body").await;

    let page = storage.catalog(&CacheEntryQuery::default());
    assert_eq!(page.total, 1, "the object must be listed");
    let row = &page.entries[0];
    assert_eq!(row.label.host, "example.com", "the normalized host");
    assert_eq!(row.label.path, "/css/a.css", "the path");
    assert_eq!(row.label.encoding, "gzip", "the encoding");
    assert!(
        row.is_primary,
        "the first variant occupies the primary slot"
    );
    assert_eq!(row.hits, 0, "the object was stored, not served");
}

/// The label of a disk entry survives a restart.
///
/// The disk tier is the tier that survives a restart, so it is the
/// tier that has to carry the address (issue #418).
#[tokio::test]
async fn the_disk_tier_adopts_the_new_format() {
    let dir = TempDir::new().expect("tempdir");
    // The memory tier takes objects up to 1 KiB, and the body is
    // 64 KiB: the entry lands on the disk.
    {
        let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
        let key = test_key_with("/css/big.css", "br");
        store(storage, &key, &[b'x'; 64 * 1024]).await;
    }

    // A tier opened over the same directory adopts what it finds.
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
    let page = storage.catalog(&CacheEntryQuery::default());
    assert_eq!(page.total, 1, "the entry must be listed");
    let row = &page.entries[0];
    assert_eq!(row.label.host, "example.com", "the normalized host");
    assert_eq!(row.label.path, "/css/big.css", "the path");
    assert_eq!(row.label.encoding, "br", "the encoding");
    assert!(row.on_disk, "the entry is on the disk");
}

/// The sweep discards the entries of the previous format.
///
/// The previous format's metadata file carried no address, so the
/// entries of that format are discarded: the pair is deleted, exactly
/// as the previous format's `.bin` files are (issue #418).
#[tokio::test]
async fn the_sweep_discards_the_old_format() {
    let dir = TempDir::new().expect("tempdir");
    {
        let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
        let key = test_key("/css/old.css");
        store(storage, &key, &[b'x'; 64 * 1024]).await;
    }

    // A pair of the previous format, next to the valid entry: the
    // metadata file carries the old magic.
    let old_digest = key::digest_hex(99);
    let shard = dir.path().join(&old_digest[..2]);
    fs::create_dir_all(&shard).expect("the shard");
    let old_meta = shard.join(format!("{old_digest}.meta"));
    fs::write(&old_meta, b"PGLM\x00\x00\x00\x00body").expect("the old metadata");
    fs::write(shard.join(format!("{old_digest}.body")), b"the old body").expect("the old body");

    // The tier opens over the directory: the old pair is discarded.
    let storage = storage(dir.path(), 1024 * 1024, 1024 * 1024, 1024 * 1024, 1024);
    let page = storage.catalog(&CacheEntryQuery::default());
    assert_eq!(page.total, 1, "only the valid entry is left");
    assert_eq!(page.entries[0].label.path, "/css/old.css");
    assert!(
        !old_meta.exists(),
        "the metadata of the previous format must be gone"
    );
    assert!(
        !shard.join(format!("{old_digest}.body")).exists(),
        "the body of the previous format must be gone"
    );
}

/// A purge of one entry drops it from both tiers.
#[tokio::test]
async fn a_purge_of_an_entry_drops_it_from_both_tiers() {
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
    let digest = key::digest_hex(key::digest(&key));

    let result = storage.purge_scope(&CachePurgeScope::Entry {
        digest: digest.clone(),
    });
    assert_eq!(result.removed, 1, "the object must be removed");
    assert_eq!(result.missing, 0, "the object was there");
    assert_eq!(result.bytes, 4, "the object's bytes are reported");

    let page = storage.catalog(&CacheEntryQuery::default());
    assert_eq!(page.total, 0, "the catalog must not list it any more");
    assert_eq!(storage.memory_usage().1, 0, "the memory tier is empty");
    assert_eq!(storage.disk_usage().1, 0, "the disk tier is empty");
}

/// A purge of an object that is already gone says so.
#[tokio::test]
async fn a_purge_of_an_absent_entry_is_counted_as_missing() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let result = storage.purge_scope(&CachePurgeScope::Entry {
        digest: key::digest_hex(12345),
    });
    assert_eq!(result.removed, 0, "nothing was removed");
    assert_eq!(result.missing, 1, "the object was not there");
}

/// A purge of a path drops its primary slot and every variant.
///
/// The variants live under the combined digest, so a digest of a
/// single object cannot reach them: the scope is resolved by label
/// (issue #418).
#[tokio::test]
async fn a_purge_of_a_path_drops_the_primary_and_its_variants() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    // The primary slot and one variant of the same path.
    let primary = test_key_with("/a.css", "gzip");
    store(storage, &primary, b"body").await;
    let mut variant = test_key_with("/a.css", "br");
    // The variant lives under the combined digest: the key carries
    // the variance, so its digest is not the path's primary one.
    variant.set_variance_key(key::encoding_variance(Some("br")));
    store(storage, &variant, b"body").await;

    let page = storage.catalog(&CacheEntryQuery::default());
    assert_eq!(page.total, 2, "the path holds two objects");

    let result = storage.purge_scope(&CachePurgeScope::Path {
        host: "example.com".to_string(),
        path: "/a.css".to_string(),
    });
    assert_eq!(result.removed, 2, "both objects must be removed");

    let page = storage.catalog(&CacheEntryQuery::default());
    assert_eq!(page.total, 0, "the catalog must not list them any more");
    assert_eq!(storage.memory_usage().1, 0, "the memory tier is empty");
}

/// A purge of a site drops every object of its hosts.
///
/// The scope is resolved with the router's own wildcard rule, so a
/// wildcard domain covers the hosts under it (issue #418).
#[tokio::test]
async fn a_purge_of_a_site_drops_every_object_of_its_hosts() {
    let dir = TempDir::new().expect("tempdir");
    let storage = storage(
        dir.path(),
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
        1024 * 1024,
    );
    let mut ours = test_key("/a.css");
    key::set_label(
        &mut ours,
        CacheEntryLabel::new("www.example.com", "/a.css", ""),
    );
    store(storage, &ours, b"body").await;
    let mut theirs = test_key("/b.css");
    key::set_label(
        &mut theirs,
        CacheEntryLabel::new("other.test", "/b.css", ""),
    );
    store(storage, &theirs, b"body").await;

    let result = storage.purge_scope(&CachePurgeScope::Site {
        domains: vec!["*.example.com".to_string()],
    });
    assert_eq!(result.removed, 1, "only our object is removed");

    let page = storage.catalog(&CacheEntryQuery::default());
    assert_eq!(page.total, 1, "the other object is still there");
    assert_eq!(page.entries[0].label.host, "other.test");
}

/// The catalog's row carries the object's freshness and its tier.
#[tokio::test]
async fn the_catalog_carries_the_freshness_and_the_tier() {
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
    let _ = storage.lookup(&key, &span).await.expect("lookup");

    let page = storage.catalog(&CacheEntryQuery::default());
    let row = &page.entries[0];
    assert!(row.in_memory, "the object is in the memory tier");
    assert!(!row.on_disk, "the object is not on the disk");
    assert_eq!(row.size, 4, "the object's size");
    assert!(row.created > 0, "the object has a creation time");
    assert!(
        row.fresh_until >= row.created,
        "the object stays fresh until after it was created"
    );
    assert_eq!(row.hits, 1, "the object was served once");
}

/// The hit counter of an entry goes up with every hit.
#[tokio::test]
async fn the_hit_counter_of_an_entry_goes_up() {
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
    for _ in 0..3 {
        let _ = storage.lookup(&key, &span).await.expect("lookup");
    }

    let page = storage.catalog(&CacheEntryQuery::default());
    assert_eq!(page.entries[0].hits, 3, "the counter counts the hits");
}
