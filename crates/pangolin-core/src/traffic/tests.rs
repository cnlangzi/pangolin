use super::*;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// Counts the allocations of the measured section.
///
/// The counter is **thread local** and off by default, so the rest
/// of the binary — and every other thread — is unaffected.
///
/// The allocator is process wide, and it lives here because
/// [`Inner::record`] is private: an integration-test binary cannot
/// reach it, so the counting allocator has to sit in the crate's own
/// unit-test binary.
struct CountingAllocator;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn count_one() {
    let _ = COUNTING.try_with(|counting| {
        if counting.get() {
            let _ = ALLOCATIONS.try_with(|allocs| allocs.set(allocs.get() + 1));
        }
    });
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_one();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_one();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_one();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The allocations of `f`, and nothing else.
fn allocations_of(f: impl FnOnce()) -> usize {
    ALLOCATIONS.with(|allocs| allocs.set(0));
    COUNTING.with(|counting| counting.set(true));
    f();
    COUNTING.with(|counting| counting.set(false));
    ALLOCATIONS.with(|allocs| allocs.get())
}

impl TrafficHub {
    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn active(&self) -> u64 {
        self.active.load(Ordering::Relaxed)
    }
}

fn sample(host: &str, status: u16, dur: u64) -> TrafficSample {
    TrafficSample {
        host: host.into(),
        path: Some("/".into()),
        method: TrafficMethod::Get,
        status,
        duration_ms: dur,
        bytes_in: 10,
        bytes_out: 100,
        route: TrafficRoute::Direct,
        kind: TrafficKind::Http,
        tls: false,
        host_known: true,
    }
}

fn wait_until(hub: &TrafficHub, pred: impl Fn(&TrafficSnapshot) -> bool) -> TrafficSnapshot {
    for _ in 0..80 {
        let snap = hub.snapshot();
        if pred(&snap) {
            return (*snap).clone();
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("traffic aggregator did not publish expected snapshot");
}

#[test]
fn classify_route_prefixes() {
    assert_eq!(classify_route("tun:office"), TrafficRoute::Tunnel);
    assert_eq!(
        classify_route("direct:127.0.0.1:8080"),
        TrafficRoute::Direct
    );
    assert_eq!(classify_route("file:///var/www"), TrafficRoute::File);
    assert_eq!(classify_route(""), TrafficRoute::Unknown);
    assert_eq!(classify_route("http://x"), TrafficRoute::Direct);
}

#[test]
fn normalize_path_strips_query_and_truncates() {
    assert_eq!(normalize_path("/a?x=1"), "/a");
    assert_eq!(normalize_path("/a#frag"), "/a");
    let long = format!("/{}", "x".repeat(PATH_MAX_LEN + 40));
    let out = normalize_path(&long);
    assert_eq!(out.len(), PATH_MAX_LEN);
}

#[test]
fn method_parse() {
    assert_eq!(TrafficMethod::parse("GET"), TrafficMethod::Get);
    assert_eq!(TrafficMethod::parse("TRACE"), TrafficMethod::Other);
}

#[test]
fn quantile_none_below_min_samples() {
    let mut b = [0u64; 13];
    b[3] = QUANTILE_MIN_SAMPLES - 1;
    assert!(quantile(&b, 0.95).is_none());
}

#[test]
fn quantile_p95_in_expected_bucket() {
    let mut b = [0u64; 13];
    // 50 samples in the 50ms bucket (index of bound 50 is 4),
    // 50 in the 100ms bucket. p95 should land in the upper half.
    b[4] = 50;
    b[5] = 50;
    let p95 = quantile(&b, 0.95).expect("enough samples");
    assert!(p95 >= 50.0, "p95={p95}");
    assert!(p95 <= 100.0, "p95={p95}");
}

#[test]
fn ring_zero_fills_gaps() {
    let mut r = Ring::new();
    r.add(0, 5, 0, 0);
    r.add(3, 1, 0, 0);
    assert_eq!(r.req[1], 0);
    assert_eq!(r.req[2], 0);
    assert_eq!(r.req[3], 1);
}

#[test]
fn hub_records_and_snapshots() {
    let hub = TrafficHub::new(true);
    hub.on_start();
    assert_eq!(hub.active(), 1);
    hub.on_finish(sample("a.example.com", 200, 12));
    let snap = wait_until(&hub, |s| s.requests_total >= 1);
    assert_eq!(snap.requests_total, 1);
    assert_eq!(snap.status_2xx, 1);
    assert_eq!(snap.route_direct_req, 1);
    assert_eq!(snap.by_host.len(), 1);
    assert_eq!(snap.by_host[0].host, "a.example.com");
    assert_eq!(hub.active(), 0);
    assert_eq!(hub.dropped(), 0);
}

#[test]
fn unknown_host_does_not_occupy_by_host() {
    let hub = TrafficHub::new(true);
    let mut s = sample(UNKNOWN_HOST, 404, 1);
    s.host_known = false;
    hub.on_start();
    hub.on_finish(s);
    let snap = wait_until(&hub, |x| x.unknown_req >= 1);
    assert!(snap.by_host.is_empty());
    assert_eq!(snap.status_4xx, 1);
}

#[test]
fn host_avg_ignores_websocket_duration() {
    let mut inner = Inner::new(Instant::now());
    inner.record(sample("a.example.com", 200, 10), Instant::now());
    let mut ws = sample("a.example.com", 101, 60_000);
    ws.kind = TrafficKind::Websocket;
    ws.path = None;
    inner.record(ws, Instant::now());
    let row = inner.by_host.get("a.example.com").expect("host row");
    assert_eq!(row.req, 2);
    assert_eq!(row.http_req, 1);
    assert_eq!(row.latency_sum_ms.checked_div(row.http_req), Some(10));
}

#[test]
fn websocket_excluded_from_histogram_and_rps() {
    let hub = TrafficHub::new(true);
    let mut s = sample("ws.example.com", 101, 60_000);
    s.kind = TrafficKind::Websocket;
    hub.on_start();
    hub.on_finish(s);
    let snap = wait_until(&hub, |x| x.ws_req >= 1);
    assert_eq!(snap.requests_total, 1);
    assert!(snap.p95_ms.is_none(), "ws must not enter the histogram");
    assert_eq!(snap.rps, 0.0);
}

/// A cache hit is counted under the cache route, not under the
/// route the site would have taken (issue #260).
#[test]
fn a_cache_hit_is_counted_under_the_cache_route() {
    let mut inner = Inner::new(Instant::now());
    let mut hit = sample("a.example.com", 200, 0);
    hit.route = TrafficRoute::Cache;
    inner.record(hit, Instant::now());
    inner.record(sample("a.example.com", 200, 12), Instant::now());

    assert_eq!(inner.route_cache_req, 1);
    assert_eq!(inner.route_cache_bytes, 100);
    assert_eq!(inner.route_direct_req, 1);
    assert_eq!(inner.route_direct_bytes, 100);
}

/// A cache hit does not enter the latency histogram (issue #260).
///
/// Its duration is microseconds: mixed into the distribution, it
/// would pull the p95 down to nothing and say nothing about how
/// slow the origin is. The request count still grows.
#[test]
fn a_cache_hit_is_counted_but_does_not_enter_the_histogram() {
    let mut inner = Inner::new(Instant::now());
    let mut hit = sample("a.example.com", 200, 0);
    hit.route = TrafficRoute::Cache;
    inner.record(hit, Instant::now());

    assert_eq!(inner.requests_total, 1, "the request is still counted");
    assert_eq!(inner.latency_count, 0, "the hit must not be timed");
    assert_eq!(inner.latency_sum_ms, 0);
    assert_eq!(inner.latency_buckets.iter().sum::<u64>(), 0);
}

/// The host's average latency describes the requests that reached
/// an origin — a cache hit is not one of them.
#[test]
fn the_host_average_ignores_the_cache_hits() {
    let mut inner = Inner::new(Instant::now());
    let mut hit = sample("a.example.com", 200, 0);
    hit.route = TrafficRoute::Cache;
    inner.record(hit, Instant::now());
    inner.record(sample("a.example.com", 200, 10), Instant::now());

    let row = inner.by_host.get("a.example.com").expect("host row");
    assert_eq!(row.req, 2, "both requests are counted");
    assert_eq!(row.http_req, 1, "only the origin-served one is timed");
    assert_eq!(row.latency_sum_ms.checked_div(row.http_req), Some(10));
}

#[test]
fn reset_clears_totals_not_active() {
    let hub = TrafficHub::new(true);
    hub.on_start();
    hub.on_finish(sample("a.example.com", 200, 3));
    wait_until(&hub, |s| s.requests_total >= 1);
    hub.on_start();
    assert_eq!(hub.active(), 1);
    hub.request_reset();
    let snap = wait_until(&hub, |s| s.requests_total == 0);
    assert_eq!(snap.requests_total, 0);
    assert_eq!(hub.active(), 1, "reset must not clear inflight");
    hub.on_finish(sample("a.example.com", 200, 3));
    assert_eq!(hub.active(), 0);
}

#[test]
fn disabled_hub_is_noop() {
    let hub = TrafficHub::new(false);
    hub.on_start();
    hub.on_finish(sample("a.example.com", 200, 1));
    std::thread::sleep(Duration::from_millis(50));
    let snap = hub.snapshot();
    assert!(!snap.enabled);
    assert_eq!(snap.requests_total, 0);
    assert_eq!(hub.active(), 0);
}

#[test]
fn host_cap_increments_dropped_hosts() {
    let mut inner = Inner::new(Instant::now());
    for i in 0..(MAX_HOSTS + 5) {
        let mut s = sample(&format!("h{i}.example.com"), 200, 1);
        s.path = None;
        inner.record(s, Instant::now());
    }
    assert_eq!(inner.by_host.len(), MAX_HOSTS);
    assert_eq!(inner.dropped_hosts, 5);
}

#[test]
fn path_cap_increments_dropped_paths() {
    let mut inner = Inner::new(Instant::now());
    for i in 0..(MAX_PATHS + 3) {
        let mut s = sample("a.example.com", 200, 1);
        s.path = Some(format!("/p{i}"));
        inner.record(s, Instant::now());
    }
    assert_eq!(inner.top_paths_len, MAX_PATHS);
    assert_eq!(inner.dropped_paths, 3);
}

/// The cap counts **pairs**, not hosts: a host with many paths
/// spends the budget faster than a host with one, and a pair that
/// does not fit is counted once.
#[test]
fn path_cap_counts_pairs_across_hosts() {
    let mut inner = Inner::new(Instant::now());
    for i in 0..MAX_PATHS {
        let host = if i % 2 == 0 {
            "a.example.com"
        } else {
            "b.example.com"
        };
        let mut s = sample(host, 200, 1);
        s.path = Some(format!("/p{i}"));
        inner.record(s, Instant::now());
    }
    assert_eq!(inner.top_paths_len, MAX_PATHS, "the pairs are capped");
    assert_eq!(inner.top_paths.len(), 2, "two hosts hold the pairs");
    assert_eq!(inner.dropped_paths, 0);

    // One more pair does not fit.
    let mut s = sample("c.example.com", 200, 1);
    s.path = Some("/overflow".into());
    inner.record(s, Instant::now());
    assert_eq!(inner.top_paths_len, MAX_PATHS);
    assert_eq!(inner.dropped_paths, 1);
}

/// The aggregator publishes at most one snapshot per tick.
///
/// Publishing clones every host and path row and sorts them, so a
/// snapshot per batch costs more than the aggregation it follows: on
/// a busy gateway the aggregator fell behind, the side channel
/// filled up and samples were dropped (issue #336).
///
/// The samples are fed one at a time through a rendezvous channel:
/// the producer's `send` only returns once the aggregator has taken
/// the sample, so the aggregator really does wake up once per
/// sample — the shape a busy gateway produces. With a long interval
/// exactly one snapshot is due: the first one, which must not wait
/// for the interval.
#[test]
fn traffic_aggregator_publishes_at_most_once_per_tick() {
    let (tx, rx) = mpsc::sync_channel(0);
    let published = Arc::new(parking_lot::RwLock::new(Arc::new(
        TrafficSnapshot::default(),
    )));
    let shutdown = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicU64::new(0));
    let active = Arc::new(AtomicU64::new(0));

    let handle = std::thread::spawn(move || {
        aggregator_loop(
            rx,
            Instant::now(),
            published,
            shutdown,
            dropped,
            active,
            Duration::from_secs(3600),
        )
    });

    for i in 0..10_000 {
        tx.send(Msg::Sample(sample(&format!("h{i}.example.com"), 200, 1)))
            .unwrap();
    }
    // Closing the channel ends the loop: the aggregator sees the
    // disconnect instead of waiting for the next sample.
    drop(tx);

    let publishes = handle.join().expect("aggregator thread");
    assert!(
        publishes <= 2,
        "10 000 samples must not turn into a snapshot storm (published {publishes})"
    );
    assert_eq!(
        publishes, 1,
        "with a long interval only the first snapshot is due"
    );
}

/// A known `(host, path)` pair costs no allocation.
///
/// The aggregator's hot path runs once per request; copying the host
/// and the path for every sample is what made the side channel
/// allocate at a rate the proxy pays for (issue #336).
#[test]
fn traffic_record_existing_key_does_not_allocate() {
    let mut inner = Inner::new(Instant::now());

    // The first sighting pays for the pair. The sample is built
    // outside the measured section — its own strings are the
    // caller's, not the aggregator's.
    let first_sample = sample("a.example.com", 200, 12);
    let first = allocations_of(|| {
        inner.record(first_sample, Instant::now());
    });
    assert!(first > 0, "the first sighting has to store the pair");

    // The second sighting finds the pair: there is nothing to copy.
    let second_sample = sample("a.example.com", 200, 12);
    let second = allocations_of(|| {
        inner.record(second_sample, Instant::now());
    });
    assert_eq!(second, 0, "a known pair must not touch the allocator");
}

#[test]
fn format_bytes_buckets() {
    assert_eq!(format_bytes(500), "500 B");
    assert_eq!(format_bytes(2048), "2.0 KB");
    assert!(format_bytes(3 * 1024 * 1024).contains("MB"));
}
