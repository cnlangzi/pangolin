use super::*;
use crate::config::LogConfig;
use crate::types::{DnsProvider, DnsProviderKind, Domain, HostMode, Site};
use chrono::Utc;
use std::fs;

impl App {
    /// Spawn the background bot-log writer task **alone** — the
    /// knownbots background workers are *not* started.
    ///
    /// The knownbots workers refresh the published IP lists over the
    /// network, and the published crate runs them on a thread of their
    /// own: a worker started by a unit test keeps downloading the
    /// vendor lists long after the test returned and competes with the
    /// rest of the suite for the CPU. The unit tests therefore start
    /// the writer alone; production calls [`App::start_bot_writer`],
    /// which starts both.
    fn start_bot_log_writer(&self) -> bool {
        self.start_bot_writer_inner(false)
    }
}

/// A transport that carries no bytes — the test only needs its
/// `kind`.
struct FakeTransport(TransportKind);

#[async_trait::async_trait]
impl TunnelTransport for FakeTransport {
    async fn open_stream(&self) -> pangolin_tun::Result<pangolin_tun::TunnelStream> {
        Err(pangolin_tun::Error::Invalid(
            "the fake transport opens no stream".into(),
        ))
    }
    async fn accept_stream(&self) -> Option<pangolin_tun::Result<pangolin_tun::TunnelStream>> {
        None
    }
    fn kind(&self) -> TransportKind {
        self.0
    }
}

/// The transport of a live tunnel session is recorded next to the
/// session — and dropped with it.
///
/// The TLS ALPN callback reads the kind to decide whether the
/// tunnel's sites may negotiate h2 (issue #210), so the record has
/// to live exactly as long as the session. It is written where the
/// session is registered, not at the two call sites, so neither
/// transport can be forgotten.
///
/// A second session for the same name is **not** rejected any more
/// (issue #291, R2): it becomes a Standby, and the Active
/// session's transport is the one the ALPN callback reads.
#[tokio::test]
async fn register_tun_records_the_transport_and_the_removal_drops_it() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();

    let quic = crate::TunSession::new(
        "office",
        TransportKind::Quic,
        "127.0.0.1:4000".parse().unwrap(),
        None,
        None,
    )
    .with_transport(Arc::new(FakeTransport(TransportKind::Quic)));
    let first = app.register_tun_session(quic, Some(Box::new(|| {})));
    assert!(first.is_active);
    assert_eq!(
        app.tun_kind("office"),
        Some(TransportKind::Quic),
        "the transport of a live session must be readable"
    );

    // A second session for the same name is a Standby — it must not
    // overwrite the recorded transport.
    let tcp = crate::TunSession::new(
        "office",
        TransportKind::Tcp,
        "127.0.0.1:4001".parse().unwrap(),
        None,
        None,
    )
    .with_transport(Arc::new(FakeTransport(TransportKind::Tcp)));
    let second = app.register_tun_session(tcp, Some(Box::new(|| {})));
    assert!(!second.is_active);
    assert_eq!(app.tun_kind("office"), Some(TransportKind::Quic));

    // Removing a session that is not registered leaves the record
    // alone.
    assert!(app.remove_tun_session(second.id + 100).is_none());
    assert_eq!(app.tun_kind("office"), Some(TransportKind::Quic));

    // The session that ends takes its transport with it — unless a
    // standby took over.
    let removal = app
        .remove_tun_session(first.id)
        .expect("the session is removed");
    assert_eq!(
        removal.promoted.as_ref().map(|session| session.id),
        Some(second.id)
    );
    assert_eq!(app.tun_kind("office"), Some(TransportKind::Tcp));

    // The last session ends: the tun is offline, has no transport,
    // and the ALPN callback answers h1.
    let removal = app
        .remove_tun_session(second.id)
        .expect("the session is removed");
    assert!(removal.node_offline);
    assert_eq!(app.tun_kind("office"), None);
}

#[test]
fn resolve_cert_prefers_ecdsa_over_rsa() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    fs::write(p.join("example.com"), "ecdsa-blob").unwrap();
    fs::write(p.join("example.com+rsa"), "rsa-blob").unwrap();
    let cm = CertManager {
        cert_dir: p.to_path_buf(),
        ..CertManager::default()
    };
    let (cert, key) = cm.resolve_cert("example.com").unwrap();
    assert!(cert.ends_with("example.com"));
    assert_eq!(cert, key);
}

#[test]
fn resolve_cert_falls_back_to_rsa() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    fs::write(p.join("example.com+rsa"), "rsa-blob").unwrap();
    let cm = CertManager {
        cert_dir: p.to_path_buf(),
        ..CertManager::default()
    };
    let (cert, _) = cm.resolve_cert("example.com").unwrap();
    assert!(cert.ends_with("example.com+rsa"));
}

#[test]
fn resolve_cert_fails_without_default_fallback() {
    // v2: no `default` blob fallback. A missing host must error out.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    fs::write(p.join("default"), "should-not-be-used").unwrap();
    let cm = CertManager {
        cert_dir: p.to_path_buf(),
        ..CertManager::default()
    };
    assert!(cm.resolve_cert("nope.example.com").is_err());
}

// ---- DnsIndex / plan_issuance tests ----

