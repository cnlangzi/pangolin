//! The backend address resolver.
//!
//! A backend is addressed either by an **IP literal**
//! (`http://10.0.0.1:8080`) or by a **DNS name**
//! (`http://api.internal:8080`). pingora's `HttpPeer::new` resolves
//! its argument eagerly, with `std::net::ToSocketAddrs` — for a name
//! that is a synchronous, blocking `getaddrinfo`.
//!
//! `upstream_peer` is a per-request hook, so handing it a name meant
//! **one DNS query per request**, on a worker thread, and a panic
//! (not a 502) when the name did not resolve (issue #253).
//!
//! This module resolves a name **once** and caches the addresses:
//!
//! * the request path never resolves a name — it reads the cache;
//! * a name that resolves to several addresses is walked on retry, so
//!   one dead address does not take the backend down;
//! * a name that does not resolve is an **error**, not a panic;
//! * an IP literal is parsed, never resolved, and never cached.
//!
//! The resolver itself is [hickory-resolver](https://docs.rs/hickory-resolver)
//! 0.26 — asynchronous, so a resolution never blocks a worker thread —
//! configured from the system's `/etc/resolv.conf`, because a backend
//! is often an **internal** name the public resolvers cannot answer.
//!
//! The resolver reads `/etc/hosts` **once**, when it is built, and
//! consults it for every lookup. A name added to the hosts file while
//! the gateway runs is therefore not resolved until the gateway
//! restarts — the old `getaddrinfo` path re-read the file per lookup.

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hickory_resolver::TokioResolver;
use hickory_resolver::config::{ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::system_conf::read_system_conf;

/// How long a cached address list is served before it is resolved
/// again.
///
/// The DNS record's own TTL wins when the resolver reports one; this
/// is the floor, so a record with a very short TTL does not turn the
/// request path back into a resolver.
const MIN_TTL: Duration = Duration::from_secs(5);

/// How many background refresh failures pass between two warnings.
///
/// The first failure is logged, then every n-th — a broken
/// nameserver must not flood the log.
const REFRESH_LOG_EVERY: u64 = 100;

/// The addresses one backend host resolved to.
#[derive(Debug, Clone)]
pub struct ResolvedBackend {
    /// Every address the name resolved to, in the order the resolver
    /// returned them.
    ///
    /// The first one is the address the first attempt dials; a retry
    /// walks the list (see [`BackendResolver::address`]).
    pub addrs: Vec<SocketAddr>,
    /// When the entry stops being valid.
    pub valid_until: Instant,
}

/// Why a backend's address could not be produced.
///
/// Cloneable so that the **result** of one resolution attempt can be
/// handed to everyone who waited for it — a failure included.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ResolveError {
    /// The name has no address record.
    #[error("backend host {host} has no address record")]
    NoAddress {
        /// The host that did not resolve.
        host: String,
    },
    /// The resolver failed — a timeout, a broken nameserver, a
    /// malformed answer.
    #[error("backend host {host} could not be resolved: {reason}")]
    Failed {
        /// The host that did not resolve.
        host: String,
        /// What the resolver said.
        reason: String,
    },
    /// The resolver itself could not be built.
    #[error("the backend resolver could not be built: {reason}")]
    Unavailable {
        /// What went wrong.
        reason: String,
    },
}

/// The name resolution the resolver performs.
///
/// A trait so the cache can be tested with a resolver that counts its
/// calls — the property the request path depends on is "a name is
/// resolved once, not once per request".
#[async_trait]
pub trait BackendLookup: Send + Sync {
    /// The addresses `host` resolves to, and how long they are valid.
    async fn lookup(&self, host: &str) -> Result<(Vec<IpAddr>, Duration), String>;
}

/// A [`BackendLookup`] backed by hickory-resolver.
pub struct HickoryLookup {
    resolver: TokioResolver,
}

impl HickoryLookup {
    /// Build a lookup from an explicit resolver configuration.
    pub fn new(config: ResolverConfig, opts: ResolverOpts) -> Result<Self, ResolveError> {
        let resolver = TokioResolver::builder_with_config(config, TokioRuntimeProvider::default())
            .with_options(opts)
            .build()
            .map_err(|e| ResolveError::Unavailable {
                reason: e.to_string(),
            })?;
        Ok(Self { resolver })
    }

