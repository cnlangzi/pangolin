//! Resolve the real client IP given a [`SystemConfig`], the TCP
//! peer address (when available), and a header-lookup closure.
//!
//! Pure function: no I/O, no async. Lives in `pangolin-core` so both
//! `ngx` (`record_access_log` + the tunnel frame builders) and the
//! admin route handler can call it, and so the unit tests in this file
//! run in milliseconds without dragging in pingora.
//!
//! ## Why a closure returning owned strings?
//!
//! `pangolin_core` deliberately avoids a `pingora` dependency. A
//! closure returning `Option<&str>` ties the lifetime of the
//! return value to the closure's captures (e.g. `session`), which
//! the `Fn` trait cannot express for the cross-context lifetime
//! span the ngx call site needs. We accept `Option<String>` (owned)
//! instead — the per-request allocation is one short string
//! (an IPv4 address is <16 bytes), well below the cost of the
//! surrounding pingora/reqwest machinery, and the test fixtures
//! pass `&'static str` literals via `.to_string()` with no extra
//! allocation pressure.
//!
//! ## The two notions of "client IP"
//!
//! * **Authoritative client IP** ([`resolve_authoritative`]) — the
//!   visitor's address as reported by a *trusted* source: the TCP
//!   peer in `direct` mode, the CDN / LB header in `cloudflare` /
//!   `custom_lb` mode. Never a proxy hop. `None` when there is no
//!   such source.
//! * **Log client IP** ([`resolve`]) — the authoritative client IP
//!   when there is one, otherwise the TCP peer, otherwise the
//!   literal [`UNKNOWN`]. The peer fallback is deliberate: an
//!   operator looking at an access log row for a request that should
//!   have been fronted by Cloudflare finds a hop IP they can
//!   correlate against CDN logs, instead of a useless blank.
//!
//! The forwarded `P-Client-Ip` header uses the *authoritative* IP
//! (empty when there is none); the access log uses the *log* IP.
//! Both come from the same single resolution per request — see
//! `docs/design/gateway-headers.md`.
//!
//! ## Resolution rules
//!
//! Per the **effective provider of the site being served**
//! ([`crate::provider::SiteProviderConfig`]):
//!
//! * `Direct` — the TCP peer (normalized). No header is consulted.
//! * `Cloudflare` — the Cloudflare-derived address: the value of
//!   `CF-Connecting-IP`, unless it is a Cloudflare *Pseudo IPv4*
//!   address and `CF-Connecting-IPv6` carries a parseable IPv6, in
//!   which case the IPv6 wins (see [`resolve_authoritative`]).
//! * `CustomLb` — the value of the configured `client_ip_header`,
//!   normalized. An unset key, an absent header and an unparseable
//!   value all mean "no authoritative client IP".
//!
//! Every value is normalized ([`normalize_ip`]): an IPv4-mapped IPv6
//! address is unwrapped to its IPv4 form and a port is stripped, so
//! the access log, the bot verification and the forwarded header all
//! show the same string for the same visitor.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use crate::provider::{ProviderKey, SiteProviderConfig, spec};

/// Final-fallback value when neither a configured header nor a
/// peer address is available. Matches the pre-fix behaviour in
/// `ngx/src/proxy.rs::record_access_log`, so old log-parsing scripts
/// do not break.
pub const UNKNOWN: &str = "unknown";

/// Cloudflare's Pseudo IPv4 feature (in "Overwrite Headers" mode)
/// replaces the visitor's IPv6 with a synthetic Class E address in
/// `240.0.0.0/4`. See <https://developers.cloudflare.com/fundamentals/reference/pseudo-ipv4/>.
const PSEUDO_IPV4_FIRST_OCTET: u8 = 240;

/// Resolve the visitor IP that should appear in the access log.
///
/// The one-shot form of the resolution: the authoritative client IP
/// ([`resolve_authoritative`]) with the peer fallback and the
/// `unknown` placeholder applied ([`log_value`]).
///
/// The proxy hot path does **not** use this function — it needs the
/// authoritative IP on its own (for the `P-Client-Ip` header and the
/// bot verification) and therefore calls the two functions directly
/// so the client IP is resolved exactly once per request. Use this
/// entry point when only the log value is wanted.
pub fn resolve<F>(
    provider_cfg: &SiteProviderConfig,
    peer: Option<SocketAddr>,
    get_header: F,
) -> String
where
    F: Fn(&str) -> Option<String>,
{
    log_value(resolve_authoritative(provider_cfg, peer, &get_header), peer)
}

/// The access-log `client_ip` value for an already-resolved
/// authoritative client IP.
///
/// The authoritative IP when there is one, otherwise the TCP peer,
/// otherwise [`UNKNOWN`]. Callers that already resolved the
/// authoritative IP (the proxy hot path resolves once per request)
/// use this instead of resolving a second time.
pub fn log_value(authoritative: Option<IpAddr>, peer: Option<SocketAddr>) -> String {
    authoritative
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| peer_ip_string(peer))
}