fn make_provider(name: &str, kind: DnsProviderKind) -> DnsProvider {
    DnsProvider {
        name: name.into(),
        kind,
        enabled: true,
        config: "{}".into(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn make_domain(d: &str, auto: bool, dns: Option<&str>) -> Domain {
    Domain {
        domain: d.into(),
        site_name: "app".into(),
        enabled: true,
        auto_issue: auto,
        dns_provider: dns.map(String::from),
        challenge_kind: None,
        created_at: Utc::now(),
    }
}

/// Issue #55: build a domain with a specific `challenge_kind` for
/// the new plan_issuance tests. The plain `make_domain` helper
/// leaves the field at `None` (auto); this one sets it explicitly.
fn make_domain_with_kind(
    d: &str,
    auto: bool,
    dns: Option<&str>,
    kind: Option<ChallengeKind>,
) -> Domain {
    Domain {
        domain: d.into(),
        site_name: "app".into(),
        enabled: true,
        auto_issue: auto,
        dns_provider: dns.map(String::from),
        challenge_kind: kind,
        created_at: Utc::now(),
    }
}

#[test]
fn dns_index_lookup_fqdn_first() {
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    assert_eq!(idx.lookup_dns("example.com").as_deref(), Some("cf"));
}

#[test]
fn dns_index_lookup_falls_back_to_base() {
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    // foo.example.com → no FQDN hit → strip to example.com → hit.
    assert_eq!(idx.lookup_dns("foo.example.com").as_deref(), Some("cf"));
}

#[test]
fn dns_index_lookup_wildcard_via_base() {
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    // No row keyed at `*.example.com` — but the base lookup hits.
    assert_eq!(idx.lookup_dns("*.example.com").as_deref(), Some("cf"));
}

#[test]
fn dns_index_lookup_wildcard_exact_wins() {
    let providers = vec![
        make_provider("cf", DnsProviderKind::Cloudflare),
        make_provider("ali", DnsProviderKind::Aliyun),
    ];
    let domains = vec![
        make_domain("example.com", true, Some("cf")),
        make_domain("*.example.com", true, Some("ali")),
    ];
    let idx = DnsIndex::build(&providers, &domains);
    assert_eq!(idx.lookup_dns("*.example.com").as_deref(), Some("ali"));
}

#[test]
fn dns_index_lookup_misses_for_unrelated() {
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    assert!(idx.lookup_dns("foo.bar.com").is_none());
}

#[test]
fn plan_noop_when_auto_issue_false() {
    let idx = DnsIndex::default();
    let d = make_domain("example.com", false, None);
    let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
    assert!(plan.challenges.is_empty());
    assert!(plan.dns_provider_name.is_none());
}

#[test]
fn plan_base_uses_http01_when_no_dns_association() {
    let idx = DnsIndex::default();
    let d = make_domain("example.com", true, None);
    let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
    assert_eq!(
        plan.challenges,
        vec![("example.com".into(), ChallengeType::Http01)]
    );
}

#[test]
fn plan_base_uses_dns01_when_associated() {
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    let d = make_domain("foo.example.com", true, None); // lookup will fall back to base
    let plan = plan_issuance(&["foo.example.com".into()], &d, &idx).unwrap();
    assert_eq!(
        plan.challenges,
        vec![("foo.example.com".into(), ChallengeType::Dns01)]
    );
    assert_eq!(plan.dns_provider_name.as_deref(), Some("cf"));
}

#[test]
fn plan_wildcard_must_have_dns() {
    let idx = DnsIndex::default();
    let d = make_domain("*.example.com", true, None);
    let err = plan_issuance(&["*.example.com".into()], &d, &idx).unwrap_err();
    assert!(err.to_string().contains("wildcard"), "{err}");
}

#[test]
fn plan_mixed_san_list_per_identifier() {
    // Wildcard cert: SAN list is ["example.com", "*.example.com"].
    // example.com is associated with CF → DNS-01; *.example.com falls
    // back to the same base → DNS-01.
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    let d = make_domain("*.example.com", true, None);
    let plan = plan_issuance(&["example.com".into(), "*.example.com".into()], &d, &idx).unwrap();
    assert_eq!(plan.challenges.len(), 2);
    assert!(
        plan.challenges
            .iter()
            .all(|(_, c)| *c == ChallengeType::Dns01)
    );
}

#[test]
fn plan_mixed_dns_and_no_dns_per_identifier() {
    // SAN: ["foo.example.com", "bar.example.com"]. Only foo has DNS.
    //
    // After the wildcard-base fix, the planner uses an
    // "all-or-nothing" policy for Dns01: if ANY SAN in the
    // order has a DNS provider attached, the WHOLE order is
    // routed through that provider. This avoids the
    // wildcard+base mismatch (where the wildcard forces Dns01
    // and the bare base falls back to Http01, leaving the
    // base unable to find a matching http-01 challenge in
    // the authorization). For per-SAN choice we'd need to
    // either pick a single challenge type per order or
    // implement per-SAN challenge switching; both add
    // complexity for a marginal case.
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("foo.example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    let d = make_domain("foo.example.com", true, Some("cf"));
    let plan = plan_issuance(
        &["foo.example.com".into(), "bar.example.com".into()],
        &d,
        &idx,
    )
    .unwrap();
    assert_eq!(
        plan.challenges,
        vec![
            ("foo.example.com".into(), ChallengeType::Dns01),
            ("bar.example.com".into(), ChallengeType::Dns01),
        ]
    );
}

#[test]
fn plan_unknown_provider_errors() {
    // domain.dns_provider points to a name that no longer exists.
    let providers: Vec<DnsProvider> = vec![];
    let domains = vec![make_domain("example.com", true, Some("ghost"))];
    let idx = DnsIndex::build(&providers, &domains);
    let d = make_domain("example.com", true, Some("ghost"));
    let err = plan_issuance(&["example.com".into()], &d, &idx).unwrap_err();
    assert!(err.to_string().contains("unknown"), "{err}");
}

// ---- Issue #55: per-domain challenge_kind tests ----
//
// The pre-#55 behaviour was implicit (DNS-01 for any domain with a
// DNS provider, HTTP-01 otherwise, dns-persist-01 for wildcards).
// Post-#55 the domain row carries an explicit
// `challenge_kind: Option<ChallengeKind>` that the planner honours
// — the spec requires six scenarios below and a clear error
// message containing "RFC 8555 §8.3" for the wildcard × http-01
// case. These tests pin the behaviour so a future refactor
// cannot silently change it.

#[test]
fn plan_explicit_http01_non_wildcard() {
    // Non-wildcard, no DNS provider, explicit http-01 — ok.
    let idx = DnsIndex::default();
    let d = make_domain_with_kind("example.com", true, None, Some(ChallengeKind::Http01));
    let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
    assert_eq!(plan.effective_kind, ChallengeKind::Http01);
    assert_eq!(
        plan.challenges,
        vec![("example.com".into(), ChallengeType::Http01)]
    );
    assert!(plan.dns_provider_name.is_none());
}

#[test]
fn plan_explicit_dns01_with_provider() {
    // FQDN with linked DNS provider, explicit dns-01 — must use dns-01.
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    let d = make_domain_with_kind("example.com", true, Some("cf"), Some(ChallengeKind::Dns01));
    let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
    assert_eq!(plan.effective_kind, ChallengeKind::Dns01);
    assert_eq!(
        plan.challenges,
        vec![("example.com".into(), ChallengeType::Dns01)]
    );
    assert_eq!(plan.dns_provider_name.as_deref(), Some("cf"));
}

#[test]
fn plan_explicit_dns_persist01_with_provider() {
    // FQDN with linked DNS provider, explicit dns-persist-01 — must
    // use dns-persist-01 (the plan's effective_kind is the source
    // of truth; the per-SAN ChallengeType stays Dns01 for
    // backwards-compat with the legacy match arms in ngx::acme).
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    let d = make_domain_with_kind(
        "example.com",
        true,
        Some("cf"),
        Some(ChallengeKind::DnsPersist01),
    );
    let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
    assert_eq!(plan.effective_kind, ChallengeKind::DnsPersist01);
    assert_eq!(plan.dns_provider_name.as_deref(), Some("cf"));
}

#[test]
fn plan_explicit_http01_with_wildcard_rejected() {
    // Wildcard + explicit http-01 must be rejected with an error
    // message containing "RFC 8555 §8.3" (issue #55 verification
    // item + RFC 8555 §8.3 itself).
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    let d = make_domain_with_kind(
        "*.example.com",
        true,
        Some("cf"),
        Some(ChallengeKind::Http01),
    );
    let err = plan_issuance(&["*.example.com".into()], &d, &idx).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("RFC 8555 §8.3"),
        "error must contain the RFC reference, got: {msg}"
    );
}

#[test]
fn plan_null_with_dns_provider_resolves_to_dns01() {
    // NULL challenge_kind + DNS provider linked — auto default is
    // dns-01 (NOT dns-persist-01, NOT http-01).
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    let d = make_domain_with_kind("example.com", true, Some("cf"), None);
    let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
    assert_eq!(plan.effective_kind, ChallengeKind::Dns01);
    assert_eq!(
        plan.challenges,
        vec![("example.com".into(), ChallengeType::Dns01)]
    );
}

#[test]
fn plan_null_no_dns_provider_resolves_to_http01() {
    // NULL challenge_kind + no DNS provider — auto default is http-01.
    let idx = DnsIndex::default();
    let d = make_domain_with_kind("example.com", true, None, None);
    let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
    assert_eq!(plan.effective_kind, ChallengeKind::Http01);
    assert_eq!(
        plan.challenges,
        vec![("example.com".into(), ChallengeType::Http01)]
    );
}

#[test]
fn plan_dns01_without_provider_errors_scenario_c() {
    // DNS-01 explicitly chosen but no DNS provider linked — must
    // error with a "scenario C" message telling the operator
    // exactly what to do (the error mentions /dns admin page so
    // they can fix it without reading the docs).
    let idx = DnsIndex::default();
    let d = make_domain_with_kind("example.com", true, None, Some(ChallengeKind::Dns01));
    let err = plan_issuance(&["example.com".into()], &d, &idx).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("DNS provider"), "got: {msg}");
    assert!(
        msg.contains("/dns"),
        "expected remediation hint, got: {msg}"
    );
}

#[test]
fn plan_dns_persist01_without_provider_errors_scenario_c() {
    // Same as above for dns-persist-01.
    let idx = DnsIndex::default();
    let d = make_domain_with_kind("example.com", true, None, Some(ChallengeKind::DnsPersist01));
    let err = plan_issuance(&["example.com".into()], &d, &idx).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("DNS provider"), "got: {msg}");
}

#[test]
fn plan_explicit_choice_overrides_dns_provider_link() {
    // FQDN with linked DNS provider but explicit http-01 — the
    // user's choice wins. No DNS provider is needed for the
    // order (http-01 is the only challenge).
    let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
    let domains = vec![make_domain("example.com", true, Some("cf"))];
    let idx = DnsIndex::build(&providers, &domains);
    let d = make_domain_with_kind("example.com", true, Some("cf"), Some(ChallengeKind::Http01));
    let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
    assert_eq!(plan.effective_kind, ChallengeKind::Http01);
    assert!(plan.dns_provider_name.is_none());
}

#[test]
fn plan_challenge_kind_roundtrip_string() {
    // The on-disk form (lower-case, kebab-case) round-trips
    // through the public API. This pins the wire format so a
    // typo in `as_str` would break Pebble / admin tests.
    for k in ChallengeKind::ALL {
        let s = k.as_str();
        let parsed: ChallengeKind = s.parse().unwrap();
        assert_eq!(parsed, k, "roundtrip failed for {s}");
    }
}

// ---- Access log / issue #73 tests ----

/// Build a `Config` with the access-log knobs overridden. Other
/// fields fall through to `Config::default()`. We never call
/// `App::new` here so the test doesn't need a SQLite DB or a
/// cert dir.
fn make_log_config(recent: usize, capacity: usize) -> Config {
    Config {
        log: LogConfig {
            level: "info".into(),
            file: String::new(),
            access_log_recent: recent,
            access_log_capacity: capacity,
            // The access log's JSONL file (issue #385). The default
            // is a relative path — the tests that need the file set
            // their own.
            access_log_dir: crate::config::LogConfig::default().access_log_dir,
            // The bot log is always on (issue #117) — the
            // defaults are the operator-visible knobs.
            bot: crate::BotLogConfig::default(),
            referer: crate::RefererLogConfig::default(),
            tun: crate::TunLogConfig::default(),
            traffic: crate::TrafficConfig::default(),
        },
        ..Config::default()
    }
}

/// Build an AccessLogEntry with the fields set so equality
/// assertions can check them later. Uses `Utc::now()` for the
/// timestamp; equality on the `path` is enough to disambiguate.
fn make_entry(method: &str, path: &str, status: u16) -> AccessLogEntry {
    AccessLogEntry {
        timestamp: Utc::now(),
        method: method.into(),
        path: path.into(),
        host: "example.com".into(),
        status,
        duration_ms: 7,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "10.0.0.1".into(),
        user_agent: None,
        referer: None,
        cache_hit: None,
    }
}

/// Stage-1 helper: build an entry with a known bot User-Agent
/// and a Googlebot-range client IP (`66.249.66.1`). Tests that
/// expect a verified hit must also call [`seed_googlebot_cidr`].
fn make_bot_entry(ua: &str, path: &str) -> AccessLogEntry {
    AccessLogEntry {
        timestamp: Utc::now(),
        method: "GET".into(),
        path: path.into(),
        host: "example.com".into(),
        status: 200,
        duration_ms: 12,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "66.249.66.1".into(),
        user_agent: Some(ua.into()),
        referer: None,
        cache_hit: None,
    }
}

/// Seed the App's knownbots verifier with a Googlebot CIDR so
/// `make_bot_entry` traffic verifies without a network refresh.
fn seed_googlebot_cidr(app: &App) {
    let v = app.bot_verifier.as_ref().expect("bot verifier enabled");
    v.seed_prefix("googlebot", "66.249.64.0/19")
        .expect("seed googlebot cidr");
}

/// The system configuration is published as an `Arc` **snapshot**
/// (issue #253).
///
/// The request path clones the handle, not the configuration: two
/// readers share one allocation, so a request never deep-copies
/// the whole configuration.
#[tokio::test]
async fn the_system_config_is_published_as_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

    let first = app.system_config.load_full();
    let second = app.system_config.load_full();
    assert!(
        Arc::ptr_eq(&first, &second),
        "two readers must share the published snapshot, not two copies"
    );
    assert_eq!(
        first.pgl_headers_enabled, second.pgl_headers_enabled,
        "the snapshot carries the configuration"
    );
}

