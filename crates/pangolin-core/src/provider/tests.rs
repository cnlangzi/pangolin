use super::*;
use crate::client_ip::normalize_addr;
use std::net::SocketAddr;

fn cf_ranges() -> CidrSet {
    let mut set = CidrSet::new();
    set.insert("203.0.113.0/24").unwrap();
    set
}

#[test]
fn the_cloudflare_spec_carries_its_headers_and_range_urls() {
    let s = spec(ProviderKey::Cloudflare);
    assert_eq!(s.key, ProviderKey::Cloudflare);
    assert_eq!(s.headers.client_ip, Some("CF-Connecting-IP"));
    assert_eq!(s.headers.client_ipv6, Some("CF-Connecting-IPv6"));
    assert_eq!(s.headers.country, Some("CF-IPCountry"));
    assert_eq!(s.headers.region, Some("CF-Region-Code"));
    assert_eq!(s.headers.region_fallback, Some("CF-Region"));
    assert!(s.headers.pseudo_ipv4);
    let ranges = s.ranges.expect("cloudflare publishes ranges");
    assert_eq!(ranges.parser, RangeParser::TextLines);
    let urls: Vec<&str> = ranges.urls.iter().map(|u| u.url).collect();
    assert_eq!(
        urls,
        vec![
            "https://www.cloudflare.com/ips-v4",
            "https://www.cloudflare.com/ips-v6"
        ]
    );
}

#[test]
fn the_direct_spec_carries_no_headers_and_no_range_source() {
    let s = spec(ProviderKey::Direct);
    assert_eq!(s.headers.client_ip, None);
    assert_eq!(s.headers.client_ipv6, None);
    assert_eq!(s.headers.country, None);
    assert_eq!(s.headers.region, None);
    assert!(!s.headers.pseudo_ipv4);
    assert!(s.ranges.is_none());
}

#[test]
fn the_custom_lb_spec_carries_no_fixed_headers_and_no_range_source() {
    let s = spec(ProviderKey::CustomLb);
    assert_eq!(s.headers.client_ip, None);
    assert_eq!(s.headers.country, None);
    assert_eq!(s.headers.region, None);
    assert!(!s.headers.pseudo_ipv4);
    assert!(s.ranges.is_none());
}

#[test]
fn the_registry_holds_exactly_three_providers() {
    assert_eq!(ProviderKey::all().len(), 3);
    for key in ProviderKey::all() {
        assert_eq!(spec(*key).key, *key);
        assert!(!spec(*key).label.is_empty());
    }
}

#[test]
fn the_wire_values_are_unchanged() {
    assert_eq!(ProviderKey::Direct.to_string(), "direct");
    assert_eq!(ProviderKey::Cloudflare.to_string(), "cloudflare");
    assert_eq!(ProviderKey::CustomLb.to_string(), "custom_lb");
    assert_eq!(
        "custom_lb".parse::<ProviderKey>().unwrap(),
        ProviderKey::CustomLb
    );
    assert!("bogus".parse::<ProviderKey>().is_err());
}

#[test]
fn a_site_without_an_override_inherits_the_global_provider() {
    let global = GlobalProviderConfig {
        provider: ProviderKey::Cloudflare,
        client_ip_header: None,
        country_header: None,
        region_header: None,
        origin_guard_enabled: false,
    };
    let cfg = global.resolve(&SiteProviderOverride::default());
    assert_eq!(cfg.provider, ProviderKey::Cloudflare);
}

#[test]
fn a_site_with_an_override_wins_over_the_global_provider() {
    let global = GlobalProviderConfig {
        provider: ProviderKey::Cloudflare,
        client_ip_header: None,
        country_header: None,
        region_header: None,
        origin_guard_enabled: false,
    };
    let over = SiteProviderOverride {
        provider: Some(ProviderKey::Direct),
        ..Default::default()
    };
    assert_eq!(global.resolve(&over).provider, ProviderKey::Direct);
}

