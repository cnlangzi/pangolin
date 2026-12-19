//! In-memory indexes built from the SQL tables at startup (and rebuilt
//! on admin-triggered reload).
//!
//! **Devin's design**: a single `domainIndex` map keyed by the raw domain
//! string (including wildcard literals like `*.example.com`). Wildcard
//! lookups do not need a separate list — `lookup_site` rewrites the host
//! key on miss and re-queries the same map.
//!
//! This is intentionally simpler than the originally-proposed
//! `domainIndex + wildcardList` design (over-engineered, removed).
//!
//! v2: the in-memory `token` index is gone. WS auth is now a single
//! `auth_tun(name, token)` SQL query against the `tun` table, so there
//! is no need to mirror tokens into memory on startup.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::normalize::normalize_host;
use crate::provider::{GlobalProviderConfig, SiteProviderConfig, SiteProviderOverride};
use crate::proxy::BackendTarget;
use crate::ratelimit::{IpRule, RateLimitPolicy, SiteLimitConfig, build_limit_configs};
use crate::types::{Domain, Site};

/// Site + its domains, as assembled in `Indexes::build`.
/// Used for `rebuild_tun_index` which needs the relationship.
#[derive(Debug, Clone)]
struct SiteWithDomains {
    site: Arc<Site>,
    domains: Vec<Arc<Domain>>,
}

/// All in-memory indexes. Published as an `arc_swap::ArcSwap<Indexes>`
/// in `App::indexes` at the `pangolin-core` layer, for lock-free reads
/// and atomic reload (see `docs/design/routing-and-index.md`): a
/// request takes the revision with `load_full()` and a reload publishes
/// a new one with a single `swap()` (issue #331).
#[derive(Debug, Default, Clone)]
pub struct Indexes {
    /// domain (exact or `*.wildcard` literal) → Site
    pub domain: HashMap<String, Arc<Site>>,
    /// tun_name → domains that route through that tun
    pub tun: HashMap<String, Vec<Arc<Domain>>>,
    /// site name → effective rate-limit configuration (policy + IP
    /// rules).
    ///
    /// Built in the same pass that assembles the site index, so a
    /// reload swaps the routing table and the limits together — a
    /// request never sees the policy of one revision and the rules of
    /// another. One entry per site; a site without a policy row gets
    /// the default (limits off) policy.
    pub limits: HashMap<String, Arc<SiteLimitConfig>>,
    /// site name → effective provider configuration (which provider
    /// is in front of the site, the custom header names, the
    /// origin-guard switch and the site's manual allow ranges).
    ///
    /// Built in the same pass as `limits` and `domain`, so a reload
    /// swaps the routing table, the limits and the provider
    /// configuration together. One entry per site; a site without an
    /// override inherits the global defaults.
    pub providers: HashMap<String, Arc<SiteProviderConfig>>,
    /// site name → the first-level header names the site's provider
    /// consults.
    ///
    /// Precomputed when the revision is built: the request path used
    /// to build the list per request — a `Vec<String>` of names, and
    /// a `HashMap<String, String>` of the values it read off the
    /// request (issue #253). The names travel with the routing
    /// revision, so the request path reads them from here.
    ///
    /// One entry per site, exactly like [`Indexes::providers`]: the
    /// two maps are built from the same configurations, so a site
    /// always has both.
    pub provider_headers: HashMap<String, Arc<[String]>>,
    /// site name → the site's backend, parsed once.
    ///
    /// Precomputed when the revision is built: the request path used
    /// to parse the site's backend on **every** request — the target,
    /// the tunnel name, the access-log label and the backend's
    /// authority were all rebuilt per request (issue #338). The parse
    /// depends only on the site's configuration, so it belongs to the
    /// revision, next to the provider headers above.
    ///
    /// One entry per site, exactly like [`Indexes::providers`]: the
    /// two maps are built from the same sites, so a site always has
    /// both.
    pub backends: HashMap<String, Arc<SiteBackend>>,
    /// The domains that route through a tunnel — the subset of
    /// `domain` whose owning site has a `tun_name:` backend prefix.
    ///
    /// The set holds the **exact domain literals** of `domain`
    /// (wildcard literals included); the suffix match happens at
    /// lookup time in [`host_matches_set`].
    ///
    /// It lives inside the routing revision on purpose: the TLS ALPN
    /// callback reads it on the handshake path and the request path
    /// reads `domain`, and both have to agree on whether a host is
    /// tunnel-backed. Publishing them together removes the window in
    /// which the routing table already knew about a tunnel site while
    /// the handshake still classified it as direct (issue #212).
    pub tunnel_domains: Arc<HashSet<String>>,
    /// The tunnel node that serves each tunnel-backed domain — the
    /// same classification as [`Indexes::tunnel_domains`], resolved to
    /// the tun.
    ///
    /// The ALPN callback needs the tun to learn **which transport** its
    /// session runs on: a QUIC tunnel can negotiate h2, a
    /// WebSocket/yamux tunnel cannot. The map is built in the same
    /// pass as `tunnel_domains` out of the same `domain` map, so the
    /// two views can never disagree about which domains are
    /// tunnel-backed.
    pub tunnel_hosts: Arc<HashMap<String, String>>,
}