/// A published revision is visible to the **next** reader, and an
/// in-flight request keeps the revision it started with (issue #331,
/// R1).
///
/// The routing revision is published with one swap of an `ArcSwap`:
/// a request that already took the handle holds the old revision
/// until it answers, and nothing about the publication reaches it.
#[tokio::test]
async fn index_publish_is_visible_to_next_request_and_inflight_keeps_old() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

    // The request that is in flight: it took the revision before the
    // reload and holds it until it is answered.
    let inflight = app.indexes.load_full();
    assert!(
        crate::index::lookup_site(&inflight, "new.example.com").is_none(),
        "the site is not published yet"
    );

    let site = Site {
        name: "new".into(),
        backend: "http://127.0.0.1:8080".into(),
        enabled: true,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    let domain = Domain {
        domain: "new.example.com".into(),
        site_name: "new".into(),
        enabled: true,
        auto_issue: false,
        dns_provider: None,
        challenge_kind: None,
        created_at: Utc::now(),
    };
    app.with_db_res(move |db| {
        crate::db::upsert_site(db, &site)?;
        crate::db::upsert_domain(db, &domain)
    })
    .await
    .expect("the rows are written");
    app.reload_indexes().await;

    // The next request reads the new revision…
    let next = app.indexes.load_full();
    assert!(
        crate::index::lookup_site(&next, "new.example.com").is_some(),
        "a request that starts after the publication must see the new revision"
    );
    assert!(
        !Arc::ptr_eq(&inflight, &next),
        "a publication is a new revision, not an in-place edit"
    );

    // …and the in-flight one still reads the revision it started
    // with: the publication cannot move a request to another backend.
    assert!(
        crate::index::lookup_site(&inflight, "new.example.com").is_none(),
        "an in-flight request must keep the revision it started with"
    );
}

/// The database query runs **off** the async worker thread
/// (issue #253).
///
/// The connection is a synchronous SQLite connection, so a query
/// on a worker thread is a worker thread that is not proxying
/// requests.
#[tokio::test]
async fn with_db_runs_the_query_off_the_worker_thread() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

    let worker = std::thread::current().id();
    let query_thread = app
        .with_db(|_| std::thread::current().id())
        .await
        .expect("the query ran");
    assert_ne!(
        query_thread, worker,
        "the query must not run on the async worker thread"
    );

    // The query really saw the database.
    let sites = app
        .with_db(|db| crate::db::list_sites(db).unwrap_or_default())
        .await
        .expect("the query ran");
    assert!(sites.is_empty(), "a fresh database has no sites");
}

/// The two wrappers the routes use run their query off the worker
/// thread too (issue #254).
///
/// `with_db_or` answers a read whose failure the caller never
/// sees, `with_db_res` answers a write whose failure the caller
/// has to see. Both move the query onto the blocking pool — a
/// query that ran on a worker would still borrow a worker thread
/// from the pool that proxies requests.
#[tokio::test]
async fn the_fallback_wrappers_run_the_query_off_the_worker_thread() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

    let worker = std::thread::current().id();
    let read_thread = app.with_db_or(|_| Some(std::thread::current().id())).await;
    assert_ne!(
        read_thread,
        Some(worker),
        "the read must not run on the async worker thread"
    );

    let write_thread = app
        .with_db_res(|_| Ok(std::thread::current().id()))
        .await
        .expect("the write ran");
    assert_ne!(
        write_thread, worker,
        "the write must not run on the async worker thread"
    );
}

/// A panicking query leaves the connection usable (issue #254).
///
/// The query runs on the blocking pool, where the panic is
/// caught: the caller is told the query failed and the request
/// carries on, instead of the panic unwinding the request's own
/// task. The connection is handed back either way — the lock is
/// a `tokio::sync::Mutex`, which has no poisoning.
#[tokio::test]
async fn a_panicking_query_leaves_the_connection_usable() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

    let panicked = app.with_db(|_| panic!("the query panicked")).await;
    assert!(
        panicked.is_err(),
        "the panic is reported to the caller, not swallowed"
    );

    // The connection is still usable.
    let sites = app
        .with_db(|db| crate::db::list_sites(db).unwrap_or_default())
        .await
        .expect("the query ran");
    assert!(sites.is_empty(), "a fresh database has no sites");
}

/// A new routing revision re-arms the warnings (issue #327).
///
/// The registry of the warnings already written lives on the `App`,
/// and `reload_indexes` is what publishes a new routing revision. The
/// two are wired together **here**: a warning the operator has already
/// seen is written again once the configuration changed — and not
/// before.
///
/// The test pins the wiring, not the registry: `clear()` on its own
/// is exercised in `crate::warnings::tests`. Deleting the
/// `warn_once.clear()` call from `reload_indexes` leaves the registry
/// green and the warnings silent for the life of the process.
#[tokio::test]
async fn a_new_routing_revision_re_arms_the_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

    assert!(
        app.warn_once
            .should_warn("site-a", "origin-guard/empty-allowlist"),
        "the first warning is written"
    );
    assert!(
        !app.warn_once
            .should_warn("site-a", "origin-guard/empty-allowlist"),
        "the second one is not"
    );

    app.reload_indexes().await;

    assert!(
        app.warn_once
            .should_warn("site-a", "origin-guard/empty-allowlist"),
        "a new routing revision must re-arm the warnings: the configuration \
         they describe may have changed"
    );
}

