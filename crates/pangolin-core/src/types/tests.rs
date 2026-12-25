use super::*;

#[test]
fn site_serialize_roundtrip() {
    let s = Site {
        name: "customer-web".into(),
        backend: "office:http://192.168.1.100:8080".into(),
        enabled: true,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    let json = serde_json::to_string(&s).unwrap();
    let back: Site = serde_json::from_str(&json).unwrap();
    assert_eq!(s, back);
}

#[test]
fn domain_serialize_roundtrip() {
    let d = Domain {
        domain: "app.example.com".into(),
        site_name: "customer-web".into(),
        enabled: true,
        auto_issue: false,
        dns_provider: None,
        challenge_kind: None,
        created_at: Utc::now(),
    };
    let json = serde_json::to_string(&d).unwrap();
    let back: Domain = serde_json::from_str(&json).unwrap();
    assert_eq!(d, back);
}

#[test]
fn domain_dns_provider_roundtrip() {
    let d = Domain {
        domain: "*.example.com".into(),
        site_name: "customer-web".into(),
        enabled: true,
        auto_issue: true,
        dns_provider: Some("main-cf".into()),
        challenge_kind: None,
        created_at: Utc::now(),
    };
    let json = serde_json::to_string(&d).unwrap();
    let back: Domain = serde_json::from_str(&json).unwrap();
    assert_eq!(d, back);
    assert!(back.auto_issue);
    assert_eq!(back.dns_provider.as_deref(), Some("main-cf"));
}

#[test]
fn domain_challenge_kind_serde_kebab_case() {
    // Issue #55: the on-disk form is kebab-case, not PascalCase.
    // The serde rename_all = "kebab-case" attribute must produce
    // exactly the strings the form submits (http-01 / dns-01 /
    // dns-persist-01). Pinning the wire format here keeps the
    // admin form in sync with the Rust struct.
    for kind in [
        ChallengeKind::Http01,
        ChallengeKind::Dns01,
        ChallengeKind::DnsPersist01,
    ] {
        let json = serde_json::to_string(&kind).unwrap();
        let expected = format!("\"{}\"", kind.as_str());
        assert_eq!(json, expected, "kebab-case repr broke for {kind:?}");
    }
}

#[test]
fn domain_challenge_kind_roundtrip_each_variant() {
    // A Domain with each challenge_kind variant must round-trip
    // through serde JSON without losing the field. Catches
    // missing rename_all attributes and similar regressions.
    for kind in [
        None,
        Some(ChallengeKind::Http01),
        Some(ChallengeKind::Dns01),
        Some(ChallengeKind::DnsPersist01),
    ] {
        let d = Domain {
            domain: "example.com".into(),
            site_name: "x".into(),
            enabled: true,
            auto_issue: true,
            dns_provider: None,
            challenge_kind: kind,
            created_at: Utc::now(),
        };
        let json = serde_json::to_string(&d).unwrap();
        let back: Domain = serde_json::from_str(&json).unwrap();
        assert_eq!(d, back, "roundtrip broke for challenge_kind={kind:?}");
    }
}

#[test]
fn cert_status_roundtrip() {
    // Lowercase serde repr matches what V4's DEFAULT 'issued' stores.
    for status in CertStatus::all() {
        let s = status.as_str();
        // Display, as_str, and serde all agree.
        assert_eq!(s, format!("{status}").as_str());
        assert_eq!(s.parse::<CertStatus>().unwrap(), status);
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, format!("\"{s}\""));
        let back: CertStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(back, status);
    }
    assert!("nope".parse::<CertStatus>().is_err());
}

#[test]
fn cert_status_is_retryable() {
    assert!(CertStatus::Pending.is_retryable());
    assert!(CertStatus::Failed.is_retryable());
    assert!(CertStatus::Skipped.is_retryable());
    // Issued + Issuing don't get a retry button — issuing is already
    // running and issued is the success state.
    assert!(!CertStatus::Issued.is_retryable());
    assert!(!CertStatus::Issuing.is_retryable());
}

