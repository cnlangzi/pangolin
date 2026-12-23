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
fn the_registry_holds_exactly_thirteen_providers() {
    assert_eq!(ProviderKey::all().len(), 13);
    for key in ProviderKey::all() {
        assert_eq!(spec(*key).key, *key);
        assert!(!spec(*key).label.is_empty());
        assert!(!spec(*key).description.is_empty());
    }
}

/// The registry's order is the display order — and the index of a
/// provider is its slot in the guard's rejection counters, so the
/// two have to agree.
#[test]
fn the_index_of_a_provider_is_its_place_in_the_display_order() {
    for (position, key) in ProviderKey::all().iter().enumerate() {
        assert_eq!(key.index(), position, "{key} is not in its place");
    }
}

/// Every provider but `direct` and `custom_lb` names the header its
/// visitor's address comes in, and says what shape that value has.
#[test]
fn every_cdn_provider_names_its_visitor_ip_header() {
    for key in ProviderKey::all() {
        let headers = spec(*key).headers;
        match key {
            ProviderKey::Direct | ProviderKey::CustomLb => {
                assert_eq!(headers.client_ip, None, "{key} names a header");
            }
            _ => {
                assert!(headers.client_ip.is_some(), "{key} names no header");
                assert!(
                    !headers.client_ip.unwrap().is_empty(),
                    "{key} names an empty header"
                );
            }
        }
    }
}