    /// Build a lookup from the system's `/etc/resolv.conf`.
    ///
    /// The system configuration is the right one for a backend: the
    /// name is often internal, and only the operator's own
    /// nameservers can answer it. `ResolverConfig::default()` would
    /// come with **no** nameservers at all, so it is not a fallback.
    pub fn from_system_conf() -> Result<Self, ResolveError> {
        let (config, opts) = read_system_conf().map_err(|e| ResolveError::Unavailable {
            reason: e.to_string(),
        })?;
        Self::new(config, opts)
    }
}

#[async_trait]
impl BackendLookup for HickoryLookup {
    async fn lookup(&self, host: &str) -> Result<(Vec<IpAddr>, Duration), String> {
        let lookup = self
            .resolver
            .lookup_ip(host)
            .await
            .map_err(|e| e.to_string())?;
        let addrs: Vec<IpAddr> = lookup.iter().collect();
        if addrs.is_empty() {
            return Err("no address record".to_string());
        }
        // The record's own TTL bounds how long the answer may be
        // served; `MIN_TTL` is the floor.
        let ttl = lookup
            .valid_until()
            .saturating_duration_since(Instant::now())
            .max(MIN_TTL);
        Ok((addrs, ttl))
    }
}

/// A lookup that cannot resolve anything.
///
/// Used when the system's resolver configuration could not be read:
/// the gateway still starts and still serves backends addressed by an
/// IP literal, and a backend addressed by a name answers 502 with the
/// reason.
pub struct UnavailableLookup {
    reason: String,
}

impl UnavailableLookup {
    /// The lookup that fails with `reason`.
    pub fn new(reason: String) -> Self {
        Self { reason }
    }
}

#[async_trait]
impl BackendLookup for UnavailableLookup {
    async fn lookup(&self, _host: &str) -> Result<(Vec<IpAddr>, Duration), String> {
        Err(self.reason.clone())
    }
}

/// The result of one resolution attempt.
///
/// Shared by everyone who waited for that attempt: a **failure** is
/// shared too, so a backend that does not resolve does not make every
/// waiter pay the resolver's timeout in turn (issue #253).
type AttemptResult = Result<Arc<ResolvedBackend>, ResolveError>;

/// The cached addresses of every backend: host → port → addresses.
type ResolvedCache = HashMap<String, HashMap<u16, Arc<ResolvedBackend>>>;

/// The resolution attempts in flight: host → port → the sender every
/// waiter subscribes to.
type InflightAttempts =
    HashMap<String, HashMap<u16, tokio::sync::watch::Sender<Option<AttemptResult>>>>;

/// Resolves backend host names to the socket addresses the gateway
/// dials.
///
/// The cache is the whole point: the request path reads it and never
/// resolves a name. A miss resolves **once** — concurrent requests
/// for the same host wait for that one resolution instead of each
/// starting their own — and an expired entry is served as it is while
/// it is refreshed in the background.
pub struct BackendResolver {
    lookup: Arc<dyn BackendLookup>,
    /// The cached addresses, per backend: host → port → addresses.
    ///
    /// The cache is **nested** so that a lookup names the host with a
    /// borrowed `&str` and the port as a number: the composite key
    /// the resolver used to build per request was an allocation per
    /// request (issue #338).
    cache: std::sync::RwLock<ResolvedCache>,
    /// The resolution attempt in flight per backend — the single-flight
    /// seam.
    ///
    /// The **sender** is held here so that a request that arrives
    /// while an attempt runs joins that attempt instead of starting
    /// its own: one resolution, one answer, one failure — shared by
    /// everyone who waited for it.
    ///
    /// Nested like the cache, for the same reason (issue #338).
    ///
    /// One entry per host that is being resolved; the map is bounded
    /// by the number of distinct backends, which is bounded by the
    /// number of sites.
    inflight: std::sync::Mutex<InflightAttempts>,
    /// How many background refreshes failed — the counter that keeps
    /// the warning at a bounded rate.
    refresh_failures: std::sync::Mutex<u64>,
}

impl BackendResolver {
    /// Build a resolver over a name lookup.
    pub fn new(lookup: Arc<dyn BackendLookup>) -> Self {
        Self {
            lookup,
            cache: std::sync::RwLock::new(HashMap::new()),
            inflight: std::sync::Mutex::new(HashMap::new()),
            refresh_failures: std::sync::Mutex::new(0),
        }
    }

    /// Build a resolver over the system's `/etc/resolv.conf`.
    pub fn from_system_conf() -> Result<Self, ResolveError> {
        Ok(Self::new(Arc::new(HickoryLookup::from_system_conf()?)))
    }