/// A site's backend, parsed once when the routing revision is built.
///
/// The four values are the ones the request path used to rebuild on
/// every request: the target it dials, the tunnel it is reached
/// through, the label the access log carries and the authority the
/// `Host` header names.
#[derive(Debug, Clone)]
pub struct SiteBackend {
    /// The parsed target.
    ///
    /// `Err` carries the **formatted** parse error of a backend the
    /// gateway cannot route to. The request path answers it with a
    /// 502 and logs the very text the parse error used to produce, so
    /// the operator sees the same line for the same misconfiguration.
    pub target: Result<Arc<BackendTarget>, String>,
    /// The tunnel the backend is reached through; empty for a direct
    /// backend.
    pub tun_name: Arc<str>,
    /// The access log's `backend` field: `direct:<authority>` for a
    /// direct backend, `tun:<name>` for a tunnelled one.
    pub label: Arc<str>,
    /// The backend's authority (`host:port`) — the `Host` header of a
    /// `host_mode = Backend` request.
    ///
    /// `None` for a `file://` backend: it has no authority to dial.
    pub host_authority: Option<Arc<str>>,
}

/// The tunnel classification of a routing revision: the domains that
/// route through a tunnel, and the tunnel node that serves each of
/// them.
///
/// The two views are handed out together because they have to be read
/// from the **same** revision: the ALPN callback classifies the SNI
/// against the domain set and then resolves the tun that serves it,
/// and a reload between the two reads would leave it with a domain set
/// from one revision next to a tun map from another (issue #212).
#[derive(Clone, Debug)]
pub struct TunnelClassification {
    /// Every tunnel-backed domain literal (exact FQDNs and
    /// `*.wildcard` wildcards).
    pub domains: Arc<HashSet<String>>,
    /// The tunnel node that serves each tunnel-backed domain.
    pub hosts: Arc<HashMap<String, String>>,
}

