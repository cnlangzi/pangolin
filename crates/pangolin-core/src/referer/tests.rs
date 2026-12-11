use super::*;
use crate::index::Indexes;
use crate::types::{Domain, HostMode, Site};
use chrono::Utc;

fn site(name: &str) -> Site {
    let now = Utc::now();
    Site {
        name: name.into(),
        backend: "http://127.0.0.1:8080".into(),
        enabled: true,
        created_at: now,
        updated_at: now,
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    }
}

fn domain(domain: &str, site_name: &str) -> Domain {
    let now = Utc::now();
    Domain {
        domain: domain.into(),
        site_name: site_name.into(),
        enabled: true,
        auto_issue: false,
        dns_provider: None,
        challenge_kind: None,
        created_at: now,
    }
}

/// Domain index for a site owning `example.com` + `www.example.com`.
fn web_index() -> Indexes {
    Indexes::build(
        vec![site("web")],
        vec![
            domain("example.com", "web"),
            domain("www.example.com", "web"),
        ],
    )
}

// ── parse_referer ───────────────────────────────────────────

#[test]
fn parse_referer_extracts_host_and_strips_query() {
    let hit = parse_referer("https://news.example.org/article?id=7").unwrap();
    assert_eq!(hit.referer_host, "news.example.org");
    assert_eq!(hit.referer, "https://news.example.org/article");
}

#[test]
fn parse_referer_strips_userinfo_port_and_fragment() {
    let hit = parse_referer("https://User:pw@News.Example.ORG:8443/a/b?q=1#frag").unwrap();
    assert_eq!(hit.referer_host, "news.example.org");
    assert_eq!(hit.referer, "https://News.Example.ORG:8443/a/b");
}

#[test]
fn parse_referer_keeps_path_only_url() {
    let hit = parse_referer("http://example.com").unwrap();
    assert_eq!(hit.referer_host, "example.com");
    assert_eq!(hit.referer, "http://example.com");
}

#[test]
fn parse_referer_keeps_bare_root_path() {
    let hit = parse_referer("https://example.com/").unwrap();
    assert_eq!(hit.referer, "https://example.com/");
}

#[test]
fn parse_referer_accepts_non_http_schemes_with_authority() {
    let hit = parse_referer("ftp://files.example.com/pub").unwrap();
    assert_eq!(hit.referer_host, "files.example.com");
    assert_eq!(hit.referer, "ftp://files.example.com/pub");
}

#[test]
fn parse_referer_rejects_empty_and_blank() {
    assert!(parse_referer("").is_none());
    assert!(parse_referer("   ").is_none());
    assert!(parse_referer("\t\n").is_none());
}

#[test]
fn parse_referer_rejects_relative_and_opaque_urls() {
    assert!(parse_referer("/relative/path").is_none());
    assert!(parse_referer("about:blank").is_none());
    assert!(parse_referer("data:text/html;base64,AAAA").is_none());
    assert!(parse_referer("javascript:void(0)").is_none());
}

#[test]
fn parse_referer_rejects_authority_without_host() {
    assert!(parse_referer("https://").is_none());
    assert!(parse_referer("https:///path").is_none());
    assert!(parse_referer("https://user@").is_none());
}

#[test]
fn parse_referer_rejects_bad_scheme() {
    assert!(parse_referer("1http://example.com").is_none());
    assert!(parse_referer("://example.com").is_none());
}

#[test]
fn parse_referer_lowercases_host_only() {
    let hit = parse_referer("HTTPS://EXAMPLE.COM/Path").unwrap();
    assert_eq!(hit.referer_host, "example.com");
    // The scheme and path keep their original text; only the
    // host is lowercased for the grouping key.
    assert_eq!(hit.referer, "HTTPS://EXAMPLE.COM/Path");
}

/// `referer_host` is both the statistics grouping key and the key
/// the internal/external decision runs on. The decision resolves
/// the host through `site_of_host`, which normalizes with
/// `normalize_host` (cut at the *first* colon) — so the grouping
/// key must cut at the same place, or one referrer splits across
/// two rows depending on how its port was spelled.
#[test]
fn parse_referer_strips_the_port_the_same_way_the_router_normalizes() {
    // A numeric port.
    let hit = parse_referer("https://news.example.org:8443/a").unwrap();
    assert_eq!(hit.referer_host, "news.example.org");
    // A non-numeric "port" is not a port either — the router
    // would resolve `news.example.org:abc` to `news.example.org`,
    // so the grouping key must agree.
    let hit = parse_referer("https://news.example.org:abc/a").unwrap();
    assert_eq!(hit.referer_host, "news.example.org");
    // The stored URL keeps the original authority text.
    let hit = parse_referer("https://news.example.org:abc/a").unwrap();
    assert_eq!(hit.referer, "https://news.example.org:abc/a");
}

// ── is_document_request ─────────────────────────────────────

#[test]
fn sec_fetch_dest_document_is_eligible() {
    assert!(is_document_request(Some("document"), None));
    assert!(is_document_request(Some("document"), Some("image/png")));
}

#[test]
fn sec_fetch_dest_other_than_document_is_not_eligible() {
    for dest in [
        "script", "style", "image", "empty", "iframe", "font", "audio",
    ] {
        assert!(
            !is_document_request(Some(dest), Some("text/html")),
            "Sec-Fetch-Dest: {dest} must not be eligible"
        );
    }
}

#[test]
fn accept_fallback_applies_only_without_sec_fetch_dest() {
    assert!(is_document_request(
        None,
        Some("text/html,application/xhtml+xml")
    ));
    assert!(!is_document_request(None, Some("application/json")));
    assert!(!is_document_request(None, None));
}

#[test]
fn sec_fetch_dest_wins_over_accept() {
    assert!(!is_document_request(Some("empty"), Some("text/html")));
    assert!(!is_document_request(Some("script"), None));
}

#[test]
fn sec_fetch_dest_is_case_insensitive_and_trimmed() {
    assert!(is_document_request(Some(" Document "), None));
}

// ── is_external_referer ─────────────────────────────────────

#[test]
fn same_site_referral_is_internal() {
    let idx = web_index();
    assert!(!is_external_referer("www.example.com", "web", &idx.domain));
    assert!(!is_external_referer("example.com", "web", &idx.domain));
}

#[test]
fn other_site_referral_is_external() {
    let idx = web_index();
    assert!(is_external_referer("shop.example.net", "web", &idx.domain));
}

#[test]
fn unknown_host_referral_is_external() {
    let idx = web_index();
    assert!(is_external_referer("news.example.org", "web", &idx.domain));
}

#[test]
fn wildcard_domain_of_current_site_is_internal() {
    let idx = Indexes::build(vec![site("wild")], vec![domain("*.example.com", "wild")]);
    assert!(!is_external_referer("bar.example.com", "wild", &idx.domain));
    assert!(is_external_referer("example.org", "wild", &idx.domain));
}

#[test]
fn cross_site_referral_is_external() {
    let idx = Indexes::build(
        vec![site("web"), site("shop")],
        vec![
            domain("example.com", "web"),
            domain("shop.example.net", "shop"),
        ],
    );
    assert!(is_external_referer("shop.example.net", "web", &idx.domain));
}

#[test]
fn lookalike_host_is_not_internal() {
    // `notexample.com` must not be classified as internal for
    // `example.com` — the wildcard walk, not a suffix match,
    // is what keeps the two apart.
    let idx = web_index();
    assert!(is_external_referer("notexample.com", "web", &idx.domain));
}
