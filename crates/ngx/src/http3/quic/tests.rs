use super::*;

use chrono::Utc;
use pangolin_core::CertManager;
use pangolin_core::provider::{GlobalProviderConfig, ProviderKey, SiteProviderOverride};
use pangolin_core::types::{Domain, HostMode, Site};
use std::collections::HashMap;

/// A gateway whose routing revision holds one site per provider.
///
/// The sites are the three the provider registry knows: `direct`,
/// `cloudflare` and `custom_lb`. The global default is `direct`, so
/// a site without an override is served over HTTP/3.
fn gateway() -> (Arc<App>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("pangolin.db");
    let app = Arc::new(
        App::new(
            &db_path,
            pangolin_core::Config::default(),
            CertManager::default(),
        )
        .expect("the gateway starts"),
    );

    let now = Utc::now();
    let site = |name: &str| Site {
        name: name.into(),
        backend: "http://127.0.0.1:8080".into(),
        enabled: true,
        created_at: now,
        updated_at: now,
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    let domain = |domain: &str, site: &str| Domain {
        domain: domain.into(),
        site_name: site.into(),
        enabled: true,
        auto_issue: false,
        dns_provider: None,
        challenge_kind: None,
        created_at: now,
    };

    let mut overrides: HashMap<String, SiteProviderOverride> = HashMap::new();
    overrides.insert(
        "cdn".to_string(),
        SiteProviderOverride {
            provider: Some(ProviderKey::Cloudflare),
            ..Default::default()
        },
    );
    overrides.insert(
        "lb".to_string(),
        SiteProviderOverride {
            provider: Some(ProviderKey::CustomLb),
            ..Default::default()
        },
    );

    let indexes = pangolin_core::Indexes::build_with_providers(
        vec![site("direct"), site("cdn"), site("lb")],
        vec![
            domain("direct.example.com", "direct"),
            domain("cdn.example.com", "cdn"),
            domain("lb.example.com", "lb"),
            domain("*.wild.example.com", "direct"),
        ],
        &HashMap::new(),
        &[],
        &HashMap::new(),
        &overrides,
        &HashMap::new(),
        &GlobalProviderConfig::default(),
    );
    app.indexes.store(Arc::new(indexes));

    (app, dir)
}

/// The HTTP/3 endpoint serves a site the client talks to directly —
/// and refuses a site behind a front CDN or load balancer.
///
/// A front CDN terminates the client's connection itself, so HTTP/3
/// would never reach the gateway on such a site: offering it would
/// be a false offer (issue #377, R3).
#[test]
fn the_provider_gate_serves_direct_sites_and_refuses_the_rest() {
    let (app, dir) = gateway();
    let resolver = SniResolver::new(
        app.clone(),
        Arc::new(ParsedCertCache::new()),
        dir.path().join("certs"),
    );

    assert!(
        resolver.site_allows_h3("direct.example.com"),
        "a site the client talks to directly is served"
    );
    assert!(
        !resolver.site_allows_h3("cdn.example.com"),
        "a site behind a front CDN is not served"
    );
    assert!(
        !resolver.site_allows_h3("lb.example.com"),
        "a site behind a custom load balancer is not served"
    );
    assert!(
        !resolver.site_allows_h3("unknown.example.com"),
        "a host no site owns is not served"
    );
}

/// The gate resolves the wildcard domain the same way the routing
/// table does: a handshake carries an SNI, and an SNI is often a
/// subdomain of a wildcard site.
#[test]
fn the_provider_gate_resolves_a_wildcard_domain() {
    let (app, dir) = gateway();
    let resolver = SniResolver::new(
        app.clone(),
        Arc::new(ParsedCertCache::new()),
        dir.path().join("certs"),
    );

    assert!(
        resolver.site_allows_h3("sub.wild.example.com"),
        "the wildcard site is direct, so it is served"
    );
}