impl Indexes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build indexes from the raw SQL data.
    ///
    /// `sites` and `domains` are joined in-memory (one site has many
    /// domains). The relationship is logical: `domains[i].site_name`
    /// must match a `sites[j].name`, otherwise the domain is dropped.
    pub fn build(sites: Vec<Site>, domains: Vec<Domain>) -> Self {
        Self::build_with_limits(sites, domains, &HashMap::new(), &[], &HashMap::new())
    }

    /// Build the indexes together with the per-site rate-limit
    /// configuration.
    ///
    /// `policies` holds the persisted policy of the sites that have
    /// one; `rules` holds the global and site-scoped IP rules;
    /// `bot_limits` holds the per-site list of known bots that are
    /// **not** exempt on that site (issue #131). A policy row whose
    /// site no longer exists is ignored, the same way a `domains` row
    /// without a matching site is ignored.
    pub fn build_with_limits(
        sites: Vec<Site>,
        domains: Vec<Domain>,
        policies: &HashMap<String, RateLimitPolicy>,
        rules: &[IpRule],
        bot_limits: &HashMap<String, BTreeSet<String>>,
    ) -> Self {
        Self::build_with_providers(
            sites,
            domains,
            policies,
            rules,
            bot_limits,
            &HashMap::new(),
            &HashMap::new(),
            &GlobalProviderConfig::default(),
        )
    }

    /// Build the indexes together with the per-site rate-limit
    /// configuration **and** the per-site provider configuration.
    ///
    /// `site_providers` holds the persisted per-site overrides (a site
    /// without one inherits the global defaults) and `site_ranges`
    /// holds the manual allow ranges of every site. `global` carries
    /// the global defaults — the provider, the custom header names
    /// and the origin-guard default.
    ///
    /// Everything is assembled in one pass so a reload swaps the
    /// routing table, the limits and the provider configuration
    /// together: a request never sees the site of one revision and
    /// the provider of another.
    // The index build takes every per-site input at once — the site
    // list, the rate-limit inputs, the provider inputs and the global
    // defaults. Grouping them into structs would only move the same
    // values one level down.
    #[allow(clippy::too_many_arguments)]
    pub fn build_with_providers(
        sites: Vec<Site>,
        domains: Vec<Domain>,
        policies: &HashMap<String, RateLimitPolicy>,
        rules: &[IpRule],
        bot_limits: &HashMap<String, BTreeSet<String>>,
        site_providers: &HashMap<String, SiteProviderOverride>,
        site_ranges: &HashMap<String, Vec<String>>,
        global: &GlobalProviderConfig,
    ) -> Self {
        // 1. Wrap sites in Arc and group domains by site_name.
        let mut sites_arc: Vec<Arc<Site>> = sites.into_iter().map(Arc::new).collect();
        // Sort sites by name for deterministic iteration order.
        sites_arc.sort_by(|a, b| a.name.cmp(&b.name));

        let mut by_site: HashMap<String, Vec<Arc<Domain>>> = HashMap::new();
        let domains_arc: Vec<Arc<Domain>> = domains.into_iter().map(Arc::new).collect();
        for d in &domains_arc {
            if !d.enabled {
                continue;
            }
            by_site
                .entry(d.site_name.clone())
                .or_default()
                .push(d.clone());
        }

        // 2. Build site-with-domains for the tun-index pass.
        let sites_with_domains: Vec<SiteWithDomains> = sites_arc
            .iter()
            .map(|s| SiteWithDomains {
                site: s.clone(),
                domains: by_site.get(&s.name).cloned().unwrap_or_default(),
            })
            .collect();

        // 3. domainIndex: enabled domains → site.
        let mut domain_idx: HashMap<String, Arc<Site>> = HashMap::new();
        for swd in &sites_with_domains {
            if !swd.site.enabled {
                continue;
            }
            for d in &swd.domains {
                domain_idx.insert(d.domain.clone(), swd.site.clone());
            }
        }

        // 4. tunIndex: sites whose backend has `tun_name:` prefix.
        let backends = build_site_backends(&sites_arc);
        let tun_idx = rebuild_tun_index(&sites_with_domains, &backends);

        // 5. limits: one entry per site, merged with the global rules.
        let site_names: Vec<String> = sites_arc.iter().map(|s| s.name.clone()).collect();
        let limits = build_limit_configs(&site_names, policies, rules, bot_limits);

        // 6. providers: one entry per site, the site's own override
        //    with the global defaults filled in.
        let providers = build_provider_configs(&site_names, site_providers, site_ranges, global);
        // 6b. The first-level header names of every site, precomputed
        //     out of the same configurations: the request path reads
        //     them from the revision instead of building the list per
        //     request (issue #253).
        let provider_headers: HashMap<String, Arc<[String]>> = providers
            .iter()
            .map(|(name, cfg)| {
                let names = cfg.first_level_headers();
                // The request path snapshots the first-level headers
                // into a fixed-length structure (see
                // `pgl::FirstLevelHeaders`). A provider that named
                // more headers than it holds would lose the tail — a
                // client IP or a country that reads as unknown — so
                // the count is asserted here, where the names are
                // computed.
                debug_assert!(
                    names.len() <= crate::pgl::MAX_FIRST_LEVEL_HEADERS,
                    "provider {name} names {} first-level headers, more than the \
                     request-path snapshot holds",
                    names.len()
                );
                if names.len() > crate::pgl::MAX_FIRST_LEVEL_HEADERS {
                    log::warn!(
                        "provider {name} names {} first-level headers; only the \
                         first {} are read",
                        names.len(),
                        crate::pgl::MAX_FIRST_LEVEL_HEADERS
                    );
                }
                (name.clone(), Arc::from(names))
            })
            .collect();

        // 7. tunnel_domains: the domains of `domain_idx` whose owning
        //    site routes through a tunnel. Derived from the map that
        //    was just built, so the classification can never disagree
        //    with the routing table it belongs to.
        let (tunnel_domains, tunnel_hosts) = build_tunnel_classification(&domain_idx, &backends);

        Self {
            domain: domain_idx,
            tun: tun_idx,
            limits,
            providers,
            provider_headers,
            backends,
            tunnel_domains: Arc::new(tunnel_domains),
            tunnel_hosts: Arc::new(tunnel_hosts),
        }
    }
}

