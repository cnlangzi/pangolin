use super::*;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

fn cfg(provider: ProviderKey) -> SiteProviderConfig {
    SiteProviderConfig {
        provider,
        ..Default::default()
    }
}

fn cfg_custom_lb(ip_header: Option<&str>) -> SiteProviderConfig {
    let mut c = cfg(ProviderKey::CustomLb);
    c.client_ip_header = ip_header.map(String::from);
    c
}

fn peer(a: u8, b: u8, c: u8, d: u8) -> Option<SocketAddr> {
    Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(a, b, c, d)), 0))
}

fn no_peer() -> Option<SocketAddr> {
    None
}

fn headers(pairs: Vec<(&'static str, &'static str)>) -> impl Fn(&str) -> Option<&'static str> {
    move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

// ── normalize_ip ────────────────────────────────────────────

#[test]
fn normalize_ip_unwraps_ipv4_mapped_ipv6() {
    assert_eq!(
        normalize_ip("::ffff:203.0.113.7").map(|ip| ip.to_string()),
        Some("203.0.113.7".to_string())
    );
}

#[test]
fn normalize_ip_strips_ipv4_port() {
    assert_eq!(
        normalize_ip("203.0.113.7:54321").map(|ip| ip.to_string()),
        Some("203.0.113.7".to_string())
    );
}

#[test]
fn normalize_ip_strips_bracketed_ipv6_port() {
    assert_eq!(
        normalize_ip("[2001:db8::1]:443").map(|ip| ip.to_string()),
        Some("2001:db8::1".to_string())
    );
}

#[test]
fn normalize_ip_keeps_bare_ipv6() {
    assert_eq!(
        normalize_ip("2001:db8::1").map(|ip| ip.to_string()),
        Some("2001:db8::1".to_string())
    );
}

#[test]
fn normalize_ip_rejects_garbage() {
    assert!(normalize_ip("not-an-ip").is_none());
    assert!(normalize_ip("").is_none());
    assert!(normalize_ip("   ").is_none());
}

// ── resolve (access log) ────────────────────────────────────

#[test]
fn direct_strips_port() {
    // peer `1.2.3.4:5678` → "1.2.3.4"
    let peer = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), 5678));
    assert_eq!(
        resolve(&cfg(ProviderKey::Direct), peer, headers(vec![])),
        "1.2.3.4"
    );
}

#[test]
fn direct_missing_peer_returns_unknown() {
    assert_eq!(
        resolve(&cfg(ProviderKey::Direct), no_peer(), headers(vec![])),
        UNKNOWN
    );
}

#[test]
fn cloudflare_wins_over_peer() {
    // Even when the peer is set, CF-Connecting-IP takes precedence.
    assert_eq!(
        resolve(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![("CF-Connecting-IP", "203.0.113.7")])
        ),
        "203.0.113.7"
    );
}

#[test]
fn cloudflare_missing_falls_back_to_peer() {
    assert_eq!(
        resolve(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![])
        ),
        "1.2.3.4"
    );
}

#[test]
fn cloudflare_empty_value_falls_back_to_peer() {
    // An empty header value is treated as missing.
    assert_eq!(
        resolve(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![("CF-Connecting-IP", "")])
        ),
        "1.2.3.4"
    );
}

#[test]
fn cloudflare_whitespace_value_falls_back_to_peer() {
    // Whitespace-only is also treated as missing (trim).
    assert_eq!(
        resolve(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![("CF-Connecting-IP", "   ")])
        ),
        "1.2.3.4"
    );
}

#[test]
fn cloudflare_missing_peer_returns_unknown() {
    assert_eq!(
        resolve(&cfg(ProviderKey::Cloudflare), no_peer(), headers(vec![])),
        UNKNOWN
    );
}

#[test]
fn cloudflare_unparseable_value_falls_back_to_peer() {
    // A first-level header that is not an IP is treated as absent
    // (the access log must never carry a non-IP string).
    assert_eq!(
        resolve(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![("CF-Connecting-IP", "not-an-ip")])
        ),
        "1.2.3.4"
    );
}

#[test]
fn cloudflare_ipv4_mapped_value_is_unwrapped() {
    assert_eq!(
        resolve(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![("CF-Connecting-IP", "::ffff:203.0.113.7")])
        ),
        "203.0.113.7"
    );
}

