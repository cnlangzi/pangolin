use super::*;

#[test]
fn a_nonce_is_a_replay_the_second_time() {
    let cache = NonceCache::new();
    assert!(!cache.is_replay("abc", 1_000));
    cache.remember("abc", 1_000, 300);
    assert!(cache.is_replay("abc", 1_001));
}

#[test]
fn a_nonce_outside_the_window_is_forgotten() {
    let cache = NonceCache::new();
    cache.remember("abc", 1_000, 300);
    // 300 seconds later the entry has expired.
    assert!(!cache.is_replay("abc", 1_301));
    assert!(cache.is_empty());
}

#[test]
fn different_nonces_do_not_collide() {
    let cache = NonceCache::new();
    cache.remember("abc", 1_000, 300);
    assert!(!cache.is_replay("abd", 1_000));
}
