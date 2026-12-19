use super::*;
use crate::provider::ProviderKey;
use crate::types::HostMode;
use chrono::Utc;

fn make_site(name: &str, backend: &str) -> Site {
    let now = Utc::now();
    Site {
        name: name.into(),
        backend: backend.into(),
        enabled: true,
        created_at: now,
        updated_at: now,
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    }
}

fn make_domain(domain: &str, site_name: &str) -> Domain {
    Domain {
        domain: domain.into(),
        site_name: site_name.into(),
        enabled: true,
        auto_issue: false,
        dns_provider: None,
        challenge_kind: None,
        created_at: Utc::now(),
    }
}

#[test]
fn exact_match() {
    let sites = vec![make_site("app", "http://127.0.0.1:8080")];
    let domains = vec![make_domain("app.example.com", "app")];
    let idx = Indexes::build(sites, domains);
    let s = lookup_site(&idx, "app.example.com").unwrap();
    assert_eq!(s.name, "app");
}

/// The first-level header names are precomputed into the routing
/// revision (issue #253).
///
/// The request path used to build the list per request — a
/// `Vec<String>` of the names the provider consults, and a
/// `HashMap<String, String>` of the values it read off the
/// request. The revision carries the names now.
#[test]
fn the_provider_header_names_are_precomputed_into_the_revision() {
    let sites = vec![make_site("app", "http://127.0.0.1:8080")];
    let domains = vec![make_domain("app.example.com", "app")];
    let global = GlobalProviderConfig {
        provider: ProviderKey::Cloudflare,
        ..Default::default()
    };
    let idx = Indexes::build_with_providers(
        sites,
        domains,
        &HashMap::new(),
        &[],
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &global,
    );

    let names = idx
        .provider_headers
        .get("app")
        .expect("every site carries its header names");
    assert!(names.iter().any(|n| n == "CF-Connecting-IP"));
    assert!(names.iter().any(|n| n == "CF-IPCountry"));
    // The names come from the site's **effective** provider, so
    // they agree with the provider configuration of the same
    // revision.
    let provider = idx.providers.get("app").expect("every site has a provider");
    assert_eq!(names.as_ref(), provider.first_level_headers());
}

/// The backend of a site is parsed **once**, with the routing
/// revision (issue #338).
///
/// The request path used to parse the site's backend on every
/// request — the target, the tunnel name, the access-log label and
/// the backend's authority were all rebuilt per request.
#[test]
fn the_backend_is_parsed_into_the_revision() {
    let sites = vec![make_site("app", "http://127.0.0.1:8080")];
    let domains = vec![make_domain("app.example.com", "app")];
    let idx = Indexes::build(sites, domains);

    let backend = idx
        .backends
        .get("app")
        .expect("every site carries its backend");
    assert_eq!(&*backend.tun_name, "", "a direct backend has no tunnel");
    assert_eq!(&*backend.label, "direct:127.0.0.1:8080");
    assert_eq!(
        backend.host_authority.as_deref(),
        Some("127.0.0.1:8080"),
        "the authority is the Host header of a `host_mode = Backend` request"
    );
    let target = backend.target.as_ref().expect("the backend parses");
    assert!(
        matches!(target.as_ref(), BackendTarget::Http { host, port, .. }
        if host == "127.0.0.1" && *port == 8080)
    );
}

/// A tunnelled backend carries the tunnel's name, and its label is
/// the tunnel's — not the backend's authority.
#[test]
fn a_tunnelled_backend_carries_its_tun() {
    let sites = vec![make_site("app", "office:http://10.0.0.1:9000")];
    let domains = vec![make_domain("app.example.com", "app")];
    let idx = Indexes::build(sites, domains);

    let backend = idx
        .backends
        .get("app")
        .expect("every site carries its backend");
    assert_eq!(&*backend.tun_name, "office");
    assert_eq!(&*backend.label, "tun:office");
    assert_eq!(backend.host_authority.as_deref(), Some("10.0.0.1:9000"));
}