/// The bot side-channel trusts the verdict it is handed — it does
/// not verify the crawler a second time (issue #253).
///
/// `push_access_log` verifies on its own; `push_access_log_verified`
/// does not. An entry whose user agent and address would **not**
/// verify is still recorded when the caller hands the verdict in —
/// which is exactly what "verified once per request" means.
#[tokio::test]
async fn the_bot_log_trusts_the_verdict_it_is_handed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();
    seed_googlebot_cidr(&app);

    // An entry whose address is **outside** the seeded range: the
    // verification would fail closed.
    let mut entry = make_bot_entry("Mozilla/5.0 (compatible; Googlebot/2.1)", "/bot");
    entry.client_ip = "198.51.100.9".into();

    // Without a verdict the entry is not a bot's.
    app.push_access_log_verified(Arc::new(entry.clone()), None);
    assert!(
        app.recent_bot_log().is_empty(),
        "no verdict means no bot entry"
    );

    // With the verdict the entry is recorded — the side-channel
    // does not verify it again.
    let bot = BotIdentity {
        name: "googlebot".into(),
        vendor: "Google".into(),
        category: crate::bot::BotCategory::SearchEngine,
    };
    app.push_access_log_verified(Arc::new(entry), Some(bot));
    let bots = app.recent_bot_log();
    assert_eq!(bots.len(), 1, "the handed verdict is recorded");
    assert_eq!(bots[0].bot_name, "googlebot");
}

#[test]
fn domain_effective_challenge_kind_explicit_wins() {
    // `effective_challenge_kind` is a pure projection: explicit
    // `Some(_)` wins over the auto default. The function does
    // NOT enforce wildcard × http-01 (that lives in the planner
    // and the admin form).
    let d = make_domain_with_kind(
        "*.example.com",
        true,
        Some("cf"),
        Some(ChallengeKind::Http01),
    );
    // Even though this is a wildcard, the helper returns
    // Http01 because the caller asked for it. The planner
    // is the place that rejects this combination.
    assert_eq!(d.effective_challenge_kind(true), ChallengeKind::Http01);
}

#[test]
fn domain_effective_challenge_kind_auto_with_dns() {
    let d = make_domain("example.com", true, Some("cf"));
    assert_eq!(d.effective_challenge_kind(true), ChallengeKind::Dns01);
}

#[test]
fn domain_effective_challenge_kind_auto_without_dns() {
    let d = make_domain("example.com", true, None);
    assert_eq!(d.effective_challenge_kind(false), ChallengeKind::Http01);
}

#[test]
fn domain_has_wildcard_san() {
    assert!(Domain::has_wildcard_san(&["*.example.com".into()]));
    assert!(Domain::has_wildcard_san(&[
        "example.com".into(),
        "*.example.com".into(),
    ]));
    assert!(!Domain::has_wildcard_san(&["example.com".into()]));
    assert!(!Domain::has_wildcard_san(&[]));
}

#[test]
fn push_access_log_zero_capacity_does_not_panic_or_block() {
    // access_log_capacity=0 must not panic (the channel uses
    // max(1, …) internally) and must not block. We just
    // exercise the API; the test passing is the proof.
    let cfg = make_log_config(10, 0);
    // We can construct an App-equivalent path by manually
    // building the channel + buffer. The cap=0 channel
    // variant in App::new uses max(1) to avoid the
    // `Sender::new(0)` trap, but the ring buffer is what
    // matters here for the "no panic" assertion.
    let tx = LogBroadcast::new(1);
    let buf = AccessLogBuffer::new(cfg.log.access_log_recent);
    // Mirror App::push_access_log.
    buf.push(Arc::new(make_entry("GET", "/a", 200)));
    let _ = tx.send(Arc::new(make_entry("GET", "/a", 200)));
    // Ring buffer should hold the entry.
    assert_eq!(buf.snapshot().len(), 1);
}

#[test]
fn push_access_log_ring_buffer_evicts_oldest() {
    // The ring buffer is the source of truth for replay; verify
    // that exceeding `access_log_recent` evicts the oldest
    // entry, regardless of how many broadcast subscribers are
    // listening.
    let cfg = make_log_config(3, 100);
    let buf = AccessLogBuffer::new(cfg.log.access_log_recent);
    for i in 0..5 {
        buf.push(Arc::new(make_entry("GET", &format!("/p{i}"), 200)));
    }
    let snap = buf.snapshot();
    assert_eq!(snap.len(), 3);
    assert_eq!(snap[0].path, "/p2");
    assert_eq!(snap[1].path, "/p3");
    assert_eq!(snap[2].path, "/p4");
}

#[test]
fn push_access_log_zero_subscribers_completes_ok() {
    // `App::push_access_log` MUST NOT panic or block when there
    // are zero subscribers — this is the "zero-overhead when no
    // subscribers" hard requirement from the issue. Construct
    // an `App` (requires a tempdir DB) and verify pushes are
    // silent + the ring buffer still receives them.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    // No broadcast subscribers — this is the key property
    // being asserted.
    let cfg = make_log_config(50, 16);
    let cert_mgr = CertManager::default();
    let app = App::new(&db_path, cfg, cert_mgr).unwrap();

    for i in 0..10 {
        // push_access_log returns (); we just need it not to
        // panic. With zero subscribers the broadcast
        // `.send()` returns Err(SendError) which we discard
        // — exactly the "drop the error, do not crash" design.
        app.push_access_log(make_entry("GET", &format!("/p{i}"), 200));
    }

    // Ring buffer received every push.
    let snap = app.recent_access_log();
    assert_eq!(snap.len(), 10);
    assert_eq!(snap[0].path, "/p0");
    assert_eq!(snap[9].path, "/p9");
}

/// With nobody listening, the request path must not touch the
/// broadcast channel's lock at all (issue #335, R1).
///
/// `tokio::sync::broadcast::Sender::send` takes the channel's tail
/// lock *before* it looks at the receiver count, so a gateway with
/// no admin page open used to pay for a cross-core lock acquisition
/// on every request. The channel wrapper keeps its own subscriber
/// count and skips the send — the count of "sends that reached the
/// channel" is what this test pins.
#[test]
fn access_log_push_skips_broadcast_without_subscribers() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let cert_mgr = CertManager::default();
    let app = App::new(&db_path, cfg, cert_mgr).unwrap();

    assert_eq!(app.access_log_tx.subscribers(), 0);

    for i in 0..10 {
        app.push_access_log(make_entry("GET", &format!("/p{i}"), 200));
    }

    assert_eq!(
        app.access_log_tx.send_attempts(),
        0,
        "no push may reach the broadcast channel while nobody \
         listens — the channel's lock is the cost the request path \
         no longer pays"
    );
    // The ring buffer still received every entry: the skip is about
    // the live stream, not about the log itself.
    assert_eq!(app.recent_access_log().len(), 10);
}

/// The other side of the same coin: with a subscriber, the channel
/// **is** used. Without this the skip above could be implemented by
/// never sending at all.
#[test]
fn access_log_push_reaches_the_channel_with_a_subscriber() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let cert_mgr = CertManager::default();
    let app = App::new(&db_path, cfg, cert_mgr).unwrap();

    let _sub = app.access_log_tx.subscribe();
    assert_eq!(app.access_log_tx.subscribers(), 1);

    app.push_access_log(make_entry("GET", "/live", 200));

    assert_eq!(
        app.access_log_tx.send_attempts(),
        1,
        "a subscriber must receive the entry — the skip is only for \
         the nobody-listening case"
    );
}

#[test]
fn push_access_log_broadcasts_to_subscriber() {
    // `App::push_access_log` MUST deliver the entry to a live
    // subscriber on the broadcast channel. Subscribe first, push
    // once, read once.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let cert_mgr = CertManager::default();
    let app = App::new(&db_path, cfg, cert_mgr).unwrap();

    let mut rx = app.access_log_tx.subscribe();
    app.push_access_log(make_entry("POST", "/submit", 201));

    // The entry must arrive. tokio broadcast is not a blocking
    // channel but it is delivered into a `recv()` future
    // synchronously when the sender is on the same runtime; if
    // not, this short timeout (1s) is plenty for the in-process
    // test.
    let entry = tokio_test_block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("recv timed out")
            .expect("broadcast channel closed unexpectedly")
    });
    assert_eq!(entry.method, "POST");
    assert_eq!(entry.path, "/submit");
    assert_eq!(entry.status, 201);
}