#[test]
fn an_unset_site_header_name_falls_back_to_the_global_one() {
    let global = GlobalProviderConfig {
        provider: ProviderKey::CustomLb,
        client_ip_header: Some("X-Global-IP".into()),
        country_header: Some("X-Global-Country".into()),
        region_header: None,
        origin_guard_enabled: false,
    };
    let over = SiteProviderOverride {
        provider: Some(ProviderKey::CustomLb),
        client_ip_header: Some("X-Site-IP".into()),
        ..Default::default()
    };
    let cfg = global.resolve(&over);
    assert_eq!(cfg.client_ip_header.as_deref(), Some("X-Site-IP"));
    assert_eq!(cfg.country_header.as_deref(), Some("X-Global-Country"));
    assert_eq!(cfg.region_header, None);
}

#[test]
fn the_guard_switch_inherits_as_a_tri_state() {
    let global = GlobalProviderConfig {
        provider: ProviderKey::Direct,
        client_ip_header: None,
        country_header: None,
        region_header: None,
        origin_guard_enabled: true,
    };
    // Inherit → the global value.
    assert!(
        global
            .resolve(&SiteProviderOverride::default())
            .origin_guard_enabled
    );
    // Explicitly off → off, even though the global default is on.
    let over = SiteProviderOverride {
        origin_guard_enabled: Some(false),
        ..Default::default()
    };
    assert!(!global.resolve(&over).origin_guard_enabled);
    // Explicitly on → on, even though the global default is off.
    let global = GlobalProviderConfig {
        origin_guard_enabled: false,
        ..global
    };
    let over = SiteProviderOverride {
        origin_guard_enabled: Some(true),
        ..Default::default()
    };
    assert!(global.resolve(&over).origin_guard_enabled);
}

#[test]
fn a_custom_lb_site_with_no_header_names_has_no_visitor_ip() {
    // R3: a site that selects `custom_lb` and sets no header
    // names, in a deployment whose global names are unset too,
    // has **no** authoritative visitor IP — the access log falls
    // back to the TCP peer.
    let global = GlobalProviderConfig {
        provider: ProviderKey::CustomLb,
        client_ip_header: None,
        country_header: None,
        region_header: None,
        origin_guard_enabled: false,
    };
    let over = SiteProviderOverride {
        provider: Some(ProviderKey::CustomLb),
        ..Default::default()
    };
    let cfg = global.resolve(&over);
    assert_eq!(cfg.client_ip_header, None);

    let peer: SocketAddr = "1.2.3.4:5555".parse().unwrap();
    let authoritative =
        crate::client_ip::resolve_authoritative(&cfg, Some(peer), |_| Some("9.9.9.9"));
    assert_eq!(authoritative, None, "there is no authoritative visitor IP");

    // The access log falls back to the peer.
    assert_eq!(
        crate::client_ip::log_value(authoritative, Some(peer)),
        "1.2.3.4"
    );
}

#[test]
fn the_guard_accepts_a_peer_inside_the_allowlist() {
    let mut cfg = SiteProviderConfig {
        provider: ProviderKey::Cloudflare,
        origin_guard_enabled: true,
        ..Default::default()
    };
    cfg.manual_ranges.insert("198.51.100.0/24").unwrap();
    let ranges = cf_ranges();
    assert!(cfg.allows_peer(Some("203.0.113.7".parse().unwrap()), &ranges));
    assert!(cfg.allows_peer(Some("198.51.100.9".parse().unwrap()), &ranges));
    assert!(!cfg.allows_peer(Some("192.0.2.7".parse().unwrap()), &ranges));
}

#[test]
fn the_guard_ignores_the_resolved_visitor_ip() {
    // The guard only ever sees the peer — a forged header cannot
    // widen the allowlist.
    let mut cfg = SiteProviderConfig {
        provider: ProviderKey::Cloudflare,
        origin_guard_enabled: true,
        ..Default::default()
    };
    cfg.manual_ranges.insert("198.51.100.0/24").unwrap();
    let ranges = cf_ranges();
    let peer: IpAddr = "192.0.2.7".parse().unwrap();
    assert!(!cfg.allows_peer(Some(peer), &ranges));
}