/// Parse the backend of every site, once.
///
/// The parse splits the backend into the tunnel it is reached through
/// and the target it names. A backend that does not parse carries the
/// formatted error: the request path answers it with a 502, and the
/// routing table treats it as a site it cannot route to.
///
/// The tunnel name survives a target that does not parse: the tunnel
/// is named by the **prefix** of the backend, and the routing table
/// needs it to know which tun serves the site's domains.
fn build_site_backends(sites: &[Arc<Site>]) -> HashMap<String, Arc<SiteBackend>> {
    sites
        .iter()
        .map(|site| {
            let (tun_name, target) = match crate::parse::parse_backend(&site.backend) {
                Ok((tun_name, url)) => {
                    let target = match crate::proxy::parse_backend_url(&url) {
                        Ok(target) => Ok(Arc::new(target)),
                        Err(e) => Err(e.to_string()),
                    };
                    (tun_name, target)
                }
                Err(e) => (String::new(), Err(e.to_string())),
            };
            let mut label = String::new();
            let mut host_authority = None;
            if let Ok(parsed) = &target {
                label = if tun_name.is_empty() {
                    format!("direct:{}", parsed.authority())
                } else {
                    format!("tun:{tun_name}")
                };
                host_authority = match parsed.as_ref() {
                    BackendTarget::Http { host, port, .. }
                    | BackendTarget::Https { host, port, .. } => {
                        Some(Arc::from(crate::proxy::authority_of(host, *port)))
                    }
                    BackendTarget::File { .. } => None,
                };
            }
            let backend = SiteBackend {
                target,
                tun_name: Arc::from(tun_name),
                label: Arc::from(label),
                host_authority,
            };
            (site.name.clone(), Arc::new(backend))
        })
        .collect()
}

/// Build the tunnel classification: the set of all domain strings
/// (exact + wildcard literals) whose owning site has a `tun_name:`
/// backend prefix, and the tunnel node that serves each of them.
///
/// The output contains the exact strings stored in `Indexes.domain`;
/// wildcard suffix matching is done at lookup time by
/// [`host_matches_set`] and [`host_lookup_tun`].
///
/// The decision belongs to the **site**, not to the domain: a site's
/// backend is parsed once and the answer reused for all of its
/// domains, so the pass costs one parse per site rather than one per
/// domain.
///
/// Sites whose `backend` cannot be parsed are skipped silently —
/// the same policy used in [`rebuild_tun_index`]. Any startup-time
/// parse errors have already failed-fast at boot, so a per-reload
/// silent skip is safe.
fn build_tunnel_classification(
    domain: &HashMap<String, Arc<Site>>,
    backends: &HashMap<String, Arc<SiteBackend>>,
) -> (HashSet<String>, HashMap<String, String>) {
    let mut domains = HashSet::new();
    let mut hosts = HashMap::new();
    // Site name → the tun that serves it (`None` for a direct site).
    // A domain's owner is decided once, no matter how many domains
    // the site has.
    let mut tunnel_sites: HashMap<&str, Option<String>> = HashMap::new();
    for (domain, site) in domain {
        let tun = tunnel_sites.entry(site.name.as_str()).or_insert_with(|| {
            backends
                .get(&site.name)
                .filter(|backend| !backend.tun_name.is_empty())
                .map(|backend| backend.tun_name.to_string())
        });
        if let Some(tun) = tun {
            domains.insert(domain.clone());
            hosts.insert(domain.clone(), tun.clone());
        }
    }
    (domains, hosts)
}