/// The fan-out **shares** one entry: the ring buffer and the
/// broadcast carry the very same allocation (issue #224).
///
/// Two copies would be equal in every field, so only the
/// allocation's identity tells the two designs apart — hence
/// `Arc::ptr_eq` rather than a field comparison.
#[test]
fn push_access_log_shares_one_entry_with_the_ring_buffer_and_the_broadcast() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let cert_mgr = CertManager::default();
    let app = App::new(&db_path, cfg, cert_mgr).unwrap();

    let mut rx = app.access_log_tx.subscribe();
    app.push_access_log(make_entry("GET", "/shared", 200));

    let snap = app.recent_access_log();
    assert_eq!(snap.len(), 1);

    let received = tokio_test_block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("recv timed out")
            .expect("broadcast channel closed unexpectedly")
    });

    assert!(
        Arc::ptr_eq(&snap[0], &received),
        "the ring buffer and the broadcast must carry the same entry, \
             not two copies of it"
    );
}

/// Tiny helper to block on a future from a non-async test fn.
/// Used only by `push_access_log_broadcasts_to_subscriber`.
fn tokio_test_block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fut)
}

// ---- Bot log side-channel tests (searchenginebots stage-1) ----
//
// These tests pin the contract of `push_access_log`'s bot
// fan-out: every detected bot must land in the four sinks
// (ring buffer / stats / writer queue / broadcast), and
// non-bot traffic must NOT touch any of them. They also pin
// the "always on" behaviour (issue #117): there is no switch
// that turns the side-channel off.

#[test]
fn bot_log_is_always_on() {
    // The knownbots verifier and the JSONL writer exist in every
    // `App` — the rate limiter's known-bot exemption depends on
    // the verifier being present, and the retired
    // `log.bot.enabled` key no longer has any effect.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(
        app.bot_verifier.is_some(),
        "the knownbots verifier must always be present"
    );
    assert!(
        app.bot_writer.is_some(),
        "the bot log writer must always be present"
    );
}

#[test]
fn push_access_log_googlebot_routes_to_bot_sinks() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let cert_mgr = CertManager::default();
    let app = App::new(&db_path, cfg, cert_mgr).unwrap();
    seed_googlebot_cidr(&app);

    // Subscribe to the bot broadcast before pushing so we can
    // verify the entry reaches a live subscriber.
    let mut bot_rx = app.bot_log_tx.subscribe();

    let ua = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
    app.push_access_log(make_bot_entry(ua, "/sitemap.xml"));

    // 1) Bot ring buffer received it.
    let snap = app.recent_bot_log();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].bot_name, "googlebot");
    assert_eq!(snap[0].bot_vendor, "Google");
    assert_eq!(snap[0].path, "/sitemap.xml");
    assert!(snap[0].ua.contains("Googlebot"));

    // 2) Stats counter incremented.
    let (rows, summary) = app.bot_stats_top_n(10);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].bot_name, "googlebot");
    assert_eq!(rows[0].hits, 1);
    assert_eq!(summary.total_records, 1);

    // 3) Bot broadcast delivered it.
    let delivered = tokio_test_block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(1), bot_rx.recv())
            .await
            .expect("bot recv timed out")
            .expect("bot broadcast channel closed unexpectedly")
    });
    assert_eq!(delivered.bot_name, "googlebot");
    assert_eq!(delivered.path, "/sitemap.xml");

    // 4) Generic access log ALSO received it (both paths run).
    assert_eq!(app.recent_access_log().len(), 1);
}

/// The bot fan-out **shares** one entry: the ring buffer, the writer
/// queue and the live channel carry the very same allocation
/// (issue #335, R3).
///
/// Copies would be equal in every field, so only the allocation's
/// identity tells the two designs apart — hence `Arc::ptr_eq`
/// rather than a field comparison.
#[test]
fn bot_log_entry_is_shared_across_the_fan_out() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let cert_mgr = CertManager::default();
    let app = App::new(&db_path, cfg, cert_mgr).unwrap();
    seed_googlebot_cidr(&app);

    let mut bot_rx = app.bot_log_tx.subscribe();

    let ua = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
    app.push_access_log(make_bot_entry(ua, "/sitemap.xml"));

    // 1) The ring buffer's entry.
    let snap = app.recent_bot_log();
    assert_eq!(snap.len(), 1);

    // 2) The writer queue's entry — the same allocation.
    let writer = app
        .bot_writer
        .as_ref()
        .expect("the bot writer is always on");
    let queued = writer.queued();
    assert_eq!(queued.len(), 1);
    assert!(
        Arc::ptr_eq(&snap[0], &queued[0]),
        "the ring buffer and the writer queue must carry the same \
         entry, not two copies of it"
    );

    // 3) The live channel's entry — the same allocation again.
    let delivered = tokio_test_block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(1), bot_rx.recv())
            .await
            .expect("bot recv timed out")
            .expect("bot broadcast channel closed unexpectedly")
    });
    assert!(
        Arc::ptr_eq(&snap[0], &delivered),
        "the ring buffer and the broadcast must carry the same entry, \
         not two copies of it"
    );
}

/// The bot row carries the request's `Referer` header — the same
/// string the access log carries, verbatim.
///
/// The two logs have to agree on one request: an analyst that
/// joins a crawler hit against the access log must not find two
/// different referers for the same request.
#[test]
fn push_access_log_carries_the_referer_into_the_bot_row() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    seed_googlebot_cidr(&app);

    let ua = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
    let mut entry = make_bot_entry(ua, "/sitemap.xml");
    // Verbatim: the query string and the fragment survive, because
    // the proxy does not parse the value.
    entry.referer = Some("https://news.example.org/a/b?q=1#frag".into());
    app.push_access_log(entry);

    let snap = app.recent_bot_log();
    assert_eq!(snap.len(), 1);
    assert_eq!(
        snap[0].referer.as_deref(),
        Some("https://news.example.org/a/b?q=1#frag")
    );
}

#[test]
fn push_access_log_forged_googlebot_does_not_touch_bot_sinks() {
    // Real UA marker but IP outside Google's published ranges
    // → fail closed, no bot-log entry.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    seed_googlebot_cidr(&app);

    let mut entry = make_bot_entry(
        "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
        "/secret",
    );
    entry.client_ip = "1.2.3.4".into();
    app.push_access_log(entry);

    assert!(app.recent_bot_log().is_empty());
    let (rows, summary) = app.bot_stats_top_n(10);
    assert!(rows.is_empty());
    assert_eq!(summary.total_records, 0);
    // Access log still records the request.
    assert_eq!(app.recent_access_log().len(), 1);
}

#[test]
fn push_access_log_non_bot_ua_does_not_touch_bot_sinks() {
    // A regular Chrome UA must not be classified as a bot and
    // therefore must not produce any bot-side writes.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();

    let chrome_ua = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
    app.push_access_log(make_bot_entry(chrome_ua, "/page"));

    // Bot sinks are empty.
    assert!(app.recent_bot_log().is_empty());
    let (rows, summary) = app.bot_stats_top_n(10);
    assert!(rows.is_empty());
    assert_eq!(summary.total_records, 0);

    // Generic access log got the entry (it's still a normal request).
    assert_eq!(app.recent_access_log().len(), 1);
}

#[test]
fn push_access_log_missing_ua_does_not_touch_bot_sinks() {
    // No UA → detect_bot returns None → bot fan-out skipped.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();

    // make_entry has user_agent=None.
    app.push_access_log(make_entry("GET", "/page", 200));

    assert!(app.recent_bot_log().is_empty());
    let (rows, _) = app.bot_stats_top_n(10);
    assert!(rows.is_empty());
}

#[test]
fn push_access_log_unparseable_client_ip_skips_bot_sinks() {
    // `client_ip::UNKNOWN` ("unknown") and any other non-IP
    // sentinel must not enter the bot log, even with a real
    // Googlebot UA and a seeded CIDR.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    seed_googlebot_cidr(&app);

    let mut entry = make_bot_entry(
        "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
        "/sitemap.xml",
    );
    entry.client_ip = crate::client_ip::UNKNOWN.into();
    app.push_access_log(entry);

    assert!(app.recent_bot_log().is_empty());
    let (rows, _) = app.bot_stats_top_n(10);
    assert!(rows.is_empty());
    assert_eq!(app.recent_access_log().len(), 1);
}