#[test]
fn custom_lb_uses_the_configured_key() {
    assert_eq!(
        resolve(
            &cfg_custom_lb(Some("X-Client-IP")),
            peer(1, 2, 3, 4),
            headers(vec![("X-Client-IP", "198.51.100.9")])
        ),
        "198.51.100.9"
    );
}

#[test]
fn custom_lb_unset_key_falls_back_to_peer() {
    assert_eq!(
        resolve(&cfg_custom_lb(None), peer(1, 2, 3, 4), headers(vec![])),
        "1.2.3.4"
    );
}

#[test]
fn custom_lb_absent_header_falls_back_to_peer() {
    assert_eq!(
        resolve(
            &cfg_custom_lb(Some("X-Client-IP")),
            peer(1, 2, 3, 4),
            headers(vec![("X-Other-IP", "198.51.100.9")])
        ),
        "1.2.3.4"
    );
}

#[test]
fn custom_lb_unparseable_value_falls_back_to_peer() {
    assert_eq!(
        resolve(
            &cfg_custom_lb(Some("X-Client-IP")),
            peer(1, 2, 3, 4),
            headers(vec![("X-Client-IP", "not-an-ip")])
        ),
        "1.2.3.4"
    );
}

#[test]
fn custom_lb_missing_peer_returns_unknown() {
    assert_eq!(
        resolve(
            &cfg_custom_lb(Some("X-Client-IP")),
            no_peer(),
            headers(vec![])
        ),
        UNKNOWN
    );
}

#[test]
fn peer_ipv4_mapped_is_normalized() {
    // A dual-stack listener reports IPv4 clients as
    // `::ffff:a.b.c.d`; both the log and the header must show
    // the plain IPv4 form.
    let peer = Some(SocketAddr::new(
        IpAddr::V6("::ffff:127.0.0.1".parse::<std::net::Ipv6Addr>().unwrap()),
        5555,
    ));
    assert_eq!(
        resolve(&cfg(ProviderKey::Direct), peer, headers(vec![])),
        "127.0.0.1"
    );
}

// ── resolve_authoritative ───────────────────────────────────

#[test]
fn authoritative_direct_is_the_peer() {
    assert_eq!(
        resolve_authoritative(&cfg(ProviderKey::Direct), peer(1, 2, 3, 4), headers(vec![])),
        Some("1.2.3.4".parse::<IpAddr>().unwrap())
    );
}

#[test]
fn authoritative_direct_ignores_headers() {
    // A `CF-IPCountry`-style header sent by the client must not
    // influence the client IP in direct mode.
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::Direct),
            peer(1, 2, 3, 4),
            headers(vec![("CF-Connecting-IP", "203.0.113.7")])
        ),
        Some("1.2.3.4".parse::<IpAddr>().unwrap())
    );
}

#[test]
fn authoritative_cloudflare_without_header_is_none() {
    // No peer fallback outside direct mode: the peer is a CDN
    // hop, not the visitor.
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![])
        ),
        None
    );
}

#[test]
fn authoritative_cloudflare_prefers_ipv6_when_ipv4_is_pseudo() {
    // Cloudflare Pseudo IPv4: the IPv4 is synthetic (Class E),
    // the real address is in CF-Connecting-IPv6.
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![
                ("CF-Connecting-IP", "243.201.173.220"),
                ("CF-Connecting-IPv6", "2001:db8::1"),
            ])
        ),
        Some("2001:db8::1".parse::<IpAddr>().unwrap())
    );
}

#[test]
fn authoritative_cloudflare_keeps_normal_ipv4() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![("CF-Connecting-IP", "203.0.113.7")])
        ),
        Some("203.0.113.7".parse::<IpAddr>().unwrap())
    );
}

#[test]
fn authoritative_cloudflare_pseudo_ipv4_without_ipv6_keeps_ipv4() {
    // No parseable CF-Connecting-IPv6 → the (synthetic) IPv4 is
    // all we have.
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![("CF-Connecting-IP", "243.201.173.220")])
        ),
        Some("243.201.173.220".parse::<IpAddr>().unwrap())
    );
}

#[test]
fn authoritative_cloudflare_falls_back_to_ipv6_header() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::Cloudflare),
            peer(1, 2, 3, 4),
            headers(vec![("CF-Connecting-IPv6", "2001:db8::1")])
        ),
        Some("2001:db8::1".parse::<IpAddr>().unwrap())
    );
}

