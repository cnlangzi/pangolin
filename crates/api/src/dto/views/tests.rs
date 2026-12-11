use super::*;

#[test]
fn a_dns_provider_view_never_carries_the_secret() {
    let provider = pangolin_core::types::DnsProvider {
        name: "cf".into(),
        kind: DnsProviderKind::Cloudflare,
        enabled: true,
        config: r#"{"api_token":"super-secret"}"#.into(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let view = DnsProviderView::of(&provider);
    assert!(view.has_api_token);
    let json = serde_json::to_string(&view).expect("json");
    assert!(!json.contains("super-secret"), "{json}");
}

#[test]
fn a_dns_provider_without_a_secret_reports_none() {
    let provider = pangolin_core::types::DnsProvider {
        name: "cf".into(),
        kind: DnsProviderKind::Cloudflare,
        enabled: false,
        config: "{}".into(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    assert!(!DnsProviderView::of(&provider).has_api_token);
}

#[test]
fn a_tun_view_never_carries_the_token() {
    let tun = pangolin_core::types::Tun {
        name: "office".into(),
        token: Some("the-token".into()),
        token_hash: Some("hash".into()),
        enabled: true,
        online: false,
        registered_at: None,
        last_seen_at: None,
        expires_at: None,
        last_error: None,
        last_error_kind: None,
        last_error_at: None,
        last_error_transport: None,
    };
    let view = TunView::of(&tun);
    assert!(view.has_token);
    let json = serde_json::to_string(&view).expect("json");
    assert!(!json.contains("the-token"), "{json}");
    assert!(!json.contains("hash"), "{json}");
}

/// The view carries the tun's last connection error, and still never
/// the token (issue #285, R14).
#[test]
fn tun_view_carries_the_last_error_and_never_the_token() {
    let at = Utc::now();
    let tun = pangolin_core::types::Tun {
        name: "office".into(),
        token: Some("the-token".into()),
        token_hash: Some("hash".into()),
        enabled: true,
        online: false,
        registered_at: None,
        last_seen_at: None,
        expires_at: None,
        last_error: Some(
            "the tunnel node presented a token that does not match the stored one".into(),
        ),
        last_error_kind: Some("token_mismatch".into()),
        last_error_at: Some(at),
        last_error_transport: Some("quic".into()),
    };
    let view = TunView::of(&tun);
    let json = serde_json::to_string(&view).expect("json");
    let value: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(
        value["last_error"],
        "the tunnel node presented a token that does not match the stored one"
    );
    assert_eq!(value["last_error_kind"], "token_mismatch");
    assert_eq!(value["last_error_at"], serde_json::json!(at));
    assert_eq!(value["last_error_transport"], "quic");
    assert!(!json.contains("the-token"), "{json}");
    assert!(!json.contains("hash"), "{json}");
}

/// A tun that never failed answers the four keys with `null` — they
/// are always there (issue #285, R14).
#[test]
fn a_tun_view_without_an_error_answers_null() {
    let tun = pangolin_core::types::Tun {
        name: "office".into(),
        token: None,
        token_hash: None,
        enabled: true,
        online: true,
        registered_at: None,
        last_seen_at: None,
        expires_at: None,
        last_error: None,
        last_error_kind: None,
        last_error_at: None,
        last_error_transport: None,
    };
    let value: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&TunView::of(&tun)).expect("json"))
            .expect("json");
    for key in [
        "last_error",
        "last_error_kind",
        "last_error_at",
        "last_error_transport",
    ] {
        assert!(value.get(key).is_some(), "{key} must be present: {value}");
        assert!(value[key].is_null(), "{key} must be null: {value}");
    }
}