/// Build the effective provider configuration of every site.
///
/// A site without an override inherits every global default; a site
/// with one overrides the fields it sets and inherits the rest.
fn build_provider_configs(
    site_names: &[String],
    site_providers: &HashMap<String, SiteProviderOverride>,
    site_ranges: &HashMap<String, Vec<String>>,
    global: &GlobalProviderConfig,
) -> HashMap<String, Arc<SiteProviderConfig>> {
    site_names
        .iter()
        .map(|name| {
            let over = site_providers.get(name).cloned().unwrap_or_default();
            let mut cfg = global.resolve(&over);
            if let Some(cidrs) = site_ranges.get(name) {
                for cidr in cidrs {
                    // The stored ranges are canonical, so this cannot
                    // fail in practice; a malformed one (a hand-edited
                    // row) is skipped rather than taking the whole
                    // site down.
                    if let Err(e) = cfg.manual_ranges.insert(cidr) {
                        log::warn!("site {name}: ignoring invalid manual range: {e}");
                    }
                }
            }
            (name.clone(), Arc::new(cfg))
        })
        .collect()
}

/// Build the `tunIndex` map: tun_name → list of domains that route
/// through that tun.
///
/// Each site's backend names the tunnel it is reached through; if it
/// has one, the site's domains are appended to that tun's bucket.
/// Sites with a direct (no-prefix) backend contribute nothing.
///
/// **Strict equality** — the backend carries a single tun_name, not a
/// prefix. This is critical: `tun_name=home` must NOT match site
/// `homestay:...` (the kind of false-positive `HasPrefix` would
/// produce).
fn rebuild_tun_index(
    sites: &[SiteWithDomains],
    backends: &HashMap<String, Arc<SiteBackend>>,
) -> HashMap<String, Vec<Arc<Domain>>> {
    let mut idx: HashMap<String, Vec<Arc<Domain>>> = HashMap::new();
    for swd in sites {
        let Some(backend) = backends.get(&swd.site.name) else {
            continue; // invalid backend → skip (fail-fast at startup)
        };
        if backend.tun_name.is_empty() {
            continue; // direct path, not in tunIndex
        }
        for d in &swd.domains {
            idx.entry(backend.tun_name.to_string())
                .or_default()
                .push(d.clone());
        }
    }
    idx
}

/// Lookup a site by the request host.
///
/// 1. Normalize host (lowercase + strip port).
/// 2. Exact match in `domainIndex`.
/// 3. On miss, walk the host from the left, replacing each label
///    (the chunk between dots) with `*`, and try the map again.
///    First hit wins; earlier iterations match longer suffixes.
///
/// Examples:
///   `foo.example.com`            → exact miss → `*.example.com`
///   `foo.bar.example.com`        → exact miss → `*.bar.example.com`
///                                 (preferred over `*.example.com`)
///   `Foo.Example.COM:8443`       → normalize → `foo.example.com` → exact miss → `*.example.com`
///
/// The walk itself lives in [`site_of_host`], so the referer channel
/// can resolve a host against the same map without going through
/// the whole [`Indexes`].
pub fn lookup_site(index: &Indexes, host: &str) -> Option<Arc<Site>> {
    site_of_host(&index.domain, host).cloned()
}