/// A backend that does not parse keeps its **error** in the revision:
/// the request path answers it with a 502 and logs the very text the
/// parse error produced (issue #338).
#[test]
fn a_backend_that_does_not_parse_keeps_its_error() {
    let sites = vec![make_site("app", "office:mailto:foo@bar.com")];
    let domains = vec![make_domain("app.example.com", "app")];
    let idx = Indexes::build(sites, domains);

    let backend = idx
        .backends
        .get("app")
        .expect("every site carries its backend");
    let error = backend
        .target
        .as_ref()
        .expect_err("the backend does not parse");
    assert!(
        error.contains("unsupported URL scheme"),
        "the error names the scheme the way the parse error did: {error}"
    );
}

/// A `direct` site consults no first-level header at all — the
/// list is empty, not a list of nothing-to-read.
#[test]
fn a_direct_site_has_no_first_level_header_names() {
    let sites = vec![make_site("app", "http://127.0.0.1:8080")];
    let domains = vec![make_domain("app.example.com", "app")];
    let idx = Indexes::build(sites, domains);
    let names = idx.provider_headers.get("app").expect("every site");
    assert!(names.is_empty());
}

/// `host_matches_domains` is the plain-list twin of
/// `site_of_host` — the admin UI's site selector scopes a set of
/// hosts through it, so the two must agree on every shape.
#[test]
fn host_matches_domains_agrees_with_site_of_host() {
    let sites = vec![make_site("web", "http://127.0.0.1:8080")];
    let domains = vec![
        make_domain("example.com", "web"),
        make_domain("*.example.org", "web"),
    ];
    let idx = Indexes::build(sites, domains);
    let literals: Vec<String> = idx.domain.keys().cloned().collect();

    for host in [
        "example.com",
        "EXAMPLE.COM",
        "example.com:8443",
        "foo.example.org",
        "a.b.example.org",
        "notexample.com",
        "example.org",
        "other.example.net",
    ] {
        assert_eq!(
            host_matches_domains(&literals, host),
            site_of_host(&idx.domain, host).is_some(),
            "the two host rules disagree on {host}"
        );
    }
}

/// The exact-plus-wildcard rule the router uses: a `*.suffix`
/// literal covers any host with that suffix and at least one more
/// label, and a lookalike host is not covered.
#[test]
fn host_matches_domains_uses_the_router_wildcard_rules() {
    let domains = vec!["example.com".to_string(), "*.example.org".to_string()];
    assert!(host_matches_domains(&domains, "example.com"));
    assert!(host_matches_domains(&domains, "EXAMPLE.COM:8443"));
    assert!(host_matches_domains(&domains, "foo.example.org"));
    // `*.example.org` does not cover the bare suffix.
    assert!(!host_matches_domains(&domains, "example.org"));
    // A lookalike host is not a match.
    assert!(!host_matches_domains(&domains, "notexample.com"));
    assert!(!host_matches_domains(&domains, "other.example.net"));
    // An empty list matches nothing.
    assert!(!host_matches_domains(&[], "example.com"));
}

#[test]
fn exact_match_normalizes_case_and_port() {
    let sites = vec![make_site("app", "http://127.0.0.1:8080")];
    let domains = vec![make_domain("app.example.com", "app")];
    let idx = Indexes::build(sites, domains);

    assert!(lookup_site(&idx, "App.Example.COM:8443").is_some());
}

#[test]
fn wildcard_match() {
    let sites = vec![make_site("wild", "office:http://192.168.1.1:8080")];
    let domains = vec![make_domain("*.example.com", "wild")];
    let idx = Indexes::build(sites, domains);
    let s = lookup_site(&idx, "foo.example.com").unwrap();
    assert_eq!(s.name, "wild");
}

