use super::*;

#[test]
fn a_rate_limit_object_replaces_the_whole_policy() {
    let dto = RateLimitDto {
        enabled: Some(true),
        req_limit: Some(10),
        ..Default::default()
    };
    let p = dto.to_params();
    // Every knob is written, so the parser sees a complete policy.
    assert_eq!(p.get("rate_limit_enabled").map(String::as_str), Some("1"));
    assert_eq!(
        p.get("rate_limit_req_limit").map(String::as_str),
        Some("10")
    );
    assert_eq!(
        p.get("rate_limit_req_window_secs").map(String::as_str),
        Some("60")
    );
    assert!(p.contains_key("custom_403_body"));
}

#[test]
fn a_site_without_a_rate_limit_carries_no_rate_limit_field() {
    let dto = SiteDto {
        name: Some("a".into()),
        backend: Some("http://127.0.0.1:1".into()),
        ..Default::default()
    };
    let p = dto.to_params();
    assert!(!p.contains_key("rate_limit_enabled"));
    assert!(!p.contains_key("rate_limit_bots_applied"));
}

#[test]
fn an_empty_bot_list_is_still_a_list() {
    let dto = SiteDto {
        rate_limit_bots: Some(vec![]),
        ..Default::default()
    };
    let p = dto.to_params();
    assert_eq!(
        p.get("rate_limit_bots_applied").map(String::as_str),
        Some("1")
    );
}

#[test]
fn the_origin_allow_list_becomes_one_range_per_line() {
    let dto = SiteProviderDto {
        origin_allow: Some(vec!["1.2.3.0/24".into(), "5.6.7.8".into()]),
        ..Default::default()
    };
    let mut p = Params::new();
    dto.write_params(&mut p);
    assert_eq!(
        p.get("origin_allow").map(String::as_str),
        Some("1.2.3.0/24\n5.6.7.8")
    );
}

#[test]
fn the_form_encoding_round_trips() {
    let mut p = Params::new();
    p.insert("note".into(), "a+b c&d=e".into());
    let encoded = encode_form(&p);
    assert!(!encoded.contains('+'), "{encoded}");
    let parsed = admin::routes::helpers::parse_form(encoded.as_bytes());
    assert_eq!(parsed.get("note").map(String::as_str), Some("a+b c&d=e"));
}

#[test]
fn a_null_credential_clears_and_a_string_replaces() {
    let dto = BadbotsConfigDto {
        abuseipdb_api_key: Some(Credential::Clear),
        crowdsec_api_key: Some(Credential::Set("k".into())),
        ..Default::default()
    };
    let p = dto.to_params();
    assert_eq!(
        p.get("badbots_abuseipdb_clear").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        p.get("badbots_crowdsec_api_key").map(String::as_str),
        Some("k")
    );
}

#[test]
fn an_absent_credential_is_left_out_entirely() {
    let dto = BadbotsConfigDto::default();
    let p = dto.to_params();
    assert!(!p.contains_key("badbots_abuseipdb_api_key"));
    assert!(!p.contains_key("badbots_abuseipdb_clear"));
}