#[test]
fn push_access_log_unverified_ua_never_reaches_the_bot_sinks() {
    // An unverified claim (the UA says Googlebot but the IP is
    // not in Google's range) must stay out of every sink — the
    // side-channel is fail-closed.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    seed_googlebot_cidr(&app);

    let ua = "Mozilla/5.0 (compatible; Googlebot/2.1)";
    // `make_bot_entry` reports 66.249.66.1 — inside the seeded
    // Googlebot range. Use an address outside it so the claim
    // stays unverified.
    let mut entry = make_bot_entry(ua, "/sitemap.xml");
    entry.client_ip = "203.0.113.9".into();
    app.push_access_log(entry);

    assert!(app.recent_bot_log().is_empty());
    let (rows, _) = app.bot_stats_top_n(10);
    assert!(rows.is_empty());
}

#[test]
fn push_access_log_multiple_bots_aggregate_in_stats() {
    // Three googlebot hits + two bingbot hits → two rows,
    // correct hit counts, summary reflects the total.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    seed_googlebot_cidr(&app);
    app.bot_verifier
        .as_ref()
        .unwrap()
        .seed_prefix("bingbot", "40.77.0.0/16")
        .unwrap();

    let google = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
    let bing = "Mozilla/5.0 (compatible; bingbot/2.0; +http://www.bing.com/bingbot.htm)";
    for path in ["/a", "/b", "/c"] {
        app.push_access_log(make_bot_entry(google, path));
    }
    for path in ["/x", "/y"] {
        let mut e = make_bot_entry(bing, path);
        // bingbot seed above; use an IP inside that range.
        e.client_ip = "40.77.167.12".into();
        app.push_access_log(e);
    }

    let (rows, summary) = app.bot_stats_top_n(10);
    assert_eq!(rows.len(), 2);
    assert_eq!(summary.total_records, 5);
    assert_eq!(summary.total_hits, 5);
    let google_row = rows.iter().find(|r| r.bot_name == "googlebot").unwrap();
    let bing_row = rows.iter().find(|r| r.bot_name == "bingbot").unwrap();
    assert_eq!(google_row.hits, 3);
    assert_eq!(bing_row.hits, 2);
}

/// End-to-end: push a bot entry through `App::push_access_log`,
/// let the spawned writer task drain the queue, verify the
/// JSONL file contains the entry.
///
/// This is the only stage-1 test that exercises the
/// background-task path (all the others run as plain `#[test]`
/// and so never spawn the writer — `bot_writer` stays `None`).
/// The test pins the contract that `App::new` correctly
/// spawns the writer when a tokio runtime is in scope and
/// that the writer actually drains the queue.
#[tokio::test]
async fn push_access_log_writer_task_writes_jsonl_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let mut cfg = make_log_config(50, 16);
    // Point the writer at the same tempdir so we can read the
    // file back without crossing mount points.
    cfg.log.bot.dir = dir.path().to_path_buf();
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(
        app.bot_writer.is_some(),
        "writer must exist when bot log is enabled"
    );
    // `App::new` no longer spawns the writer task — it runs
    // before any tokio runtime exists. Production callers
    // invoke `start_bot_writer` from inside `block_on_host`;
    // this test does the equivalent — but starts the **writer
    // alone**: the knownbots workers reach the network, and a
    // unit test must not leave a downloader running for the rest
    // of the suite.
    assert!(
        app.start_bot_log_writer(),
        "writer task must spawn inside the #[tokio::test] runtime"
    );
    seed_googlebot_cidr(&app);
    app.bot_verifier
        .as_ref()
        .unwrap()
        .seed_prefix("bingbot", "40.77.0.0/16")
        .unwrap();

    app.push_access_log(make_bot_entry(
        "Mozilla/5.0 (compatible; Googlebot/2.1)",
        "/sitemap.xml",
    ));
    let mut bing = make_bot_entry("Mozilla/5.0 (compatible; bingbot/2.0)", "/other.xml");
    bing.client_ip = "40.77.167.12".into();
    app.push_access_log(bing);

    // Wait for the background writer to drain. 200 ms is plenty
    // for two entries (the writer is woken immediately by
    // `Notify::notify_one`); we poll the file rather than
    // `sleep` for a fixed interval to keep the test snappy.
    let today = chrono::Utc::now().date_naive();
    let path = dir.path().join(format!("bot-{today}.jsonl"));
    let mut found: Option<String> = None;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        if let Ok(s) = std::fs::read_to_string(&path)
            && s.lines().count() >= 2
        {
            found = Some(s);
            break;
        }
    }

    // Trigger the final flush so the test exits deterministically.
    app.shutdown_bot_writer().await;

    let body = found.expect("jsonl file should have ≥2 lines after polling");
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 JSONL lines, got: {body}");
    // Spot-check each line is parseable JSON with the right bot.
    let v0: serde_json::Value = serde_json::from_str(lines[0]).expect("line 0 must be valid JSON");
    let v1: serde_json::Value = serde_json::from_str(lines[1]).expect("line 1 must be valid JSON");
    let names: Vec<&str> = [v0["bot_name"].as_str(), v1["bot_name"].as_str()]
        .iter()
        .filter_map(|s| *s)
        .collect();
    assert!(names.contains(&"googlebot"), "missing googlebot in: {body}");
    assert!(names.contains(&"bingbot"), "missing bingbot in: {body}");
}

/// Regression test for the post-merge critical bug:
/// `start_bot_writer` must return `false` (not panic) when
/// called from a sync `#[test]` (no tokio runtime), and
/// `start_bot_writer` must be **idempotent** — a second call
/// after a successful first one is a silent no-op, so a
/// careless main.rs that calls it twice doesn't double-spawn
/// the writer task.
#[test]
fn start_bot_writer_no_runtime_returns_false_without_panic() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    // No `#[tokio::test]` ⇒ no runtime in scope. The call
    // must NOT panic and must NOT spawn the task; instead it
    // logs a warning and returns false. The `bot_writer`
    // object itself is still Some so the in-memory fan-out
    // continues to work — only JSONL disk writes are dormant.
    assert!(!app.start_bot_writer());
}

#[tokio::test]
async fn start_bot_writer_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let mut app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    // Drop the verifier: the knownbots workers reach the network
    // (they refresh the published IP lists), and the published
    // crate runs them on a thread of its own — a worker started
    // by a unit test would keep downloading after the test
    // returned. The assertion here is about the writer task.
    app.bot_verifier = None;
    assert!(app.start_bot_writer(), "first spawn must succeed");
    assert!(
        !app.start_bot_writer(),
        "second call must be a silent no-op (return false)"
    );
}

/// The writer task and the knownbots workers are two different
/// things, and a unit test must be able to start one without the
/// other: the knownbots workers download the published IP lists
/// over the network, and the published crate runs them on a thread
/// of their own — a worker started by a test would keep
/// downloading long after the test returned.
///
/// So `start_bot_log_writer` starts the writer alone, and
/// `start_bot_writer` — the production entry point — starts both.
#[tokio::test]
async fn the_writer_task_can_start_without_the_knownbots_workers() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let mut cfg = make_log_config(50, 16);
    // A cache root of its own, so the assertion below cannot see
    // the lists a previous run downloaded into the default one.
    cfg.log.bot.cache_dir = dir.path().join("bot-cache");
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(
        app.start_bot_log_writer(),
        "the writer task must spawn on its own"
    );
    // The knownbots workers were not started, so the verifier
    // never went out to the network: no prefix list was
    // downloaded into the cache root of this app.
    let cache = app.bot_verifier.as_ref().unwrap().root().join("googlebot");
    assert!(
        !cache.join("ips.txt").exists(),
        "a unit test must not download the vendor IP lists"
    );
}

// ---- Writer supervision (issue #219) ----