#[test]
fn wildcard_longest_suffix_wins() {
    // Two wildcards: *.example.com and *.foo.example.com
    // x.foo.example.com should hit *.foo.example.com
    let sites = vec![
        make_site("short", "http://short:8080"),
        make_site("long", "http://long:8080"),
    ];
    let domains = vec![
        make_domain("*.example.com", "short"),
        make_domain("*.foo.example.com", "long"),
    ];
    let idx = Indexes::build(sites, domains);
    let s = lookup_site(&idx, "x.foo.example.com").unwrap();
    assert_eq!(s.name, "long");
}

#[test]
fn wildcard_with_tunnel_backend() {
    // Devin's correction: wildcard + tunnel is legitimate.
    let sites = vec![make_site("wild", "office:http://192.168.1.1:8080")];
    let domains = vec![make_domain("*.example.com", "wild")];
    let idx = Indexes::build(sites, domains);
    let s = lookup_site(&idx, "foo.example.com").unwrap();
    assert_eq!(s.name, "wild");
    // tunIndex has 'office' (not empty)
    assert!(idx.tun.contains_key("office"));
}

#[test]
fn no_match_returns_none() {
    let sites = vec![make_site("app", "http://x:8080")];
    let domains = vec![make_domain("app.example.com", "app")];
    let idx = Indexes::build(sites, domains);
    assert!(lookup_site(&idx, "other.com").is_none());
    assert!(lookup_site(&idx, "unknown.example.com").is_none());
}

#[test]
fn tun_index_groups_by_tun_name() {
    let sites = vec![
        make_site("a", "office:http://a:8080"),
        make_site("b", "home:http://b:8080"),
        make_site("c", "office:http://c:8080"),
        make_site("d", "http://direct:8080"), // direct, not in tunIndex
    ];
    let domains = vec![
        make_domain("a1.example.com", "a"),
        make_domain("b1.example.com", "b"),
        make_domain("c1.example.com", "c"),
        make_domain("d1.example.com", "d"),
    ];
    let idx = Indexes::build(sites, domains);
    assert_eq!(idx.tun.get("office").unwrap().len(), 2);
    assert_eq!(idx.tun.get("home").unwrap().len(), 1);
    assert!(!idx.tun.contains_key("direct"));
}

#[test]
fn tun_index_strict_match_not_prefix() {
    // Critical: tun='home' must NOT match site backend='homestay:...'
    let sites = vec![make_site("a", "homestay:http://x:8080")];
    let domains = vec![make_domain("a.example.com", "a")];
    let idx = Indexes::build(sites, domains);
    assert!(!idx.tun.contains_key("home"));
    assert!(idx.tun.contains_key("homestay"));
}

#[test]
fn disabled_domain_excluded() {
    let sites = vec![make_site("app", "http://x:8080")];
    let domains = vec![Domain {
        domain: "app.example.com".into(),
        site_name: "app".into(),
        enabled: false,
        auto_issue: false,
        dns_provider: None,
        challenge_kind: None,
        created_at: Utc::now(),
    }];
    let idx = Indexes::build(sites, domains);
    assert!(lookup_site(&idx, "app.example.com").is_none());
}

#[test]
fn disabled_site_excluded() {
    let sites = vec![Site {
        name: "app".into(),
        backend: "http://x:8080".into(),
        enabled: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    }];
    let domains = vec![make_domain("app.example.com", "app")];
    let idx = Indexes::build(sites, domains);
    assert!(lookup_site(&idx, "app.example.com").is_none());
}

#[test]
fn domain_with_no_matching_site_dropped() {
    // Domain references a site that doesn't exist; silently dropped.
    let sites = vec![make_site("app", "http://x:8080")];
    let domains = vec![
        make_domain("app.example.com", "app"),
        make_domain("orphan.example.com", "nonexistent"),
    ];
    let idx = Indexes::build(sites, domains);
    assert!(lookup_site(&idx, "app.example.com").is_some());
    assert!(lookup_site(&idx, "orphan.example.com").is_none());
}

