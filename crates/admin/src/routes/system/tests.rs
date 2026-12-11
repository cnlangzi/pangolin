use super::*;

/// The **replace** flavour: a field the body does not mention is
/// cleared or falls back to its default (issue #273, R1/R4).
#[test]
fn the_replace_parser_clears_the_omitted_fields() {
    let cfg = parse_system_config_form_replaced(b"provider=cloudflare").expect("the body parses");
    assert_eq!(cfg.provider, ProviderKey::Cloudflare);
    assert_eq!(cfg.client_ip_header, None);
    assert_eq!(cfg.client_country_header, None);
    assert_eq!(cfg.client_region_header, None);
    assert!(
        cfg.pgl_headers_enabled,
        "an omitted switch falls back to its documented default"
    );
    assert!(
        !cfg.origin_guard_enabled,
        "an omitted switch falls back to its documented default"
    );
}

/// The provider has no "unset" member, so a body without one is
/// refused (issue #273, R4).
#[test]
fn the_replace_parser_refuses_a_body_without_a_provider() {
    let err = parse_system_config_form_replaced(b"pgl_headers_enabled=true")
        .expect_err("the provider is required");
    assert!(err.contains("provider"), "{err}");
}

/// The origin guard may not be switched on for a provider that
/// publishes no source-IP ranges (issue #273, R6).
#[test]
fn the_replace_parser_refuses_the_guard_for_a_provider_without_ranges() {
    let err = parse_system_config_form_replaced(b"provider=direct&origin_guard_enabled=true")
        .expect_err("the guard would fail open");
    assert!(err.contains("origin guard"), "{err}");
}

/// The same body is accepted for a provider that publishes ranges.
#[test]
fn the_replace_parser_accepts_the_guard_for_a_provider_with_ranges() {
    let cfg = parse_system_config_form_replaced(b"provider=cloudflare&origin_guard_enabled=true")
        .expect("the body parses");
    assert!(cfg.origin_guard_enabled);
}