#[test]
fn an_empty_allowlist_fails_open() {
    let cfg = SiteProviderConfig {
        provider: ProviderKey::CustomLb,
        origin_guard_enabled: true,
        ..Default::default()
    };
    // No provider ranges and no manual ranges: nothing to compare
    // against, so the request is not rejected.
    assert!(cfg.allows_peer(Some("192.0.2.7".parse().unwrap()), &CidrSet::new()));
}

#[test]
fn a_site_without_manual_ranges_accepts_only_the_provider_ranges() {
    let cfg = SiteProviderConfig {
        provider: ProviderKey::Cloudflare,
        origin_guard_enabled: true,
        ..Default::default()
    };
    let ranges = cf_ranges();
    assert!(cfg.allows_peer(Some("203.0.113.7".parse().unwrap()), &ranges));
    assert!(!cfg.allows_peer(Some("198.51.100.9".parse().unwrap()), &ranges));
}

#[test]
fn a_direct_site_in_a_cloudflare_deployment_resolves_the_peer() {
    // R2: the visitor IP is resolved with the **effective
    // provider of the site being served**, not with the global
    // mode. A `direct` site inside a Cloudflare deployment must
    // therefore report the peer — and must ignore the
    // `CF-Connecting-IP` header a client could forge.
    let global = GlobalProviderConfig {
        provider: ProviderKey::Cloudflare,
        ..Default::default()
    };
    let over = SiteProviderOverride {
        provider: Some(ProviderKey::Direct),
        ..Default::default()
    };
    let cfg = global.resolve(&over);
    let peer: SocketAddr = "1.2.3.4:5555".parse().unwrap();
    let ip = crate::client_ip::resolve_authoritative(&cfg, Some(peer), |name| {
        if name == "CF-Connecting-IP" {
            Some("203.0.113.7")
        } else {
            None
        }
    });
    assert_eq!(ip, Some("1.2.3.4".parse().unwrap()));
}

#[test]
fn a_cloudflare_site_in_a_direct_deployment_reads_the_header() {
    // R2, the other way round: a `cloudflare` site inside a
    // `direct` deployment reads the Cloudflare header, because
    // the site's own provider wins over the global default.
    let global = GlobalProviderConfig {
        provider: ProviderKey::Direct,
        ..Default::default()
    };
    let over = SiteProviderOverride {
        provider: Some(ProviderKey::Cloudflare),
        ..Default::default()
    };
    let cfg = global.resolve(&over);
    let peer: SocketAddr = "1.2.3.4:5555".parse().unwrap();
    let ip = crate::client_ip::resolve_authoritative(&cfg, Some(peer), |name| {
        if name == "CF-Connecting-IP" {
            Some("203.0.113.7")
        } else {
            None
        }
    });
    assert_eq!(ip, Some("203.0.113.7".parse().unwrap()));
}

#[test]
fn a_text_list_of_ranges_is_parsed() {
    let set = parse_ranges(
        RangeParser::TextLines,
        "173.245.48.0/20\n103.21.244.0/22\n\n2400:cb00::/32\n",
    )
    .expect("parse");
    assert_eq!(set.len(), 3);
    assert!(set.contains("173.245.48.5".parse().unwrap()));
    assert!(set.contains("2400:cb00::1".parse().unwrap()));
}

#[test]
fn a_malformed_line_fails_the_whole_parse() {
    // A truncated body must not silently shrink the allowlist.
    let err = parse_ranges(RangeParser::TextLines, "173.245.48.0/20\nnot-an-ip\n")
        .expect_err("must fail");
    assert!(err.contains("not-an-ip"), "{err}");
    assert!(err.contains("line 2"), "{err}");
}