#[test]
fn invalid_backend_excluded_from_tun_index() {
    // A site with a bad backend (unsupported scheme) is dropped from
    // tunIndex, but still in domainIndex (so a request still resolves
    // to the site; request-time parse will fail with 502).
    let sites = vec![make_site("a", "ftp://x:21")];
    let domains = vec![make_domain("a.example.com", "a")];
    let idx = Indexes::build(sites, domains);
    // domainIndex has the site (we don't validate backend at build)
    assert!(lookup_site(&idx, "a.example.com").is_some());
    // but tunIndex is empty
    assert!(idx.tun.is_empty());
}

// ── host_matches_set tests (used by TLS ALPN callback) ──

fn set(items: &[&str]) -> std::collections::HashSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn host_matches_set_exact() {
    let s = set(&["foo.example.com", "bar.example.com"]);
    assert!(host_matches_set(&s, "foo.example.com"));
    assert!(host_matches_set(&s, "bar.example.com"));
    assert!(!host_matches_set(&s, "baz.example.com"));
}

#[test]
fn host_matches_set_wildcard_literal() {
    // `*.example.com` literal in the set matches any sub.
    let s = set(&["*.example.com"]);
    assert!(host_matches_set(&s, "foo.example.com"));
    assert!(host_matches_set(&s, "x.y.example.com"));
    // Multi-level wildcard: `*.foo.example.com` literal wins first.
    let s = set(&["*.example.com", "*.foo.example.com"]);
    assert!(host_matches_set(&s, "a.foo.example.com"));
    assert!(host_matches_set(&s, "b.example.com"));
}

/// Without the `!rest.contains('.')` guard in the wildcard
/// walk, a `*.com` entry would match every `foo.com` host and
/// silently classify it as tunnel. The fix-cert-valid review
/// caught this asymmetry with `cert_link::lookup`, which has
/// had the guard since the cache was introduced.
#[test]
fn host_matches_set_rejects_bare_tld_wildcard() {
    // The hypothetical bad case: set has "*.com".
    let s = set(&["*.com"]);
    // foo.com must NOT match — *.com is meaningless and would
    // mis-classify every .com host as tunnel.
    assert!(!host_matches_set(&s, "foo.com"));
    // example.com likewise.
    assert!(!host_matches_set(&s, "example.com"));
}

#[test]
fn host_matches_set_normalizes_case_and_port() {
    let s = set(&["foo.example.com"]);
    assert!(host_matches_set(&s, "FOO.example.com:8443"));
    assert!(host_matches_set(&s, "Foo.Example.COM"));
}

#[test]
fn host_matches_set_misses_apex_for_wildcard() {
    // `*.example.com` should NOT match the apex `example.com`
    // (the wildcard deformation only strips labels).
    let s = set(&["*.example.com"]);
    assert!(!host_matches_set(&s, "example.com"));
}

// ── host_lookup_tun tests (the tunnel the ALPN callback resolves) ──

fn host_map(items: &[(&str, &str)]) -> HashMap<String, String> {
    items
        .iter()
        .map(|(domain, tun)| (domain.to_string(), tun.to_string()))
        .collect()
}

#[test]
fn host_lookup_tun_resolves_the_tun_name() {
    let m = host_map(&[("foo.example.com", "office"), ("*.example.org", "home")]);
    assert_eq!(host_lookup_tun(&m, "foo.example.com"), Some("office"));
    assert_eq!(host_lookup_tun(&m, "a.example.org"), Some("home"));
    assert_eq!(host_lookup_tun(&m, "other.test"), None);
}

