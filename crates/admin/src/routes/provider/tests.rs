use super::*;

fn form(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn a_form_without_any_provider_field_is_ignored() {
    // An API client that predates the feature must keep working:
    // no field → the site's configuration is left alone.
    let params = form(&[("name", "site")]);
    let parsed = parse_site_provider(&params, Lang::En);
    assert!(!parsed.present);
    assert!(parsed.error.is_none());
    assert!(parsed.over.is_none());
}

#[test]
fn the_provider_select_is_parsed() {
    let params = form(&[("provider", "cloudflare")]);
    let parsed = parse_site_provider(&params, Lang::En);
    assert!(parsed.present);
    assert!(parsed.error.is_none());
    let over = parsed.over.expect("an override");
    assert_eq!(over.provider, Some(ProviderKey::Cloudflare));
    assert_eq!(over.origin_guard_enabled, None);
}

#[test]
fn an_empty_provider_means_inherit() {
    let params = form(&[("provider", "")]);
    let parsed = parse_site_provider(&params, Lang::En);
    assert!(parsed.error.is_none());
    // Nothing is overridden → no row is written.
    assert!(parsed.over.is_none());
}

#[test]
fn an_unknown_provider_is_reported_with_the_registry_list() {
    let params = form(&[("provider", "bogus")]);
    let parsed = parse_site_provider(&params, Lang::En);
    let err = parsed.error.expect("an error");
    assert!(err.contains("bogus"), "{err}");
    assert!(err.contains("direct"), "{err}");
    assert!(err.contains("cloudflare"), "{err}");
}

/// A provider of the registry is accepted — the list the error
/// message carries grew with the registry.
#[test]
fn every_registry_provider_is_accepted() {
    for key in ProviderKey::all() {
        let params = form(&[("provider", key.as_str())]);
        let parsed = parse_site_provider(&params, Lang::En);
        assert!(parsed.error.is_none(), "{key}: {:?}", parsed.error);
        assert_eq!(parsed.over.and_then(|o| o.provider), Some(*key));
    }
}

#[test]
fn the_guard_tri_state_is_parsed() {
    for (raw, expected) in [
        ("inherit", None),
        ("", None),
        ("off", Some(false)),
        ("on", Some(true)),
    ] {
        let params = form(&[("origin_guard", raw)]);
        let parsed = parse_site_provider(&params, Lang::En);
        assert!(parsed.error.is_none(), "{:?}", parsed.error);
        assert_eq!(
            parsed.over.and_then(|o| o.origin_guard_enabled),
            expected,
            "origin_guard={raw:?}"
        );
    }
}

#[test]
fn the_manual_ranges_are_normalised_and_a_malformed_one_is_reported() {
    let params = form(&[("origin_allow", "203.0.113.0/24\n\n10.0.0.1\n")]);
    let parsed = parse_site_provider(&params, Lang::En);
    assert!(parsed.error.is_none(), "{:?}", parsed.error);
    assert_eq!(
        parsed.manual_ranges,
        vec!["203.0.113.0/24".to_string(), "10.0.0.1".to_string()]
    );

    let params = form(&[("origin_allow", "not-a-cidr")]);
    let parsed = parse_site_provider(&params, Lang::En);
    let err = parsed.error.expect("an error");
    assert!(err.contains("not-a-cidr"), "{err}");
}

#[test]
fn the_guard_needs_an_allowlist() {
    // A provider that publishes no range list and a site with no
    // manual ranges → the guard would have nothing to work with.
    assert!(guard_can_be_enabled(ProviderKey::CustomLb, &[]).is_err());
    assert!(guard_can_be_enabled(ProviderKey::CustomLb, &["203.0.113.0/24".to_string()]).is_ok());
    // A provider that publishes ranges is always allowed.
    assert!(guard_can_be_enabled(ProviderKey::Cloudflare, &[]).is_ok());
}

/// A provider of the registry that publishes no range list needs the
/// site's manual ranges — the same rule as `custom_lb`.
#[test]
fn a_provider_without_published_ranges_needs_manual_ranges() {
    for key in [
        ProviderKey::Aliyun,
        ProviderKey::AliyunEsa,
        ProviderKey::TencentCdn,
        ProviderKey::EdgeOne,
    ] {
        assert!(
            guard_can_be_enabled(key, &[]).is_err(),
            "{key} may not be guarded without an allowlist"
        );
        assert!(
            guard_can_be_enabled(key, &["203.0.113.0/24".to_string()]).is_ok(),
            "{key} may be guarded with manual ranges"
        );
    }
}

/// A default route matches every address: it is not a range, and the
/// guard's allowlist must never hold one.
#[test]
fn a_default_route_is_refused_as_a_manual_range() {
    let params = form(&[("origin_allow", "0.0.0.0/24")]);
    let parsed = parse_site_provider(&params, Lang::En);
    assert!(parsed.error.is_none(), "{:?}", parsed.error);
    assert_eq!(parsed.manual_ranges, vec!["0.0.0.0/24".to_string()]);

    for value in ["0.0.0.0/0", "::/0"] {
        let params = form(&[("origin_allow", value)]);
        let parsed = parse_site_provider(&params, Lang::En);
        let err = parsed.error.expect("the default route must be refused");
        assert!(err.contains(value), "{err}");
        assert!(
            parsed.manual_ranges.is_empty(),
            "the default route must not be stored: {:?}",
            parsed.manual_ranges
        );
    }
}
