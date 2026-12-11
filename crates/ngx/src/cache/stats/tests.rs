use super::*;

#[test]
fn the_counters_read_back_what_they_recorded() {
    let counters = CacheCounters::new();
    counters.record_hit();
    counters.record_hit();
    counters.record_miss();
    counters.record_deferred();
    counters.record_store();
    counters.record_eviction();
    counters.record_error();

    let snapshot = counters.snapshot();
    assert_eq!(snapshot.hits, 2);
    assert_eq!(snapshot.misses, 1);
    assert_eq!(snapshot.deferred, 1);
    assert_eq!(snapshot.stores, 1);
    assert_eq!(snapshot.evictions, 1);
    assert_eq!(snapshot.errors, 1);
}

#[test]
fn the_occupancy_is_published_as_a_pair() {
    let counters = CacheCounters::new();
    counters.set_memory_usage(1024, 4);
    counters.set_disk_usage(4096, 2);

    let snapshot = counters.snapshot();
    assert_eq!(snapshot.memory_bytes, 1024);
    assert_eq!(snapshot.memory_entries, 4);
    assert_eq!(snapshot.disk_bytes, 4096);
    assert_eq!(snapshot.disk_entries, 2);
}