/// Wait until the bot writer task is running, or give up.
///
/// The supervisor is a task of its own, so the state it publishes
/// lands a scheduling tick after the call that started it.
async fn wait_for_bot_writer_alive(app: &App) -> bool {
    for _ in 0..200 {
        if app.bot_writer_health().alive {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    false
}

/// The panel has to be able to tell "no crawler traffic today"
/// apart from "the writer is dead" — so it needs to know whether
/// the writer task is running.
#[tokio::test]
async fn bot_writer_health_reports_a_running_writer() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    // The writer alone: the knownbots workers reach the network.
    assert!(app.start_bot_log_writer());
    assert!(
        wait_for_bot_writer_alive(&app).await,
        "the writer task must be running: {:?}",
        app.bot_writer_health()
    );
    let health = app.bot_writer_health();
    assert!(health.available, "the bot log is always on");
    assert!(health.alive);
    assert!(!health.failed, "a healthy writer has not failed");
    assert_eq!(health.restarts, 0);
    assert_eq!(health.dropped, 0);
}

/// The graceful shutdown has to stop the *supervisor* too, and it
/// has to do so inside the existing 5 s budget — the writer
/// flushes and exits, the supervisor sees the clean exit and
/// returns.
#[tokio::test]
async fn shutdown_bot_writer_stops_the_supervisor() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(app.start_bot_log_writer());
    assert!(wait_for_bot_writer_alive(&app).await);

    app.shutdown_bot_writer().await;

    let health = app.bot_writer_health();
    assert!(
        !health.alive,
        "the writer must be gone after the shutdown: {health:?}"
    );
    assert!(!health.failed, "a shutdown is not a failure: {health:?}");
}

/// The referer log is always on (issue #227), so the writer
/// always exists — the panel can always report on it.
///
/// The configuration still carries the retired key: a retired key
/// must not take the writer away.
#[tokio::test]
async fn the_referer_writer_is_always_available() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = crate::config::Config::from_str("log:\n  referer:\n    enabled: false\n")
        .expect("an old config must still parse");
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    let health = app.referer_writer_health();
    assert!(
        health.available,
        "the referer log is always on, so it always has a writer: {health:?}"
    );
    assert!(!health.alive);
    assert!(!health.failed);
}

/// A writer that panics must come back and keep writing the
/// same day's file.
///
/// The supervisor restarts the *same* `Arc`, so the queue the
/// writer had not drained yet is still there after the restart.
/// (A batch that was already being written when the panic hit is
/// lost — it had left the queue and had not reached the disk.)
#[tokio::test]
async fn bot_writer_keeps_writing_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let mut cfg = make_log_config(50, 16);
    cfg.log.bot.dir = dir.path().to_path_buf();
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    let writer = app.bot_writer.clone().expect("the bot writer exists");

    // The supervisor's factory: the first attempt panics, the
    // second one is the real writer. The state is the app's own,
    // so the panel's "Restarted N times" line is pinned end to
    // end.
    let state = app.bot_writer_state.clone();
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writer_for_task = writer.clone();
    let runs_for_task = runs.clone();
    let supervisor = tokio::spawn(crate::supervisor::supervise(
        state.clone(),
        "bot_log",
        SupervisorConfig {
            max_restarts: 5,
            stable_run: std::time::Duration::from_secs(60),
            backoff: std::time::Duration::from_millis(1),
            max_backoff: std::time::Duration::from_millis(5),
        },
        move || {
            let runs = runs_for_task.clone();
            let writer = writer_for_task.clone();
            async move {
                if runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    panic!("the writer task panicked");
                }
                writer.run().await;
            }
        },
    ));

    // Wait for the restart to have happened.
    let mut restarted = false;
    for _ in 0..200 {
        if state.restart_count() == 1 {
            restarted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(restarted, "the supervisor must restart the writer");
    assert_eq!(
        app.bot_writer_health().restarts,
        1,
        "the panel must see the restart"
    );

    // The entry goes into the queue of the *same* writer the
    // restarted task drains.
    let entry = crate::bot_log::BotLogEntry::from_access_log(
        &make_bot_entry(
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
            "/sitemap.xml",
        ),
        crate::bot::BotIdentity {
            name: "Googlebot".into(),
            vendor: "Google".into(),
            category: crate::bot::BotCategory::SearchEngine,
        },
    )
    .expect("a bot entry");
    writer.enqueue(Arc::new(entry));

    let today = chrono::Utc::now().date_naive();
    let path = crate::bot_log::file_path_for(dir.path(), today);
    let mut body = String::new();
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        if let Ok(text) = std::fs::read_to_string(&path) {
            body = text;
            if body.contains("/sitemap.xml") {
                break;
            }
        }
    }
    writer.shutdown();
    let _ = supervisor.await;
    assert!(
        body.contains("/sitemap.xml"),
        "the restarted writer must keep writing the day's file: {body}"
    );
}

// ---- Access log side-channel tests (issue #385) ----

/// Every request that enters the access log reaches the JSONL
/// writer's queue — including a plain request that is **not** a
/// crawler.
///
/// The bot branch of `push_access_log_verified` returns early for
/// every request that is not a verified crawler, and most traffic is
/// not a crawler: an enqueue placed after that branch would leave
/// the file empty for everything but the bots.
#[test]
fn a_plain_request_reaches_the_access_writer_queue() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let mut cfg = make_log_config(50, 16);
    cfg.log.access_log_dir = dir.path().join("logs/access");
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(app.access_writer.is_some());

    // A request without a User-Agent — it cannot be a crawler.
    let entry = Arc::new(make_entry("GET", "/plain", 200));
    app.push_access_log_verified(entry.clone(), None);

    let writer = app
        .access_writer
        .as_ref()
        .expect("the access writer is always on");
    let queued = writer.queued();
    assert_eq!(
        queued.len(),
        1,
        "a plain request must reach the access writer's queue"
    );
    assert_eq!(queued[0].path, "/plain");
    assert!(
        Arc::ptr_eq(&entry, &queued[0]),
        "the writer queue must carry the same entry, not a copy of it"
    );
}

/// The request path never touches the disk.
///
/// The log directory is a **regular file** here, so the writer's
/// `create_dir_all` would fail — but the fan-out must not notice:
/// the enqueue is a mutex push, and the failure is the writer task's
/// problem. A `push_access_log` that blocked or failed on a broken
/// log directory would turn a side channel into an outage.
#[test]
fn push_access_log_does_not_touch_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    // A regular file where the directory should be.
    let broken = dir.path().join("not-a-directory");
    fs::write(&broken, b"x").unwrap();

    let mut cfg = make_log_config(50, 16);
    cfg.log.access_log_dir = broken;
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();

    // The call returns and the entry is queued — the disk was not
    // touched on the way.
    app.push_access_log(make_entry("GET", "/no-disk", 200));
    let writer = app
        .access_writer
        .as_ref()
        .expect("the access writer is always on");
    assert_eq!(writer.queued().len(), 1);
}

/// The access writer's health is reported like the other two
/// side-channels (issue #385).
///
/// The `/logs` page has to tell "no traffic today" apart from "the
/// writer is dead" — the two look the same on every other view of
/// the side channel.
#[test]
fn the_access_writer_health_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let mut cfg = make_log_config(50, 16);
    cfg.log.access_log_dir = dir.path().join("logs/access");
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();

    let health = app.access_writer_health();
    assert!(health.available, "the access writer is always on");
    assert!(
        !health.alive,
        "the writer task was never started in this test"
    );
    assert_eq!(health.restarts, 0);
    assert_eq!(health.window_restarts, 0);
    assert!(!health.failed);
    assert_eq!(health.dropped, 0);
}

// ---- Referer log side-channel tests ----

/// Build a `RefererHit` for the given referrer host.
fn referer_hit(referer_host: &str) -> crate::referer::RefererHit {
    crate::referer::RefererHit {
        referer: format!("https://{referer_host}/landing"),
        referer_host: referer_host.into(),
    }
}

/// The referer fan-out must reach the ring buffer, the counters,
/// the JSONL writer and the broadcast channel — and must not
/// disturb the bot channel.
#[test]
fn push_referer_log_routes_to_every_referer_sink() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let mut cfg = make_log_config(50, 16);
    cfg.log.referer.dir = dir.path().to_path_buf();
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(app.referer_writer.is_some());

    let mut rx = app.referer_log_tx.subscribe();
    let entry = make_entry("GET", "/landing", 200);
    app.push_referer_log(&entry, &referer_hit("news.example.org"));

    // 1) Ring buffer.
    let snap = app.recent_referer_log();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].referer_host, "news.example.org");
    assert_eq!(snap[0].host, "example.com");
    assert_eq!(snap[0].path, "/landing");

    // 2) Counters.
    let (rows, summary) = app.referer_stats_top_n(10, |_| true);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].hits, 1);
    assert_eq!(rows[0].referer_host, "news.example.org");
    assert_eq!(rows[0].host, "example.com");
    assert_eq!(summary.total_hits, 1);

    // 3) Broadcast channel.
    let delivered = tokio_test_block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("referer recv timed out")
            .expect("referer broadcast channel closed unexpectedly")
    });
    assert_eq!(delivered.referer_host, "news.example.org");

    // 4) The bot channel is untouched — the two side-channels are
    //    independent.
    assert!(app.recent_bot_log().is_empty());
}

