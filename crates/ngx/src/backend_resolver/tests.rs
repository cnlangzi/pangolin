use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

impl BackendResolver {
    /// Expire a cached entry — the test helper for the
    /// stale-while-revalidate path.
    fn expire(&self, host: &str, port: u16) {
        if let Ok(mut cache) = self.cache.write()
            && let Some(entry) = cache.get_mut(host)
            && let Some(resolved) = entry.get_mut(&port)
        {
            let mut stale = (**resolved).clone();
            stale.valid_until = Instant::now() - Duration::from_secs(1);
            entry.insert(port, Arc::new(stale));
        }
    }
}

/// A lookup that counts its calls and answers from a fixed table.
struct CountingLookup {
    calls: AtomicUsize,
    addrs: Vec<IpAddr>,
    ttl: Duration,
}

impl CountingLookup {
    fn new(addrs: Vec<IpAddr>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            addrs,
            ttl: Duration::from_secs(60),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BackendLookup for CountingLookup {
    async fn lookup(&self, _host: &str) -> Result<(Vec<IpAddr>, Duration), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok((self.addrs.clone(), self.ttl))
    }
}

/// A name is resolved **once**, no matter how many requests ask
/// for it (issue #253).
///
/// The request path used to hand the name to `HttpPeer::new`,
/// which resolved it — synchronously, on the worker thread — on
/// every single request.
#[tokio::test]
async fn a_name_is_resolved_once_and_then_served_from_the_cache() {
    let lookup = CountingLookup::new(vec!["203.0.113.7".parse().unwrap()]);
    let resolver = Arc::new(BackendResolver::new(lookup.clone()));

    for _ in 0..10 {
        let addr = resolver.address("api.internal", 8080, 0).await.unwrap();
        assert_eq!(addr, "203.0.113.7:8080".parse::<SocketAddr>().unwrap());
    }

    assert_eq!(
        lookup.calls(),
        1,
        "ten requests must not mean ten DNS queries"
    );
}

/// A name that resolves to several addresses is walked on retry:
/// the first attempt dials the first address, the next one dials
/// the next.
#[tokio::test]
async fn a_name_with_several_addresses_is_walked_on_retry() {
    let lookup = CountingLookup::new(vec![
        "203.0.113.7".parse().unwrap(),
        "203.0.113.8".parse().unwrap(),
    ]);
    let resolver = Arc::new(BackendResolver::new(lookup));

    let first = resolver.address("api.internal", 80, 0).await.unwrap();
    let second = resolver.address("api.internal", 80, 1).await.unwrap();
    let third = resolver.address("api.internal", 80, 2).await.unwrap();

    assert_eq!(first.ip().to_string(), "203.0.113.7");
    assert_eq!(second.ip().to_string(), "203.0.113.8");
    assert_eq!(third.ip().to_string(), "203.0.113.7");
}

/// An IP literal is parsed, never resolved: a backend addressed
/// by an address must not cost a DNS query.
#[tokio::test]
async fn an_ip_literal_is_never_resolved() {
    let lookup = CountingLookup::new(vec!["203.0.113.7".parse().unwrap()]);
    let resolver = Arc::new(BackendResolver::new(lookup.clone()));

    let addr = resolver.address("10.0.0.1", 8080, 0).await.unwrap();
    assert_eq!(addr, "10.0.0.1:8080".parse::<SocketAddr>().unwrap());
    assert_eq!(lookup.calls(), 0, "an address is not a name");
}

/// An IPv6 literal keeps its address family — the peer has to
/// carry the brackets' contents, not `::1:8080`.
#[tokio::test]
async fn an_ipv6_literal_keeps_its_address_family() {
    let lookup = CountingLookup::new(vec!["203.0.113.7".parse().unwrap()]);
    let resolver = Arc::new(BackendResolver::new(lookup.clone()));

    let addr = resolver.address("::1", 8080, 0).await.unwrap();
    assert_eq!(addr, "[::1]:8080".parse::<SocketAddr>().unwrap());
    assert!(addr.is_ipv6());
    assert_eq!(lookup.calls(), 0);
}

/// A name that does not resolve is an **error**, never a panic:
/// the caller answers 502.
#[tokio::test]
async fn a_name_that_does_not_resolve_is_an_error() {
    struct Failing;
    #[async_trait]
    impl BackendLookup for Failing {
        async fn lookup(&self, _host: &str) -> Result<(Vec<IpAddr>, Duration), String> {
            Err("NXDOMAIN".to_string())
        }
    }
    let resolver = Arc::new(BackendResolver::new(Arc::new(Failing)));

    let err = resolver
        .address("nowhere.invalid", 80, 0)
        .await
        .unwrap_err();
    assert!(matches!(err, ResolveError::Failed { .. }), "{err}");
    assert!(err.to_string().contains("nowhere.invalid"), "{err}");
}

/// A stale entry is served while it is refreshed in the
/// background (issue #253).
///
/// The request does not wait for the resolver: the old addresses
/// stay in force until the refresh publishes new ones, so a slow
/// nameserver never delays a request.
#[tokio::test]
async fn a_stale_entry_is_served_while_it_is_refreshed() {
    let lookup = CountingLookup::new(vec!["203.0.113.7".parse().unwrap()]);
    let resolver = Arc::new(BackendResolver::new(lookup.clone()));

    // The first request resolves the name.
    let addr = resolver.address("api.internal", 80, 0).await.unwrap();
    assert_eq!(addr.ip().to_string(), "203.0.113.7");
    assert_eq!(lookup.calls(), 1);

    // The entry goes stale.
    resolver.expire("api.internal", 80);

    // The next request is served the **stale** address …
    let addr = resolver.address("api.internal", 80, 0).await.unwrap();
    assert_eq!(
        addr.ip().to_string(),
        "203.0.113.7",
        "a stale entry keeps serving the old addresses"
    );
    assert_eq!(
        lookup.calls(),
        1,
        "the request must not wait for the resolver"
    );

    // … and the refresh happens in the background.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while lookup.calls() < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        lookup.calls(),
        2,
        "the stale entry must be refreshed in the background"
    );
}