/// The wildcard literal is found by the same walk the
/// classification uses, and the longest suffix wins.
#[test]
fn host_lookup_tun_wildcard_literal() {
    let m = host_map(&[("*.example.com", "office"), ("*.foo.example.com", "home")]);
    assert_eq!(host_lookup_tun(&m, "a.example.com"), Some("office"));
    assert_eq!(host_lookup_tun(&m, "a.foo.example.com"), Some("home"));
    // The apex is not covered by a wildcard.
    assert_eq!(host_lookup_tun(&m, "example.com"), None);
}

/// The bare-TLD guard: a `*.com` entry must never make a host
/// tunnel-backed — the same rule `host_matches_set` applies.
#[test]
fn host_lookup_tun_rejects_bare_tld_wildcard() {
    let m = host_map(&[("*.com", "office")]);
    assert_eq!(host_lookup_tun(&m, "foo.com"), None);
    assert_eq!(host_lookup_tun(&m, "example.com"), None);
}

#[test]
fn host_lookup_tun_normalizes_case_and_port() {
    let m = host_map(&[("foo.example.com", "office")]);
    assert_eq!(host_lookup_tun(&m, "FOO.example.com:8443"), Some("office"));
    assert_eq!(host_lookup_tun(&m, "Foo.Example.COM"), Some("office"));
}

/// The classification and the tun resolution answer the same
/// question — "is this host tunnel-backed?" — and they must answer
/// it the same way.
///
/// They are two lookups over two containers (a set and a map), so
/// a change to one that forgot the other would split the handshake
/// path: the ALPN callback would classify a host as direct and
/// resolve a tun for it, or the other way round.
#[test]
fn host_lookup_tun_agrees_with_host_matches_set() {
    let entries = [
        "foo.example.com",
        "*.example.com",
        "*.foo.example.com",
        "deep.sub.example.org",
        "*.com",
    ];
    let hosts = [
        "foo.example.com",
        "FOO.example.com:8443",
        "bar.example.com",
        "a.foo.example.com",
        "x.y.example.com",
        "example.com",
        "foo.com",
        "com",
        "deep.sub.example.org",
        "sub.example.org",
        "other.test",
        "",
    ];

    for entry in entries {
        let s = set(&[entry]);
        let m = host_map(&[(entry, "office")]);
        for host in hosts {
            assert_eq!(
                host_matches_set(&s, host),
                host_lookup_tun(&m, host).is_some(),
                "the classification and the tun lookup disagree for host \
                     {host:?} against the entry {entry:?}"
            );
        }
    }
}

// ── tunnel_domains tests (the ALPN classification) ──

