use super::*;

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
    assert_eq!(inner.top_paths.len(), MAX_PATHS);
    assert_eq!(inner.dropped_paths, 3);
}

#[test]
fn format_bytes_buckets() {
    assert_eq!(format_bytes(500), "500 B");
    assert_eq!(format_bytes(2048), "2.0 KB");
    assert!(format_bytes(3 * 1024 * 1024).contains("MB"));
}