/// A failure is **shared** with everyone who waited for the
/// attempt (issue #253).
///
/// The waiters must not each resolve the name again: a backend
/// that does not resolve would make every concurrent request pay
/// the resolver's timeout in turn, so the tail of a burst waited
/// N times as long as the first request.
#[tokio::test]
async fn a_failure_is_shared_with_every_waiter() {
    /// A lookup that counts its calls, waits a little and fails.
    struct SlowFailure {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl BackendLookup for SlowFailure {
        async fn lookup(&self, _host: &str) -> Result<(Vec<IpAddr>, Duration), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            Err("NXDOMAIN".to_string())
        }
    }

    let lookup = Arc::new(SlowFailure {
        calls: AtomicUsize::new(0),
    });
    let resolver = Arc::new(BackendResolver::new(lookup.clone()));

    // Ten concurrent requests for a backend that does not resolve.
    let requests: Vec<_> = (0..10)
        .map(|_| resolver.address("api.internal", 80, 0))
        .collect();
    let results = futures_util::future::join_all(requests).await;

    assert!(
        results.iter().all(|r| r.is_err()),
        "every request must fail"
    );
    assert_eq!(
        lookup.calls.load(Ordering::SeqCst),
        1,
        "the waiters must share the one attempt, not each resolve again"
    );
}

/// A failed resolution is not cached: the next request tries
/// again, so a name that starts resolving is picked up without a
/// restart.
#[tokio::test]
async fn a_failed_resolution_is_not_cached() {
    struct Flaky {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl BackendLookup for Flaky {
        async fn lookup(&self, _host: &str) -> Result<(Vec<IpAddr>, Duration), String> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err("NXDOMAIN".to_string());
            }
            Ok((
                vec!["203.0.113.7".parse().unwrap()],
                Duration::from_secs(60),
            ))
        }
    }
    let resolver = Arc::new(BackendResolver::new(Arc::new(Flaky {
        calls: AtomicUsize::new(0),
    })));

    assert!(resolver.address("api.internal", 80, 0).await.is_err());
    let addr = resolver.address("api.internal", 80, 0).await.unwrap();
    assert_eq!(addr.ip().to_string(), "203.0.113.7");
}

/// The resolver's configuration comes from the system's
/// `/etc/resolv.conf` — a backend is often an internal name the
/// public resolvers cannot answer (issue #253).
///
/// `ResolverConfig::default()` carries **no** nameservers, so a
/// resolver built from it cannot answer anything.
#[test]
fn the_resolver_configuration_comes_from_the_system() {
    let (config, _opts) = read_system_conf().expect("the system has a resolv.conf");
    assert!(
        !config.name_servers.is_empty(),
        "the system configuration must name at least one nameserver"
    );
}
