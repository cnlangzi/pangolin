//! Referer parsing and referral-eligibility rules.
//!
//! Three pure functions, no I/O, so the whole detection rule is
//! unit-testable without a running gateway:
//!
//! 1. [`parse_referer`] — extract the referer host from the raw
//!    `Referer` header.
//! 2. [`is_document_request`] — decide whether the request is a
//!    top-level page load (as opposed to an asset / XHR / iframe).
//! 3. [`is_external_referer`] — decide whether the referer belongs
//!    to a *different* site than the one serving the request.
//!
//! The three are deliberately separate: the caller resolves the
//! current site and the domain index once (inside the index lock it
//! already holds) and then applies them in order.
//!
//! ## Why the site boundary, not the hostname
//!
//! The boundary the operator cares about is the *site*, not the
//! hostname. A link from `shop.example.com` to `www.example.com` is
//! internal to the site `web` and must not appear in the site's
//! inbound-external-referral analysis. Conversely a link from one of
//! our sites to *another* of our sites is recorded as an ordinary
//! external referral — the operator explicitly does not want it
//! labelled as ours.
//!
//! See `docs/design/referer-log.md` for the full design.

use std::collections::HashMap;
use std::sync::Arc;

use crate::index::site_of_host;
use crate::types::Site;

/// The outcome of parsing a `Referer` header.
///
/// Both fields are always present on a successful parse:
/// - `referer` — the URL with its query string, fragment and
///   userinfo removed. The scheme, the original host text (including
///   any port) and the path are kept verbatim, so the operator can
///   still see which linking page sent the traffic.
/// - `referer_host` — the lowercased hostname with the port and the
///   userinfo stripped. This is the grouping key for the statistics
///   rollup and the key the site-boundary check runs against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefererHit {
    /// Referer URL without userinfo, query string and fragment.
    pub referer: String,
    /// Lowercased hostname of the referer, without port.
    pub referer_host: String,
}

/// Extract the host from a `Referer` header value.
///
/// Returns `None` when the value carries no attributable host:
///
/// - empty or whitespace-only,
/// - not an absolute URL (`/relative/path`, `about:blank`,
///   `data:…`, `javascript:…` — all lack a `//` authority),
/// - an authority with no host (`https://`).
///
/// The stored URL keeps the scheme, the original host text and the
/// path; the query string, the fragment and the userinfo are dropped.
/// Tracking parameters and referral tokens live in the query string,
/// and the linking page's path is what the SEO analysis needs.
pub fn parse_referer(raw: &str) -> Option<RefererHit> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }

    // An absolute URL with an authority is `scheme://authority/path`.
    // Requiring the `://` is what rejects `about:blank` and
    // `/relative/path` without a scheme-specific allow-list.
    let (scheme, rest) = raw.split_once("://")?;
    if !is_valid_scheme(scheme) {
        return None;
    }

    // The authority ends at the first `/`, `?` or `#`.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let after_authority = &rest[authority_end..];

    // Drop the userinfo (`User:pw@`). The stored URL must not carry
    // credentials, and the host must not either.
    let host_port = match authority.rsplit_once('@') {
        Some((_userinfo, host_port)) => host_port,
        None => authority,
    };
    if host_port.is_empty() {
        return None;
    }

    let host = strip_port(host_port);
    if host.is_empty() {
        return None;
    }

    // The path stops at the query string / fragment.
    let path = match after_authority.find(['?', '#']) {
        Some(idx) => &after_authority[..idx],
        None => after_authority,
    };

    Some(RefererHit {
        referer: format!("{scheme}://{host_port}{path}"),
        referer_host: host.to_lowercase(),
    })
}

/// A scheme is `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` per RFC
/// 3986. Anything else is not a URL we should attribute a host to.
fn is_valid_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
}

/// Strip the port from an authority's host portion.
///
/// Handles the bracketed IPv6 literal form (`[::1]:8443`) and a
/// trailing `:port`.
///
/// The cut is at the **first** colon, exactly like
/// [`crate::normalize::normalize_host`] — the function the router
/// uses to resolve a host against the domain index. The two must
/// agree: `referer_host` is both the grouping key of the statistics
/// rollup *and* the key the internal/external decision runs on, so a
/// host that normalizes one way for the decision and another way for
/// the rollup would split one referrer across two rows.
fn strip_port(host_port: &str) -> &str {
    if let Some(bracket_end) = host_port.find(']') {
        // IPv6 literal: keep `[...]` and drop whatever follows.
        return &host_port[..=bracket_end];
    }
    host_port
        .split_once(':')
        .map_or(host_port, |(host, _port)| host)
}

/// Decide whether a request is a top-level document navigation.
///
/// `Sec-Fetch-Dest` wins whenever it is present: it distinguishes a
/// top-level navigation from a `fetch`/XHR issued against the very
/// same path, which `Accept` cannot. The `Accept` fallback applies
/// only to clients that omit `Sec-Fetch-Dest` entirely (older
/// browsers, `curl`, some crawlers).
///
/// A single page view pulls a couple of dozen subresources, each of
/// which carries the same `Referer` header — counting requests would
/// inflate the traffic figure roughly twentyfold. Only document
/// navigations are eligible.
pub fn is_document_request(sec_fetch_dest: Option<&str>, accept: Option<&str>) -> bool {
    match sec_fetch_dest {
        Some(dest) => dest.trim().eq_ignore_ascii_case("document"),
        None => accept.is_some_and(|a| a.contains("text/html")),
    }
}

/// Decide whether a referral is external to `current_site`.
///
/// A referral is external when the referer host belongs to a
/// *different* site of ours — or to no site of ours at all. A
/// referral whose owning site equals `current_site` is internal and
/// is not recorded.
///
/// `domain` is the router's domain index (`Indexes.domain`): exact
/// FQDNs and wildcard literals. The resolution goes through
/// [`site_of_host`] so the request-time decision and the query-time
/// grouping use one rule.
pub fn is_external_referer(
    referer_host: &str,
    current_site: &str,
    domain: &HashMap<String, Arc<Site>>,
) -> bool {
    match site_of_host(domain, referer_host) {
        Some(site) => site.name != current_site,
        None => true,
    }
}

#[cfg(test)]
mod tests;