#[test]
fn the_rejection_counter_logs_the_first_and_every_thousandth() {
    let counter = GuardRejectionCounter::new();
    // The first rejection is logged…
    assert!(counter.record(ProviderKey::Cloudflare));
    // …the next 998 are not (the count reaches 999)…
    for _ in 0..998 {
        assert!(!counter.record(ProviderKey::Cloudflare));
    }
    // …and the 1000th is.
    assert!(counter.record(ProviderKey::Cloudflare));
    assert_eq!(counter.get(ProviderKey::Cloudflare), 1000);
    // The counters are per provider.
    assert_eq!(counter.get(ProviderKey::Direct), 0);
    assert!(counter.record(ProviderKey::Direct));
}

#[test]
fn two_thousand_rejections_produce_at_most_three_log_lines() {
    // Mirrors the rate limiter's own log-rate contract: the first
    // rejection, then every 1000th.
    let counter = GuardRejectionCounter::new();
    let logged = (0..2000)
        .filter(|_| counter.record(ProviderKey::Cloudflare))
        .count();
    assert!(logged <= 3, "{logged} log lines");
    assert_eq!(counter.get(ProviderKey::Cloudflare), 2000);
}

#[test]
fn a_normalized_peer_is_used_for_the_comparison() {
    let mut cfg = SiteProviderConfig {
        provider: ProviderKey::CustomLb,
        origin_guard_enabled: true,
        ..Default::default()
    };
    cfg.manual_ranges.insert("203.0.113.0/24").unwrap();
    // An IPv4-mapped IPv6 peer is the same address as its IPv4
    // form.
    let peer = normalize_addr("::ffff:203.0.113.7".parse().unwrap());
    assert!(cfg.allows_peer(Some(peer), &CidrSet::new()));
}

/// A provider without published ranges is answered with one shared
/// empty set, not with a set allocated per request (issue #331, R2).
///
/// The guard reads the provider's ranges on every request it guards,
/// and `direct` / `custom_lb` — and a `cloudflare` deployment whose
/// list was never fetched — have none at all.
#[test]
fn missing_provider_ranges_returns_shared_empty_set() {
    let map: ProviderRanges = HashMap::new();

    let first = ranges_for(&map, ProviderKey::Direct);
    let second = ranges_for(&map, ProviderKey::CustomLb);
    assert!(
        std::ptr::eq(first, second),
        "two misses must be answered with the same instance"
    );
    assert!(
        std::ptr::eq(first, &*EMPTY_RANGES),
        "a miss must be answered with the shared static empty set"
    );
    assert!(first.is_empty(), "the shared set is empty");

    // A provider that does have ranges still answers with its own set.
    let mut map: ProviderRanges = HashMap::new();
    map.insert(ProviderKey::Cloudflare, Arc::new(cf_ranges()));
    let hit = ranges_for(&map, ProviderKey::Cloudflare);
    assert!(
        !std::ptr::eq(hit, &*EMPTY_RANGES),
        "a hit must answer with the published set"
    );
    assert!(hit.contains("203.0.113.7".parse().unwrap()));
    assert!(
        std::ptr::eq(ranges_for(&map, ProviderKey::Direct), &*EMPTY_RANGES),
        "the other providers still miss"
    );
}

/// The guard's rejection counters are an array of atomics, one slot
/// per provider — so the registry and the array must agree on how
/// many providers there are.
///
/// The count is a constant of its own (`ProviderKey::COUNT`), and a
/// provider that was added to the registry without it would index
/// past the end of the array. The `index()` match is exhaustive, so
/// the compiler catches a new variant; the **count** is what it cannot
/// catch, and this test is what catches it (issue #338).
#[test]
fn the_guard_counter_array_covers_every_provider() {
    assert_eq!(
        ProviderKey::all().len(),
        ProviderKey::COUNT,
        "the registry and the counter array disagree on the number of providers"
    );
    for provider in ProviderKey::all() {
        assert!(
            provider.index() < ProviderKey::COUNT,
            "{provider:?} indexes past the counter array"
        );
    }
}