#[test]
fn authoritative_custom_lb_without_key_is_none() {
    assert_eq!(
        resolve_authoritative(
            &cfg_custom_lb(None),
            peer(1, 2, 3, 4),
            headers(vec![("X-Client-IP", "198.51.100.9")])
        ),
        None
    );
}

// ── The registry-driven providers ──────────────────────────────

/// A `Single` provider: the header's whole value is the address.
#[test]
fn authoritative_fastly_reads_its_own_header() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::Fastly),
            peer(1, 2, 3, 4),
            headers(vec![("Fastly-Client-IP", "203.0.113.7")])
        ),
        Some("203.0.113.7".parse::<IpAddr>().unwrap())
    );
}

/// A `Single` provider whose header holds a chain parses nothing —
/// the whole value has to be one address.
#[test]
fn authoritative_fastly_ignores_a_chain() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::Fastly),
            peer(1, 2, 3, 4),
            headers(vec![("Fastly-Client-IP", "198.51.100.1, 203.0.113.7")])
        ),
        None
    );
}

/// A `ChainLast` provider: the **last** entry of the chain is the
/// visitor's, because the CDN appends it.
#[test]
fn authoritative_cloudfront_takes_the_last_entry_of_the_chain() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::CloudFront),
            peer(1, 2, 3, 4),
            headers(vec![("X-Forwarded-For", "198.51.100.1, 203.0.113.7")])
        ),
        Some("203.0.113.7".parse::<IpAddr>().unwrap())
    );
}

/// The visitor's own forged entry is the **leftmost** one — the
/// rightmost is the address CloudFront saw.
#[test]
fn authoritative_cloudfront_ignores_a_forged_leftmost_entry() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::CloudFront),
            peer(1, 2, 3, 4),
            headers(vec![("X-Forwarded-For", "192.0.2.66, 198.51.100.9")])
        ),
        Some("198.51.100.9".parse::<IpAddr>().unwrap())
    );
}

/// A chain whose last entry does not parse: the resolver walks left
/// and takes the first entry that does.
#[test]
fn authoritative_cloudfront_skips_an_unparseable_last_entry() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::CloudFront),
            peer(1, 2, 3, 4),
            headers(vec![("X-Forwarded-For", "198.51.100.9, unknown")])
        ),
        Some("198.51.100.9".parse::<IpAddr>().unwrap())
    );
}

/// A chain that holds no address at all yields nothing — the
/// visitor's address is unknown, which is not the same as "the
/// peer".
#[test]
fn authoritative_cloudfront_without_a_parseable_entry_is_none() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::CloudFront),
            peer(1, 2, 3, 4),
            headers(vec![("X-Forwarded-For", "unknown, also-unknown")])
        ),
        None
    );
}

/// The Tencent CDN is a `ChainLast` provider too.
#[test]
fn authoritative_tencent_cdn_takes_the_last_entry_of_the_chain() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::TencentCdn),
            peer(1, 2, 3, 4),
            headers(vec![("X-Forwarded-For", "198.51.100.1, 203.0.113.7")])
        ),
        Some("203.0.113.7".parse::<IpAddr>().unwrap())
    );
}

/// The EdgeOne header is a single address, and the chain next to it
/// is not consulted.
#[test]
fn authoritative_edgeone_reads_its_own_header() {
    assert_eq!(
        resolve_authoritative(
            &cfg(ProviderKey::EdgeOne),
            peer(1, 2, 3, 4),
            headers(vec![("EO-Connecting-IP", "203.0.113.7")])
        ),
        Some("203.0.113.7".parse::<IpAddr>().unwrap())
    );
}

/// A provider with no header at all yields nothing — the access log
/// falls back to the peer.
#[test]
fn authoritative_akamai_without_its_header_is_none() {
    assert_eq!(
        resolve_authoritative(&cfg(ProviderKey::Akamai), peer(1, 2, 3, 4), headers(vec![])),
        None
    );
}

/// The access log of a `Single` provider falls back to the peer when
/// the header is absent.
#[test]
fn fastly_missing_falls_back_to_peer() {
    assert_eq!(
        resolve(&cfg(ProviderKey::Fastly), peer(1, 2, 3, 4), headers(vec![])),
        "1.2.3.4"
    );
}

#[test]
fn unknown_constant_matches_record_access_log_fallback() {
    // Pin the literal so a future rename of the placeholder
    // forces an update here (and reviewers notice).
    assert_eq!(UNKNOWN, "unknown");
}