/// The referer fan-out **shares** one entry: the ring buffer, the
/// writer queue and the live channel carry the very same allocation
/// (issue #335, R3).
///
/// Copies would be equal in every field, so only the allocation's
/// identity tells the two designs apart — hence `Arc::ptr_eq`
/// rather than a field comparison.
#[test]
fn referer_log_entry_is_shared_across_the_fan_out() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let mut cfg = make_log_config(50, 16);
    cfg.log.referer.dir = dir.path().to_path_buf();
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();

    let mut rx = app.referer_log_tx.subscribe();
    let entry = make_entry("GET", "/landing", 200);
    app.push_referer_log(&entry, &referer_hit("news.example.org"));

    // 1) The ring buffer's entry.
    let snap = app.recent_referer_log();
    assert_eq!(snap.len(), 1);

    // 2) The writer queue's entry — the same allocation.
    let writer = app
        .referer_writer
        .as_ref()
        .expect("the referer writer is always on");
    let queued = writer.queued();
    assert_eq!(queued.len(), 1);
    assert!(
        Arc::ptr_eq(&snap[0], &queued[0]),
        "the ring buffer and the writer queue must carry the same \
         entry, not two copies of it"
    );

    // 3) The live channel's entry — the same allocation again.
    let delivered = tokio_test_block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("referer recv timed out")
            .expect("referer broadcast channel closed unexpectedly")
    });
    assert!(
        Arc::ptr_eq(&snap[0], &delivered),
        "the ring buffer and the broadcast must carry the same entry, \
         not two copies of it"
    );
}

/// The retired `log.referer.enabled: false` must not silence the
/// side-channel (issue #227).
///
/// The config is built through the real loader, so the test walks
/// the path an operator's old `ngx.yml` takes: the key is parsed,
/// ignored, and the referer log keeps recording.
#[test]
fn the_referer_log_records_even_when_the_config_carries_the_retired_key() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");

    let mut cfg = crate::config::Config::from_str("log:\n  referer:\n    enabled: false\n")
        .expect("an old config must still parse");
    // The loader merges the `NGX_*` environment layer, so the
    // knobs are pinned here rather than read from the YAML.
    cfg.log.referer.recent = 200;
    cfg.log.referer.capacity = 1000;
    cfg.log.referer.dir = dir.path().to_path_buf();

    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(
        app.referer_writer.is_some(),
        "the retired key must not take the writer away"
    );

    let entry = make_entry("GET", "/landing", 200);
    app.push_referer_log(&entry, &referer_hit("news.example.org"));

    assert_eq!(app.recent_referer_log().len(), 1);
    let (rows, summary) = app.referer_stats_top_n(10, |_| true);
    assert_eq!(rows.len(), 1);
    assert_eq!(summary.total_hits, 1);
}

/// The JSONL writer writes one JSON object per line into
/// `referer-YYYY-MM-DD.jsonl`.
#[tokio::test]
async fn push_referer_log_writer_task_writes_jsonl_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let mut cfg = make_log_config(50, 16);
    cfg.log.referer.dir = dir.path().to_path_buf();
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(
        app.start_referer_writer(),
        "writer task must spawn inside the #[tokio::test] runtime"
    );

    let entry = make_entry("GET", "/landing", 200);
    app.push_referer_log(&entry, &referer_hit("news.example.org"));

    let today = chrono::Utc::now().date_naive();
    let path = dir.path().join(format!("referer-{today}.jsonl"));
    let mut found: Option<String> = None;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        if let Ok(s) = std::fs::read_to_string(&path)
            && s.lines().count() >= 1
        {
            found = Some(s);
            break;
        }
    }

    app.shutdown_referer_writer().await;

    let body = found.expect("referer jsonl file should have 1 line after polling");
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 JSONL line, got: {body}");
    let v: serde_json::Value = serde_json::from_str(lines[0]).expect("line 0 must be valid JSON");
    assert_eq!(v["referer_host"], "news.example.org");
    assert_eq!(v["host"], "example.com");
    assert_eq!(v["path"], "/landing");
}

/// `start_referer_writer` must be a silent no-op without a
/// runtime (mirrors the bot writer's contract).
#[test]
fn start_referer_writer_no_runtime_returns_false_without_panic() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(!app.start_referer_writer());
}

#[tokio::test]
async fn start_referer_writer_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let cfg = make_log_config(50, 16);
    let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
    assert!(app.start_referer_writer(), "first spawn must succeed");
    assert!(
        !app.start_referer_writer(),
        "second call must be a silent no-op (return false)"
    );
}

/// A typo in an operator-supplied bot override file must not
/// take the gateway down: the file is skipped and reported, and
/// `App::new` still succeeds (issue #136).
#[test]
fn app_new_survives_a_malformed_bot_override() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("bot-cache");
    let conf_d = cache_dir.join("conf.d");
    fs::create_dir_all(&conf_d).unwrap();
    let broken = conf_d.join("broken.yaml");
    fs::write(&broken, "name: brokenbot\n  ua: [unclosed\n").unwrap();

    let db_path = dir.path().join("pangolin.db");
    let cfg = Config {
        log: LogConfig {
            bot: crate::BotLogConfig {
                cache_dir: cache_dir.clone(),
                ..crate::BotLogConfig::default()
            },
            ..LogConfig::default()
        },
        ..Config::default()
    };
    let app = App::new(&db_path, cfg, CertManager::default())
        .expect("App::new must survive a malformed bot override");

    let verifier = app.bot_verifier.as_ref().expect("bot verifier enabled");
    assert!(!verifier.bots().iter().any(|b| b.name == "brokenbot"));
    let errors = verifier.config_errors();
    assert_eq!(errors.len(), 1, "errors: {errors:?}");
    assert_eq!(errors[0].path, broken.display().to_string());
}

/// The HTTP/3 endpoint reads the site's **effective** provider
/// during the QUIC handshake, and refuses the handshake for a site
/// behind a front CDN or load balancer (issue #377, R3).
///
/// The lookup has to resolve the wildcard domain the same way the
/// routing table does — a handshake carries an SNI, and an SNI is
/// often a subdomain of a wildcard site.
#[test]
fn provider_for_host_resolves_the_effective_provider_of_the_site() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pangolin.db");
    let app = App::new(&db_path, Config::default(), CertManager::default()).unwrap();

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

    // The global default is `cloudflare`; the `direct` site overrides
    // it, the `lb` site does not.
    let global = crate::provider::GlobalProviderConfig {
        provider: ProviderKey::Cloudflare,
        ..Default::default()
    };
    let mut overrides: HashMap<String, crate::provider::SiteProviderOverride> = HashMap::new();
    overrides.insert(
        "direct".to_string(),
        crate::provider::SiteProviderOverride {
            provider: Some(ProviderKey::Direct),
            ..Default::default()
        },
    );
    overrides.insert(
        "lb".to_string(),
        crate::provider::SiteProviderOverride {
            provider: Some(ProviderKey::CustomLb),
            ..Default::default()
        },
    );

    let idx = Indexes::build_with_providers(
        vec![site("direct"), site("lb"), site("cdn")],
        vec![
            domain("direct.example.com", "direct"),
            domain("lb.example.com", "lb"),
            domain("cdn.example.com", "cdn"),
            domain("*.wild.example.com", "direct"),
        ],
        &HashMap::new(),
        &[],
        &HashMap::new(),
        &overrides,
        &HashMap::new(),
        &global,
    );
    app.indexes.store(Arc::new(idx));

    assert_eq!(
        app.provider_for_host("direct.example.com"),
        Some(ProviderKey::Direct),
        "a site's own override wins over the global default"
    );
    assert_eq!(
        app.provider_for_host("lb.example.com"),
        Some(ProviderKey::CustomLb),
        "a custom load balancer is a front terminator too"
    );
    assert_eq!(
        app.provider_for_host("cdn.example.com"),
        Some(ProviderKey::Cloudflare),
        "a site without an override inherits the global default"
    );
    assert_eq!(
        app.provider_for_host("sub.wild.example.com"),
        Some(ProviderKey::Direct),
        "the wildcard domain resolves to its site"
    );
    assert_eq!(
        app.provider_for_host("unknown.example.com"),
        None,
        "a host no site owns has no provider"
    );
}