/// The authoritative client IP: the visitor's address as reported by
/// a trusted source. `None` when there is none.
///
/// Unlike [`resolve`] this **never** falls back to the TCP peer
/// outside `direct` mode: behind a CDN / LB the peer is a proxy
/// hop, and putting it in `P-Client-Ip` would be wrong. The access
/// log still falls back to the peer (see [`resolve`]) so operators
/// can correlate with CDN logs.
pub fn resolve_authoritative<F>(
    provider_cfg: &SiteProviderConfig,
    peer: Option<SocketAddr>,
    get_header: F,
) -> Option<IpAddr>
where
    F: Fn(&str) -> Option<String>,
{
    match provider_cfg.provider {
        // The TCP peer *is* the visitor in direct mode.
        ProviderKey::Direct => peer.map(|a| normalize_addr(a.ip())),
        ProviderKey::Cloudflare => {
            let headers = spec(ProviderKey::Cloudflare).headers;
            cloudflare_client_ip(&get_header, headers.client_ip, headers.client_ipv6)
        }
        ProviderKey::CustomLb => match provider_cfg.client_ip_header.as_deref() {
            Some(name) => get_header(name).and_then(|v| normalize_ip(&v)),
            None => None,
        },
    }
}

/// Normalize a raw header / peer value into an IP address.
///
/// * `::ffff:203.0.113.7` → `203.0.113.7` (IPv4-mapped IPv6,
///   RFC 4291 §2.5.5.1 — the embedded IPv4 is the real address)
/// * `203.0.113.7:54321` → `203.0.113.7` (IPv4 with a port)
/// * `[2001:db8::1]:443` → `2001:db8::1` (IPv6 with a port)
/// * `not-an-ip` → `None`
///
/// A bare IPv6 address is never split on `:` — `2001:db8::1` is a
/// valid address and the port is ambiguous, so the value is parsed
/// as-is. Brackets are the only unambiguous port delimiter for
/// IPv6.
pub fn normalize_ip(raw: &str) -> Option<IpAddr> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // Bracketed IPv6, optionally with a port: `[2001:db8::1]:443`.
    if let Some(rest) = s.strip_prefix('[') {
        let (inner, tail) = rest.split_once(']')?;
        if !(tail.is_empty() || tail.starts_with(':')) {
            return None;
        }
        return parse_ip(inner);
    }
    // More than one colon → a bare IPv6 address (never split it).
    if s.matches(':').count() > 1 {
        return parse_ip(s);
    }
    // Exactly one colon → `ipv4:port`.
    if let Some((addr, _port)) = s.rsplit_once(':') {
        return parse_ip(addr);
    }
    parse_ip(s)
}

/// Parse a bare address (no port) and unwrap IPv4-mapped IPv6.
fn parse_ip(s: &str) -> Option<IpAddr> {
    s.parse::<IpAddr>().ok().map(normalize_addr)
}

/// Unwrap an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) to its IPv4
/// form.
///
/// A dual-stack listener reports IPv4 clients as `::ffff:a.b.c.d`.
/// Left un-normalized, one visitor splits into two log rows and —
/// worse — never matches an IPv4 bot CIDR (`IpNet::contains` does not
/// match across address families), so verified crawlers were logged
/// as unverified.
pub fn normalize_addr(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

/// Render the TCP peer as a bare IP string, or [`UNKNOWN`] when the
/// peer address is unavailable.
fn peer_ip_string(peer: Option<SocketAddr>) -> String {
    peer.map(|a| normalize_addr(a.ip()))
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| UNKNOWN.to_string())
}

/// The Cloudflare-derived client address.
///
/// 1. `CF-Connecting-IP` and `CF-Connecting-IPv6` are read and
///    normalized independently.
/// 2. If `CF-Connecting-IP` is an IPv4 address in `240.0.0.0/4`
///    (Cloudflare's Pseudo IPv4) **and** a parseable
///    `CF-Connecting-IPv6` exists, the IPv6 wins — the IPv4 is
///    synthetic.
/// 3. Otherwise `CF-Connecting-IP` wins; if it is absent,
///    `CF-Connecting-IPv6` is used.
///
/// The two header names come from the registry (see
/// [`crate::provider::spec`]) — they are not hard-coded here.
fn cloudflare_client_ip<F>(
    get_header: &F,
    v4_name: Option<&'static str>,
    v6_name: Option<&'static str>,
) -> Option<IpAddr>
where
    F: Fn(&str) -> Option<String>,
{
    // The header lookup is written out rather than chained through
    // `and_then`: the closure is generic over the header name's
    // lifetime, so it cannot be passed as a function pointer.
    let v4 = match v4_name {
        Some(name) => get_header(name),
        None => None,
    }
    .and_then(|v| normalize_ip(&v));
    let v6 = match v6_name {
        Some(name) => get_header(name),
        None => None,
    }
    .and_then(|v| normalize_ip(&v));

    if let Some(IpAddr::V4(v4_addr)) = v4 {
        if is_pseudo_ipv4(v4_addr) && v6.is_some() {
            return v6;
        }
        return Some(IpAddr::V4(v4_addr));
    }
    v6.or(v4)
}

/// True for Cloudflare's Pseudo IPv4 range (`240.0.0.0/4`, the
/// Class E "reserved" block).
fn is_pseudo_ipv4(addr: Ipv4Addr) -> bool {
    addr.octets()[0] >= PSEUDO_IPV4_FIRST_OCTET
}

#[cfg(test)]
mod tests;
