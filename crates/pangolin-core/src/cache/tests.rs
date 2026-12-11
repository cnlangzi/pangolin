use super::*;

#[test]
fn the_hit_rate_of_an_idle_cache_is_zero() {
    let stats = CacheStats::default();
    assert_eq!(stats.hit_rate(), 0.0);
}

#[test]
fn the_hit_rate_counts_the_lookups() {
    let stats = CacheStats {
        hits: 3,
        misses: 1,
        ..CacheStats::default()
    };
    assert_eq!(stats.hit_rate(), 0.75);
}
