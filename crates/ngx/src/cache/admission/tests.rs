use super::*;

/// The counters a policy counts into.
fn counters() -> Arc<CacheCounters> {
    Arc::new(CacheCounters::new())
}

fn key_for(path: &str) -> CacheKey {
    super::super::key::primary_key("http", "example.com", path)
}

#[test]
fn a_key_below_the_threshold_is_deferred() {
    let policy = HotAdmissionPolicy::new(2, Duration::from_secs(3600), counters());
    let key = key_for("/a.css");
    assert_eq!(policy.observe(&key), Decision::Defer { observed: 1 });
    assert_eq!(policy.observe(&key), Decision::Ready { observed: 2 });
}

#[test]
fn a_threshold_of_one_stores_the_first_observation() {
    let policy = HotAdmissionPolicy::new(1, Duration::from_secs(3600), counters());
    assert_eq!(
        policy.observe(&key_for("/a.css")),
        Decision::Ready { observed: 1 }
    );
}

#[test]
fn a_threshold_of_zero_stores_everything() {
    let policy = HotAdmissionPolicy::new(0, Duration::from_secs(3600), counters());
    assert_eq!(
        policy.observe(&key_for("/a.css")),
        Decision::Ready { observed: 1 }
    );
}

/// The count of a key that was hot and then went quiet falls back,
/// and the key is judged cold again — the half-life is the whole
/// point of the decay.
#[test]
fn a_key_that_went_quiet_is_no_longer_hot() {
    let half_life = Duration::from_millis(50);
    let policy = HotAdmissionPolicy::new(2, half_life, counters());
    let key = key_for("/a.css");
    assert_eq!(policy.observe(&key), Decision::Defer { observed: 1 });
    assert_eq!(policy.observe(&key), Decision::Ready { observed: 2 });

    // Idle for several half-lives: the count of two observations
    // decays to nothing, so the next observation starts the key
    // over.
    std::thread::sleep(half_life * 6);
    assert_eq!(
        policy.observe(&key),
        Decision::Defer { observed: 1 },
        "a key that went quiet must fall back below the threshold"
    );
}

#[test]
fn two_keys_are_counted_separately() {
    let policy = HotAdmissionPolicy::new(2, Duration::from_secs(3600), counters());
    assert_eq!(
        policy.observe(&key_for("/a.css")),
        Decision::Defer { observed: 1 }
    );
    assert_eq!(
        policy.observe(&key_for("/b.css")),
        Decision::Defer { observed: 1 }
    );
    assert_eq!(
        policy.observe(&key_for("/a.css")),
        Decision::Ready { observed: 2 }
    );
}

/// A miss that was not hot enough is counted as such (issue #260).
///
/// The operator has to see it apart from the misses that became
/// entries: "the cache is not used" and "the cache is used, but
/// the files are cold" are two different problems.
#[test]
fn a_deferred_miss_is_counted() {
    let stats = counters();
    let policy = HotAdmissionPolicy::new(2, Duration::from_secs(3600), stats.clone());
    let key = key_for("/a.css");

    assert_eq!(policy.observe(&key), Decision::Defer { observed: 1 });
    assert_eq!(stats.snapshot().deferred, 1);

    // The second observation is hot enough: the key is stored.
    assert_eq!(policy.observe(&key), Decision::Ready { observed: 2 });
    assert_eq!(
        stats.snapshot().deferred,
        1,
        "a stored entry is not a deferral"
    );
}

#[test]
fn the_decay_rounds_to_the_nearest_count() {
    // A count of one survives the short idle between two
    // requests — rounding it down would kill it.
    assert_eq!(
        decay(1, Duration::from_millis(1), Duration::from_secs(1)),
        1
    );
    // Two observations, one half-life of idleness: the count of
    // two halves to one.
    assert_eq!(decay(2, Duration::from_secs(1), Duration::from_secs(1)), 1);
    // Two half-lives: it halves again, and rounds to nothing.
    assert_eq!(decay(2, Duration::from_secs(3), Duration::from_secs(1)), 0);
    // A zero half-life means no heat at all.
    assert_eq!(decay(5, Duration::from_secs(1), Duration::ZERO), 0);
}