/// Resolve the owning site of `host` against a domain → site map.
///
/// Same resolution rule as [`lookup_site`] — exact match first, then
/// the wildcard walk — but it takes the domain map directly instead of
/// the whole [`Indexes`], so a caller that already holds the map (or a
/// scoped copy of it) can resolve a host without taking the index lock
/// a second time.
///
/// The referer channel uses this for two things that must agree:
/// the request-time "is this referral external?" decision and the
/// query-time "which site does this row belong to?" grouping. Sharing
/// one function is what keeps the two from drifting — a hand-rolled
/// string comparison would classify `notexample.com` as internal for
/// `example.com`.
///
/// `domain` is expected to hold the same keys as `Indexes.domain`:
/// exact FQDNs (`foo.example.com`) and wildcard literals
/// (`*.example.com`).
pub fn site_of_host<'a>(
    domain: &'a HashMap<String, Arc<Site>>,
    host: &str,
) -> Option<&'a Arc<Site>> {
    let normalized = normalize_host(host);

    // 1. exact match
    if let Some(site) = domain.get(&*normalized) {
        return Some(site);
    }

    // 2. wildcard fall back: replace first label with `*`, re-lookup.
    //    Iteration 1: strip first label, prepend `*`.
    //    Iteration 2: strip first label of *that*, prepend `*`.
    //    ... until no more dots.
    let mut candidates = WildcardCandidates::new(&normalized);
    while let Some(candidate) = candidates.next_candidate() {
        if let Some(site) = domain.get(candidate) {
            return Some(site);
        }
    }
    None
}

/// The wildcard candidates for a normalized host, longest suffix first.
///
/// `foo.bar.example.com` → `*.bar.example.com`, `*.example.com`, `*.com`.
///
/// Shared by [`site_of_host`] and [`host_matches_domains`] so the two
/// cannot drift: the map lookup and the plain-list lookup must agree
/// on what "this host belongs to that domain" means.
///
/// The candidates are written into **one buffer** the walk owns: the
/// request path asks for the same host on every request, and a
/// `String` per candidate was an allocation per label of the host
/// (issue #338). The buffer is reused for the next candidate, so the
/// whole walk allocates at most once.
struct WildcardCandidates<'a> {
    /// The suffix that is still to be walked.
    rest: &'a str,
    /// The buffer the candidates are written into.
    buf: String,
    /// Whether a candidate whose suffix carries no dot is refused.
    ///
    /// The routing table's walk has no such guard; the TLS
    /// classification's walk does — see
    /// [`WildcardCandidates::guarded`].
    guard_tld: bool,
}

impl<'a> WildcardCandidates<'a> {
    /// The candidates of `normalized`, longest suffix first.
    fn new(normalized: &'a str) -> Self {
        Self {
            rest: normalized,
            // The buffer is sized for the **longest** candidate — the
            // first one — so the walk never grows it: one allocation
            // for the whole walk (issue #338).
            buf: String::with_capacity(normalized.len() + 2),
            guard_tld: false,
        }
    }

    /// The candidates of `normalized` that refuse a bare-TLD suffix.
    ///
    /// `foo.bar.example.com` → `*.bar.example.com`, `*.example.com` —
    /// and then nothing: `*.com` is not a candidate, because a
    /// wildcard over a bare TLD is meaningless (RFC 6125) and an entry
    /// `*.com` would otherwise match every `foo.com` host.
    ///
    /// This is the walk the TLS ALPN callback uses, and it is shared by
    /// [`host_matches_set`] and [`host_lookup_tun`] so the
    /// classification and the tun resolution cannot drift apart. The
    /// routing table's own walk ([`WildcardCandidates::new`])
    /// deliberately differs: it has no TLD guard, and the difference is
    /// documented in `docs/design/routing-and-index.md`.
    fn guarded(normalized: &'a str) -> Self {
        Self {
            rest: normalized,
            buf: String::with_capacity(normalized.len() + 2),
            guard_tld: true,
        }
    }

    /// The next candidate, or `None` when the walk is done.
    ///
    /// The candidate borrows the buffer, so it stays valid until the
    /// next call — the caller looks it up before asking for the next
    /// one.
    fn next_candidate(&mut self) -> Option<&str> {
        let current = self.rest;
        let dot = current.find('.')?;
        let rest = &current[dot + 1..];
        self.rest = rest;
        if self.guard_tld && !rest.contains('.') {
            // rest must contain a dot to be a valid wildcard suffix
            // (*.com is meaningless — wildcard certs don't cover TLDs).
            // Without this break, a "*.com" entry would match
            // "foo.com" and silently flip it to tunnel classification,
            // tripping the h2+yamux bug (issue #66).
            return None;
        }
        self.buf.clear();
        self.buf.push('*');
        self.buf.push('.');
        self.buf.push_str(rest);
        Some(self.buf.as_str())
    }
}