    /// The socket address to dial for one attempt at `host`.
    ///
    /// An IP literal is parsed and returned as is — it is never
    /// resolved and never cached. A name is served from the cache; a
    /// miss resolves it once and caches the answer, and an expired
    /// entry is served as it is while it is refreshed in the
    /// background.
    ///
    /// `attempt` walks the addresses of a name that resolved to
    /// several: the first attempt dials the first address, a retry
    /// dials the next one. That is what makes a name with a dead
    /// address survive.
    pub async fn address(
        self: &Arc<Self>,
        host: &str,
        port: u16,
        attempt: usize,
    ) -> Result<SocketAddr, ResolveError> {
        // An IP literal is not a name: no lookup, no cache.
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(SocketAddr::new(ip, port));
        }
        // The name is lower-cased once: DNS names are case-insensitive
        // and the cache is keyed by the lower-cased name. A name that
        // is already lower-case — the common case — costs no
        // allocation (issue #338).
        let host = lowercase_host(host);
        let resolved = self.resolve(&host, port).await?;
        let index = attempt % resolved.addrs.len();
        Ok(resolved.addrs[index])
    }

    /// The cached addresses of a backend, resolving them if the cache
    /// has none.
    ///
    /// A **fresh** entry is served straight away. A **stale** entry —
    /// one whose TTL has passed — is served as it is and refreshed in
    /// the background: the request does not wait for the resolver
    /// (stale-while-revalidate). Only a backend the gateway has never
    /// resolved makes a request wait for the resolver.
    async fn resolve(
        self: &Arc<Self>,
        host: &str,
        port: u16,
    ) -> Result<Arc<ResolvedBackend>, ResolveError> {
        if let Some(fresh) = self.fresh(host, port) {
            return Ok(fresh);
        }
        if let Some(stale) = self.stale(host, port) {
            self.refresh_in_background(host, port);
            return Ok(stale);
        }
        // Single-flight: the first request for a host resolves it and
        // the others **join that attempt** — one resolution, one
        // answer. A failure is shared too: a backend that does not
        // resolve must not make every waiter pay the resolver's
        // timeout in turn.
        let (leader, sender, mut receiver) = self.join_attempt(host, port);
        if !leader {
            // Wait for the attempt's result.
            let _ = receiver.wait_for(|result| result.is_some()).await;
            return match receiver.borrow().clone() {
                Some(result) => result,
                // The attempt died without publishing a result — a
                // panic in the lookup. The waiter answers with an
                // error rather than panicking itself.
                None => Err(ResolveError::Failed {
                    host: host.to_string(),
                    reason: "the resolution attempt did not complete".to_string(),
                }),
            };
        }
        // The leader resolves, publishes the answer to the waiters
        // and retires the attempt: the next request starts a fresh
        // one, so a name that starts resolving is picked up without a
        // restart.
        let result = self.resolve_now(host, port).await;
        let _ = sender.send(Some(result.clone()));
        self.retire_attempt(host, port);
        if let Ok(resolved) = &result {
            self.store(host, port, resolved.clone());
        }
        result
    }

    /// Join the resolution attempt in flight for a backend, or start
    /// one.
    ///
    /// Returns `(is_leader, sender, receiver)`: the leader resolves
    /// and publishes, the others wait for what it publishes.
    fn join_attempt(
        &self,
        host: &str,
        port: u16,
    ) -> (
        bool,
        tokio::sync::watch::Sender<Option<AttemptResult>>,
        tokio::sync::watch::Receiver<Option<AttemptResult>>,
    ) {
        let mut inflight = match self.inflight.lock() {
            Ok(guard) => guard,
            // A poisoned lock must not take the gateway down: the map
            // is a registry of attempts, and a fresh one does the job.
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(per_host) = inflight.get(host)
            && let Some(sender) = per_host.get(&port)
        {
            return (false, sender.clone(), sender.subscribe());
        }
        let (sender, receiver) = tokio::sync::watch::channel(None);
        inflight
            .entry(host.to_string())
            .or_default()
            .insert(port, sender.clone());
        (true, sender, receiver)
    }

    /// Retire the attempt in flight for a backend.
    ///
    /// The attempt is retired once it published its result: the next
    /// request starts a fresh one.
    fn retire_attempt(&self, host: &str, port: u16) {
        let mut inflight = match self.inflight.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // The host's entry goes with its last attempt: the registry
        // holds the **live** attempts, not a trace of every host that
        // was ever resolved (issue #338).
        let empty = match inflight.get_mut(host) {
            Some(per_host) => {
                per_host.remove(&port);
                per_host.is_empty()
            }
            None => return,
        };
        if empty {
            inflight.remove(host);
        }
    }

    /// Resolve a backend now.
    async fn resolve_now(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Arc<ResolvedBackend>, ResolveError> {
        let (addrs, ttl) =
            self.lookup
                .lookup(host)
                .await
                .map_err(|reason| ResolveError::Failed {
                    host: host.to_string(),
                    reason,
                })?;
        if addrs.is_empty() {
            return Err(ResolveError::NoAddress {
                host: host.to_string(),
            });
        }
        Ok(Arc::new(ResolvedBackend {
            addrs: addrs
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect(),
            valid_until: Instant::now() + ttl,
        }))
    }

    /// Refresh a stale entry in the background.
    ///
    /// The stale addresses stay in force: a refresh that fails keeps
    /// the old entry, and the failure is logged at a bounded rate —
    /// one line for the first failure and then every
    /// [`REFRESH_LOG_EVERY`]th, so a broken nameserver cannot flood
    /// the log.
    fn refresh_in_background(self: &Arc<Self>, host: &str, port: u16) {
        // The runtime handle comes **first**: without one there is
        // nothing to spawn, and an attempt that was enqueued but never
        // ran would block every later request for the same backend.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            // No runtime to run the refresh on — the stale entry stays
            // and the next request refreshes it in the foreground.
            return;
        };
        // An attempt is already running: it publishes the new
        // addresses when it finishes, so there is nothing to spawn.
        // The check is **before** the spawn — every request that hit a
        // stale entry used to spawn a task that then joined the
        // running attempt (issue #338).
        if self.attempt_in_flight(host, port) {
            return;
        }
        let this = self.clone();
        let host = host.to_string();
        handle.spawn(async move {
            // Join the attempt in flight: a refresh that is already
            // running answers this one.
            let (leader, sender, mut receiver) = this.join_attempt(&host, port);
            if !leader {
                let _ = receiver.wait_for(|result| result.is_some()).await;
                return;
            }
            let result = this.resolve_now(&host, port).await;
            let _ = sender.send(Some(result.clone()));
            this.retire_attempt(&host, port);
            match result {
                Ok(resolved) => this.store(&host, port, resolved),
                Err(e) => {
                    // The stale addresses stay in force; the failure
                    // is logged at a bounded rate.
                    if this.record_refresh_failure() {
                        log::warn!("backend resolver: {} could not be refreshed: {e}", host);
                    }
                }
            }
        });
    }

    /// Whether a resolution attempt for the backend is running.
    fn attempt_in_flight(&self, host: &str, port: u16) -> bool {
        let inflight = match self.inflight.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        inflight
            .get(host)
            .is_some_and(|per_host| per_host.contains_key(&port))
    }

    /// Count one refresh failure; `true` when it should be logged.
    fn record_refresh_failure(&self) -> bool {
        let mut failures = match self.refresh_failures.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *failures += 1;
        let n = *failures;
        n == 1 || n.is_multiple_of(REFRESH_LOG_EVERY)
    }

    /// The cached addresses of a backend, when they are still valid.
    fn fresh(&self, host: &str, port: u16) -> Option<Arc<ResolvedBackend>> {
        let cache = self.cache.read().ok()?;
        let entry = cache.get(host)?.get(&port)?;
        if entry.valid_until > Instant::now() {
            return Some(entry.clone());
        }
        None
    }

    /// The cached addresses of a backend, whether they are still valid
    /// or not.
    fn stale(&self, host: &str, port: u16) -> Option<Arc<ResolvedBackend>> {
        let cache = self.cache.read().ok()?;
        cache.get(host)?.get(&port).cloned()
    }

    /// Publish the addresses of a backend.
    fn store(&self, host: &str, port: u16, resolved: Arc<ResolvedBackend>) {
        if let Ok(mut cache) = self.cache.write() {
            cache
                .entry(host.to_string())
                .or_default()
                .insert(port, resolved);
        }
    }
}

/// The lower-cased form of a host name, borrowed when it already is
/// one.
///
/// DNS names are case-insensitive, so the cache is keyed by the
/// lower-cased name. A name that carries an upper-case letter costs
/// one copy; a name that does not — the common case — costs none
/// (issue #338).
fn lowercase_host(host: &str) -> Cow<'_, str> {
    if host.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(host.to_ascii_lowercase())
    } else {
        Cow::Borrowed(host)
    }
}

#[cfg(test)]
mod tests;