/// The tunnel classification is derived from the same domain map
/// the routing table is built from, so a mixed topology has to
/// classify exactly the tunnel-backed domains — no more, no
/// less. A direct backend, a `file://` backend, an unparseable
/// backend, a disabled site and a disabled domain are all
/// excluded; a wildcard literal of a tunnel site is included.
#[test]
fn tunnel_domains_collects_exactly_the_tunnel_backed_domains() {
    let mut disabled_site = make_site("disabled", "office:http://10.0.0.9:8080");
    disabled_site.enabled = false;
    let mut disabled_domain = make_domain("disabled-domain.example.com", "tun");
    disabled_domain.enabled = false;

    let sites = vec![
        make_site("direct", "http://127.0.0.1:8080"),
        make_site("tun", "office:http://10.0.0.1:8080"),
        make_site("file", "file:///srv/static"),
        make_site("bad", "ftp://x:21"),
        disabled_site,
    ];
    let domains = vec![
        make_domain("direct.example.com", "direct"),
        make_domain("tun.example.com", "tun"),
        make_domain("*.wild.example.com", "tun"),
        make_domain("file.example.com", "file"),
        make_domain("bad.example.com", "bad"),
        make_domain("disabled.example.com", "disabled"),
        disabled_domain,
    ];

    let idx = Indexes::build(sites, domains);

    let expected: HashSet<String> = ["tun.example.com", "*.wild.example.com"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(*idx.tunnel_domains, expected);
}

/// The migrated mirror tests: the classification is a property of
/// the routing revision, so it is asserted through
/// `indexes.tunnel_domains` instead of a separate set.
#[test]
fn build_tunnel_classification_collects_only_tunnel_sites() {
    let sites = vec![
        make_site("direct", "http://127.0.0.1:8080"),
        make_site("tun", "office:http://10.0.0.1:8080"),
        make_site("file", "file:///srv/static"),
    ];
    let domains = vec![
        make_domain("direct.example.com", "direct"),
        make_domain("tun.example.com", "tun"),
        make_domain("file.example.com", "file"),
    ];
    let idx = Indexes::build(sites, domains);
    assert_eq!(idx.tunnel_domains.len(), 1);
    assert!(idx.tunnel_domains.contains("tun.example.com"));
    assert!(!idx.tunnel_domains.contains("direct.example.com"));
    assert!(!idx.tunnel_domains.contains("file.example.com"));
}

#[test]
fn build_tunnel_classification_includes_wildcard_literals() {
    let sites = vec![make_site("tun", "office:http://10.0.0.1:8080")];
    let domains = vec![make_domain("*.example.com", "tun")];
    let idx = Indexes::build(sites, domains);
    // The literal `*.example.com` is stored as-is so the TLS callback
    // can match SNI `foo.example.com` via the wildcard deformation.
    assert!(idx.tunnel_domains.contains("*.example.com"));
}

#[test]
fn build_tunnel_classification_skips_disabled_sites() {
    // Indexes::build already excludes disabled sites from `domain`,
    // so the classification follows the same filter.
    let mut disabled = make_site("tun", "office:http://10.0.0.1:8080");
    disabled.enabled = false;
    let sites = vec![disabled];
    let domains = vec![make_domain("tun.example.com", "tun")];
    let idx = Indexes::build(sites, domains);
    assert!(idx.tunnel_domains.is_empty());
}

#[test]
fn build_tunnel_classification_skips_invalid_backends() {
    // Bad backend → parse fails → domain excluded from the
    // classification. Same policy as the tun index pass in
    // `Indexes::build`.
    let sites = vec![make_site("bad", "ftp://x:21")];
    let domains = vec![make_domain("bad.example.com", "bad")];
    let idx = Indexes::build(sites, domains);
    assert!(idx.tunnel_domains.is_empty());
}

/// The map carries the tunnel node that serves each tunnel-backed
/// domain — the ALPN callback resolves the SNI to a tun and then
/// asks which transport that tun's session runs on.
#[test]
fn tunnel_hosts_maps_each_tunnel_domain_to_its_tun() {
    let sites = vec![
        make_site("direct", "http://127.0.0.1:8080"),
        make_site("tun", "office:http://10.0.0.1:8080"),
        make_site("other-tun", "home:http://10.0.0.2:8080"),
    ];
    let domains = vec![
        make_domain("direct.example.com", "direct"),
        make_domain("tun.example.com", "tun"),
        make_domain("*.wild.example.com", "tun"),
        make_domain("other.example.com", "other-tun"),
    ];
    let idx = Indexes::build(sites, domains);

    assert_eq!(
        idx.tunnel_hosts.get("tun.example.com").map(String::as_str),
        Some("office")
    );
    assert_eq!(
        idx.tunnel_hosts
            .get("*.wild.example.com")
            .map(String::as_str),
        Some("office")
    );
    assert_eq!(
        idx.tunnel_hosts
            .get("other.example.com")
            .map(String::as_str),
        Some("home")
    );
    assert!(
        !idx.tunnel_hosts.contains_key("direct.example.com"),
        "a direct site must not appear in the tun map"
    );

    // The map's keys are the tunnel-backed domains — the very set
    // the classification holds. The two views are built in one
    // pass, so they cannot drift apart.
    let map_keys: HashSet<String> = idx.tunnel_hosts.keys().cloned().collect();
    assert_eq!(map_keys, *idx.tunnel_domains);
}