#[test]
fn cert_default_status_is_issued() {
    // Manual rows constructed without an explicit status (deserialized
    // from a pre-V4 JSON dump, e.g. CLI tooling) must remain visible.
    let json = r#"{
            "domain": "example.com",
            "cert_file": "/blob",
            "key_file": "/blob",
            "expires_at": null,
            "created_at": "2026-01-01T00:00:00Z"
        }"#;
    let c: Cert = serde_json::from_str(json).unwrap();
    assert_eq!(c.status, CertStatus::Issued);
    assert!(c.started_at.is_none());
    assert!(c.last_error.is_none());
}

#[test]
fn dns_provider_kind_parses() {
    let k: DnsProviderKind = "cloudflare".parse().unwrap();
    assert_eq!(k, DnsProviderKind::Cloudflare);
    let k: DnsProviderKind = "aliyun".parse().unwrap();
    assert_eq!(k, DnsProviderKind::Aliyun);
    let k: DnsProviderKind = "tencent".parse().unwrap();
    assert_eq!(k, DnsProviderKind::Tencent);
    assert!("nope".parse::<DnsProviderKind>().is_err());
}

// ── backend_host_port helper: round-trip cases ─────────────────
// These cover the bug we hit in issue #25 where the tunnel-mode
// branch was applying `split_host_path` to the full `scheme://...`
// URL, which split at the first `/` (right after the scheme) and
// returned `"http:"` / `"file:"` instead of the actual host / path.

fn site_with(backend: &str) -> Site {
    Site {
        name: "s".into(),
        backend: backend.into(),
        enabled: true,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    }
}

#[test]
fn host_port_direct_http() {
    assert_eq!(
        site_with("http://127.0.0.1:8080").backend_host_port(),
        "127.0.0.1:8080"
    );
}

#[test]
fn host_port_direct_https_with_path() {
    // Direct mode already worked; path is stripped for the form.
    assert_eq!(
        site_with("https://example.com/api/v1").backend_host_port(),
        "example.com"
    );
}

#[test]
fn host_port_direct_file() {
    // The leading slash is preserved so the value round-trips through
    // the form's host:port field without losing the path's root.
    assert_eq!(
        site_with("file:///var/www/static").backend_host_port(),
        "/var/www/static"
    );
}

#[test]
fn host_port_tunnel_http() {
    // The main fix: tunnel + http used to return "http:" — now correct.
    assert_eq!(
        site_with("office:http://192.168.1.100:8080").backend_host_port(),
        "192.168.1.100:8080"
    );
}

#[test]
fn host_port_tunnel_https_with_path() {
    // Path is stripped in tunnel mode too (matches JS round-trip).
    assert_eq!(
        site_with("home:https://10.0.0.5:443/api").backend_host_port(),
        "10.0.0.5:443"
    );
}

#[test]
fn host_port_tunnel_file() {
    // The other half of the fix: tunnel + file:// used to return "file:".
    // Leading slash preserved for round-trip through the form field.
    assert_eq!(
        site_with("office:file:///home/user/docs").backend_host_port(),
        "/home/user/docs"
    );
}

#[test]
fn host_port_tunnel_file_with_subpath() {
    assert_eq!(
        site_with("office:file:///var/www/static/index.html").backend_host_port(),
        "/var/www/static/index.html"
    );
}

#[test]
fn host_port_empty() {
    assert_eq!(site_with("").backend_host_port(), "");
}

#[test]
fn system_config_serde_roundtrip() {
    // Regression (fix-client-ip): SystemConfig + ProviderKey
    // must survive a JSON round-trip with the wire format used
    // by the admin GET/POST endpoints and the DB row mapper.
    let ts = Utc::now();
    for provider in [
        crate::provider::ProviderKey::Direct,
        crate::provider::ProviderKey::Cloudflare,
        crate::provider::ProviderKey::CustomLb,
    ] {
        let cfg = SystemConfig {
            provider,
            pgl_headers_enabled: true,
            client_ip_header: Some("X-Client-IP".into()),
            client_country_header: Some("X-Client-Country".into()),
            client_region_header: None,
            origin_guard_enabled: false,
            log_access_retention_days: 7,
            log_bot_retention_days: 30,
            log_referer_retention_days: 30,
            log_cleanup_interval_secs: 3600,
            revision: 1,
            synced_revision: 0,
            updated_at: ts,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let back: SystemConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cfg);
        // Wire form of the provider is lowercase (matches the
        // DB CHECK constraint).
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            v["provider"],
            serde_json::Value::String(provider.to_string())
        );
    }
}