#[test]
fn an_explicit_null_clears_the_credential() {
    // serde's `Option` turns an explicit `null` into `None`, so a
    // naive deserializer would read "clear it" as "the field is
    // absent" — and the stored key would survive.
    let dto: BadbotsConfigDto =
        serde_json::from_str(r#"{"abuseipdb_api_key": null}"#).expect("the body parses");
    assert_eq!(dto.abuseipdb_api_key, Some(Credential::Clear));
    let p = dto.to_params();
    assert_eq!(
        p.get("badbots_abuseipdb_clear").map(String::as_str),
        Some("1")
    );
    assert!(!p.contains_key("badbots_abuseipdb_api_key"));
}

#[test]
fn an_omitted_credential_stays_omitted() {
    let dto: BadbotsConfigDto =
        serde_json::from_str(r#"{"enabled": true}"#).expect("the body parses");
    assert_eq!(dto.abuseipdb_api_key, None);
    let p = dto.to_params();
    assert!(!p.contains_key("badbots_abuseipdb_clear"));
}

#[test]
fn the_system_config_body_does_not_fill_the_gaps_from_the_stored_row() {
    // The write semantics are **replace** (issue #273): a field
    // the body does not mention is left out of the parameter map,
    // so the parser falls back to its default instead of the
    // stored value.
    let dto: SystemConfigDto =
        serde_json::from_str(r#"{"provider": "cloudflare"}"#).expect("the body parses");
    let p = dto.to_params();
    assert_eq!(p.get("provider").map(String::as_str), Some("cloudflare"));
    assert!(!p.contains_key("client_ip_header"));
    assert!(!p.contains_key("client_country_header"));
    assert!(!p.contains_key("client_region_header"));
    assert!(!p.contains_key("pgl_headers_enabled"));
    assert!(!p.contains_key("origin_guard_enabled"));
    // The four log-retention fields are left out too (issue #406):
    // the parser falls back to the documented defaults.
    assert!(!p.contains_key("log_access_retention_days"));
    assert!(!p.contains_key("log_bot_retention_days"));
    assert!(!p.contains_key("log_referer_retention_days"));
    assert!(!p.contains_key("log_cleanup_interval_secs"));
}

/// The four log-retention fields reach the parser under the column
/// names (issue #406, R9).
#[test]
fn the_log_retention_fields_reach_the_parser() {
    let dto: SystemConfigDto = serde_json::from_str(
        r#"{
            "provider": "direct",
            "log_access_retention_days": 14,
            "log_bot_retention_days": 21,
            "log_referer_retention_days": 60,
            "log_cleanup_interval_secs": 120
        }"#,
    )
    .expect("the body parses");

    let p = dto.to_params();
    assert_eq!(
        p.get("log_access_retention_days").map(String::as_str),
        Some("14")
    );
    assert_eq!(
        p.get("log_bot_retention_days").map(String::as_str),
        Some("21")
    );
    assert_eq!(
        p.get("log_referer_retention_days").map(String::as_str),
        Some("60")
    );
    assert_eq!(
        p.get("log_cleanup_interval_secs").map(String::as_str),
        Some("120")
    );
}

#[test]
fn an_explicit_null_header_is_cleared() {
    // `null` and "absent" both mean "not configured" under the
    // replace semantics — the header is cleared either way.
    let dto: SystemConfigDto =
        serde_json::from_str(r#"{"provider": "cloudflare", "client_ip_header": null}"#)
            .expect("the body parses");
    let p = dto.to_params();
    assert!(!p.contains_key("client_ip_header"));
}

#[test]
fn an_impossible_expiry_is_refused() {
    // The date parses, the hour does not: the admin's parser would
    // drop the value and the tunnel's expiry would be wiped
    // without a word.
    let dto = TunDto {
        expires_at: Some("2026-06-01T99:99".into()),
        ..Default::default()
    };
    let err = dto.to_params().expect_err("the expiry is refused");
    assert_eq!(err.code, "expires_at_invalid");
}

#[test]
fn a_readable_expiry_is_accepted() {
    let dto = TunDto {
        expires_at: Some("2026-06-01T12:30".into()),
        ..Default::default()
    };
    let params = dto.to_params().expect("the expiry is accepted");
    assert_eq!(
        params.get("expires_at").map(String::as_str),
        Some("2026-06-01T12:30")
    );

    // The RFC-3339 spelling is brought into the admin's own.
    let dto = TunDto {
        expires_at: Some("2026-06-01T12:30:00Z".into()),
        ..Default::default()
    };
    let params = dto.to_params().expect("the expiry is accepted");
    assert_eq!(
        params.get("expires_at").map(String::as_str),
        Some("2026-06-01T12:30")
    );
}

#[test]
fn a_credential_that_is_neither_a_string_nor_null_is_refused() {
    let err = serde_json::from_str::<BadbotsConfigDto>(r#"{"abuseipdb_api_key": 7}"#)
        .expect_err("a number is not a credential");
    assert!(
        err.to_string().contains("expected a string or null"),
        "{err}"
    );
}