/// Does `host` match one of the given domain literals?
///
/// The same exact-plus-wildcard rule as [`site_of_host`], but over a
/// plain list of domain literals (exact FQDNs and `*.wildcard`
/// wildcards) instead of a `domain → site` map. Use it when the
/// caller holds the domain *strings* of one site — e.g. the admin
/// UI's site selector, which needs to scope a set of hosts to the
/// selected site's domains.
///
/// Sharing the walk with [`site_of_host`] is the point: a hand-rolled
/// suffix comparison would classify `notexample.com` as internal for
/// `example.com`, and the admin pages would then disagree with the
/// history/stats rollup (which resolves through `site_of_host`).
pub fn host_matches_domains(domains: &[String], host: &str) -> bool {
    let normalized = normalize_host(host);

    if domains.iter().any(|domain| domain == &*normalized) {
        return true;
    }

    let mut candidates = WildcardCandidates::new(&normalized);
    while let Some(candidate) = candidates.next_candidate() {
        if domains.iter().any(|domain| domain == candidate) {
            return true;
        }
    }
    false
}

/// Check whether a host matches any entry in `set`, with the same
/// wildcard semantics as [`lookup_site`].
///
/// `set` is expected to contain domain strings in the same form
/// `Indexes.domain` does — exact FQDNs (`foo.example.com`) and
/// wildcard literals (`*.example.com`).
///
/// Used by the TLS ALPN callback to decide, per connection, whether
/// the SNI resolves to a tunnel-backed site. The lookup is sync
/// because the callback runs in a C context inside the handshake.
///
/// **Wildcard guard.** The walk must NOT consult `*.X` where `X`
/// has no further dot — i.e. a bare TLD like `*.com`. RFC 6125
/// (and Let's Encrypt's issuance rules) only allow wildcards over a
/// full suffix; `*.com` is meaningless and would, if present in
/// the set, cause every `*.com` host to be mis-classified as
/// tunnel. `cert_link::lookup` enforces the same rule (see the
/// `!rest.contains('.')` break in its walk) — keep them in sync.
pub fn host_matches_set(set: &std::collections::HashSet<String>, host: &str) -> bool {
    let domain = normalize_host(host);

    if set.contains(&*domain) {
        return true;
    }

    let mut candidates = WildcardCandidates::guarded(&domain);
    while let Some(candidate) = candidates.next_candidate() {
        if set.contains(candidate) {
            return true;
        }
    }
    false
}

/// Resolve the tunnel node that serves `host`.
///
/// The twin of [`host_matches_set`] over a `domain → tun` map: the
/// same normalization, the same exact-then-wildcard walk and the same
/// bare-TLD guard, so the two answers can never disagree about which
/// hosts are tunnel-backed (issue #210).
///
/// `map` is the `Indexes.tunnel_hosts` view — the tunnel-backed
/// domain literals mapped to the tunnel node that serves them. A host
/// that is not in the map is not tunnel-backed; `None` is the answer
/// for a direct site *and* for a tunnel site whose entry the map does
/// not carry (a domain that moved between revisions).
///
/// The lookup is sync because the TLS ALPN callback runs in a C
/// context inside the handshake.
pub fn host_lookup_tun<'a>(map: &'a HashMap<String, String>, host: &str) -> Option<&'a str> {
    let domain = normalize_host(host);

    if let Some(tun) = map.get(&*domain) {
        return Some(tun);
    }

    let mut candidates = WildcardCandidates::guarded(&domain);
    while let Some(candidate) = candidates.next_candidate() {
        if let Some(tun) = map.get(candidate) {
            return Some(tun.as_str());
        }
    }
    None
}

#[cfg(test)]
mod tests;