/// The Fastly entry: the header, the geo headers and the one JSON
/// range list.
#[test]
fn the_fastly_spec_carries_its_headers_and_range_urls() {
    let s = spec(ProviderKey::Fastly);
    assert_eq!(s.headers.client_ip, Some("Fastly-Client-IP"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::Single);
    assert_eq!(s.headers.country, Some("Fastly-Geo-Country"));
    assert_eq!(s.headers.region, Some("Fastly-Geo-Region"));
    let ranges = s.ranges.expect("fastly publishes ranges");
    let urls: Vec<&str> = ranges.urls.iter().map(|u| u.url).collect();
    assert_eq!(urls, vec!["https://api.fastly.com/public-ip-list"]);
    assert!(matches!(ranges.parser, RangeParser::Json { .. }));
}

/// The CloudFront entry: the visitor's address is the **last** entry
/// of the chain, because CloudFront appends it.
#[test]
fn the_cloudfront_spec_carries_its_headers_and_range_urls() {
    let s = spec(ProviderKey::CloudFront);
    assert_eq!(s.headers.client_ip, Some("X-Forwarded-For"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::ChainLast);
    assert_eq!(s.headers.country, Some("CloudFront-Viewer-Country"));
    assert_eq!(s.headers.region, Some("CloudFront-Viewer-Country-Region"));
    let ranges = s.ranges.expect("cloudfront publishes ranges");
    let urls: Vec<&str> = ranges.urls.iter().map(|u| u.url).collect();
    assert_eq!(urls, vec!["https://ip-ranges.amazonaws.com/ip-ranges.json"]);
    assert!(matches!(ranges.parser, RangeParser::Json { .. }));
}

/// The Bunny entry: the header, the geo headers and the two plain
/// text lists.
#[test]
fn the_bunny_spec_carries_its_headers_and_range_urls() {
    let s = spec(ProviderKey::Bunny);
    assert_eq!(s.headers.client_ip, Some("X-Real-IP"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::Single);
    assert_eq!(s.headers.country, Some("CDN-RequestCountryCode"));
    assert_eq!(s.headers.region, Some("CDN-RequestStateCode"));
    let ranges = s.ranges.expect("bunny publishes ranges");
    let urls: Vec<&str> = ranges.urls.iter().map(|u| u.url).collect();
    assert_eq!(
        urls,
        vec![
            "https://api.bunny.net/system/edgeserverlist/plain",
            "https://api.bunny.net/system/edgeserverlist/ipv6/plain",
        ]
    );
    assert_eq!(ranges.parser, RangeParser::TextLines);
}

/// The Akamai entry: the header, and the two plain text lists.
#[test]
fn the_akamai_spec_carries_its_headers_and_range_urls() {
    let s = spec(ProviderKey::Akamai);
    assert_eq!(s.headers.client_ip, Some("True-Client-IP"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::Single);
    let ranges = s.ranges.expect("akamai publishes ranges");
    let urls: Vec<&str> = ranges.urls.iter().map(|u| u.url).collect();
    assert_eq!(
        urls,
        vec![
            "https://techdocs.akamai.com/property-manager/pdfs/akamai_ipv4_CIDRs.txt",
            "https://techdocs.akamai.com/property-manager/pdfs/akamai_ipv6_CIDRs.txt",
        ]
    );
    assert_eq!(ranges.parser, RangeParser::TextLines);
}

/// The Azure Front Door entry: the socket-IP header and the two
/// clouds' lists.
#[test]
fn the_azure_front_door_spec_carries_its_headers_and_range_urls() {
    let s = spec(ProviderKey::AzureFrontDoor);
    assert_eq!(s.headers.client_ip, Some("X-Azure-SocketIP"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::Single);
    let ranges = s.ranges.expect("azure front door publishes ranges");
    let urls: Vec<&str> = ranges.urls.iter().map(|u| u.url).collect();
    assert_eq!(
        urls,
        vec![
            "https://azservicetags.azurewebsites.net/api/servicetag/AzureFrontDoor.Backend?cloudId=Public",
            "https://azservicetags.azurewebsites.net/api/servicetag/AzureFrontDoor.Backend?cloudId=China",
        ]
    );
    assert!(matches!(ranges.parser, RangeParser::Json { .. }));
}

/// The CDN77 entry: the header, the country header and the one JSON
/// list.
#[test]
fn the_cdn77_spec_carries_its_headers_and_range_urls() {
    let s = spec(ProviderKey::Cdn77);
    assert_eq!(s.headers.client_ip, Some("X-Real-IP"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::Single);
    assert_eq!(s.headers.country, Some("X-Client-Geo-Country"));
    let ranges = s.ranges.expect("cdn77 publishes ranges");
    let urls: Vec<&str> = ranges.urls.iter().map(|u| u.url).collect();
    assert_eq!(
        urls,
        vec!["https://prefixlists.tools.cdn77.com/public_lmax_prefixes.json"]
    );
    assert!(matches!(ranges.parser, RangeParser::Json { .. }));
}

/// The Aliyun CDN entry: the header, and no range list.
#[test]
fn the_aliyun_spec_carries_its_headers_and_no_range_urls() {
    let s = spec(ProviderKey::Aliyun);
    assert_eq!(s.headers.client_ip, Some("Ali-Cdn-Real-Ip"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::Single);
    assert!(s.ranges.is_none());
}

/// The Aliyun ESA entry: the header, the country header, and no range
/// list.
#[test]
fn the_aliyun_esa_spec_carries_its_headers_and_no_range_urls() {
    let s = spec(ProviderKey::AliyunEsa);
    assert_eq!(s.headers.client_ip, Some("ali-real-client-ip"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::Single);
    assert_eq!(s.headers.country, Some("ali-ip-country"));
    assert!(s.ranges.is_none());
}

/// The Tencent CDN entry: the chain's last entry, and no range list.
#[test]
fn the_tencent_cdn_spec_carries_its_headers_and_no_range_urls() {
    let s = spec(ProviderKey::TencentCdn);
    assert_eq!(s.headers.client_ip, Some("X-Forwarded-For"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::ChainLast);
    assert!(s.ranges.is_none());
}

/// The EdgeOne entry: the header, and no range list.
#[test]
fn the_edgeone_spec_carries_its_headers_and_no_range_urls() {
    let s = spec(ProviderKey::EdgeOne);
    assert_eq!(s.headers.client_ip, Some("EO-Connecting-IP"));
    assert_eq!(s.headers.client_ip_shape, ClientIpShape::Single);
    assert!(s.ranges.is_none());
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

/// Every provider's wire value round-trips, and the three values
/// that predate the registry's growth keep the spelling they had.
#[test]
fn every_wire_value_round_trips() {
    for key in ProviderKey::all() {
        let wire = key.as_str();
        assert_eq!(
            wire.parse::<ProviderKey>().unwrap(),
            *key,
            "{wire} does not parse back to its key"
        );
    }
    // The multi-word keys spell their words out — the registry's
    // `lowercase` serde rename alone would not.
    assert_eq!(
        "azure_front_door".parse::<ProviderKey>().unwrap(),
        ProviderKey::AzureFrontDoor
    );
    assert_eq!(
        "aliyun_esa".parse::<ProviderKey>().unwrap(),
        ProviderKey::AliyunEsa
    );
    assert_eq!(
        "tencent_cdn".parse::<ProviderKey>().unwrap(),
        ProviderKey::TencentCdn
    );
}

/// The serde names are the wire values — the database, the `/api/v1`
/// body and the i18n keys all use the same spelling.
#[test]
fn the_serde_names_are_the_wire_values() {
    for key in ProviderKey::all() {
        let json = serde_json::to_string(key).unwrap();
        assert_eq!(json, format!("\"{}\"", key.as_str()));
        let back: ProviderKey = serde_json::from_str(&json).unwrap();
        assert_eq!(back, *key);
    }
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

/// The Akamai list ends every IPv4 line with two spaces — the parser
/// has to trim them.
#[test]
fn a_text_list_with_trailing_spaces_is_parsed() {
    // The real content of Akamai's two lists: six IPv4 lines, each
    // with two trailing spaces, and three IPv6 lines.
    let body = [
        "2.16.0.0/13  ",
        "23.0.0.0/12  ",
        "23.192.0.0/11  ",
        "23.32.0.0/11  ",
        "95.100.0.0/15  ",
        "184.24.0.0/13  ",
        "2a02:26f0::/32",
        "2600:1400::/24",
        "2405:9600::/32",
    ]
    .join("\n");
    let set = parse_ranges(RangeParser::TextLines, &body).expect("parse");
    assert_eq!(set.len(), 9);
    assert!(set.contains("2.16.0.1".parse().unwrap()));
    assert!(set.contains("2405:9600::1".parse().unwrap()));
}

// ── The JSON range lists ───────────────────────────────────────

/// The Fastly shape: two arrays of plain strings.
#[test]
fn a_json_list_of_string_arrays_is_parsed() {
    let body = r#"{
        "addresses": ["23.235.32.0/20", "43.249.232.0/20"],
        "ipv6_addresses": ["2a04:4e40::/32", "2a04:4e42::/32"]
    }"#;
    let set = parse_ranges(spec(ProviderKey::Fastly).ranges.unwrap().parser, body).expect("parse");
    assert_eq!(set.len(), 4);
    assert!(set.contains("23.235.32.1".parse().unwrap()));
    assert!(set.contains("2a04:4e42::1".parse().unwrap()));
}

/// The AWS shape: two arrays of objects, filtered on a sibling field.
#[test]
fn a_json_list_of_filtered_objects_is_parsed() {
    let body = r#"{
        "syncToken": "1",
        "prefixes": [
            {"ip_prefix": "13.32.0.0/15", "region": "us-east-1", "service": "AMAZON"},
            {"ip_prefix": "13.224.0.0/14", "region": "global", "service": "CLOUDFRONT_ORIGIN_FACING"}
        ],
        "ipv6_prefixes": [
            {"ipv6_prefix": "2600:1f13::/48", "region": "us-east-1", "service": "AMAZON"},
            {"ipv6_prefix": "2600:1f18::/48", "region": "global", "service": "CLOUDFRONT_ORIGIN_FACING"}
        ]
    }"#;
    let set =
        parse_ranges(spec(ProviderKey::CloudFront).ranges.unwrap().parser, body).expect("parse");
    // Only the CLOUDFRONT_ORIGIN_FACING prefixes: the AMAZON ones
    // belong to another service and must not reach the allowlist.
    assert_eq!(set.len(), 2);
    assert!(set.contains("13.224.0.1".parse().unwrap()));
    assert!(set.contains("2600:1f18::1".parse().unwrap()));
    assert!(!set.contains("13.32.0.1".parse().unwrap()));
}

/// The Azure shape: the document *is* the array, the prefix sits two
/// levels deep, and the path's end is an array of strings.
#[test]
fn a_json_list_with_a_nested_array_is_parsed() {
    let body = r#"[
        {
            "cloudId": "Public",
            "serviceTag": {
                "id": "AzureFrontDoor.Backend",
                "properties": {
                    "addressPrefixes": ["13.104.0.0/16", "2603:1030:800::/40"]
                }
            }
        }
    ]"#;
    let set = parse_ranges(
        spec(ProviderKey::AzureFrontDoor).ranges.unwrap().parser,
        body,
    )
    .expect("parse");
    assert_eq!(set.len(), 2);
    assert!(set.contains("13.104.0.1".parse().unwrap()));
    assert!(set.contains("2603:1030:800::1".parse().unwrap()));
}

/// The CDN77 shape: one array of objects, the prefix in a field.
#[test]
fn a_json_list_of_objects_is_parsed() {
    let body = r#"{
        "updated_at": "2026-01-01T00:00:00Z",
        "prefixes": [
            {"prefix": "152.233.92.160/27"},
            {"prefix": "185.186.244.0/22"}
        ]
    }"#;
    let set = parse_ranges(spec(ProviderKey::Cdn77).ranges.unwrap().parser, body).expect("parse");
    assert_eq!(set.len(), 2);
    assert!(set.contains("152.233.92.165".parse().unwrap()));
    assert!(set.contains("185.186.244.1".parse().unwrap()));
}

/// A body that is not JSON at all fails the whole parse — a
/// substituted body must not silently shrink the allowlist.
#[test]
fn a_malformed_json_body_fails_the_whole_parse() {
    let err = parse_ranges(
        spec(ProviderKey::Fastly).ranges.unwrap().parser,
        "not json at all",
    )
    .expect_err("must fail");
    assert!(err.contains("JSON"), "{err}");
}

/// A JSON body whose prefix is not an address fails the whole parse.
#[test]
fn a_json_body_with_a_malformed_prefix_fails_the_whole_parse() {
    let body = r#"{"addresses": ["23.235.32.0/20", "not-an-ip"]}"#;
    let err = parse_ranges(spec(ProviderKey::Fastly).ranges.unwrap().parser, body)
        .expect_err("must fail");
    assert!(err.contains("not-an-ip"), "{err}");
}

// ── The default route ──────────────────────────────────────────

/// The default route is not a range: it matches every address, and a
/// range list that holds one would turn the guard into "allow the
/// whole internet".
#[test]
fn a_default_route_is_refused() {
    let err = parse_ranges(RangeParser::TextLines, "0.0.0.0/0")
        .expect_err("the default route must be refused");
    assert!(err.contains("0.0.0.0/0"), "{err}");

    let err = parse_ranges(RangeParser::TextLines, "::/0").expect_err("must be refused");
    assert!(err.contains("::/0"), "{err}");
}

/// One default route fails the **whole** parse — the list is not
/// stored with the good ranges and the placeholder in it.
#[test]
fn a_default_route_fails_the_whole_parse() {
    let err = parse_ranges(RangeParser::TextLines, "173.245.48.0/20\n0.0.0.0/0\n")
        .expect_err("must fail");
    assert!(err.contains("0.0.0.0/0"), "{err}");

    let body = r#"{"addresses": ["23.235.32.0/20", "0.0.0.0/0"]}"#;
    let err = parse_ranges(spec(ProviderKey::Fastly).ranges.unwrap().parser, body)
        .expect_err("must fail");
    assert!(err.contains("0.0.0.0/0"), "{err}");
}

/// The default-route predicate is its own function — the rate
/// limiter's own IP rules keep `0.0.0.0/0` legal.
#[test]
fn the_default_route_predicate_reads_the_prefix_length() {
    assert!(crate::cidr::is_default_route("0.0.0.0/0"));
    assert!(crate::cidr::is_default_route("::/0"));
    assert!(crate::cidr::is_default_route(" 0.0.0.0/0 "));
    assert!(!crate::cidr::is_default_route("10.0.0.0/8"));
    assert!(!crate::cidr::is_default_route("0.0.0.0/1"));
    assert!(!crate::cidr::is_default_route("1.2.3.4"));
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
