use super::*;

/// A wildcard covers exactly one label in front of its suffix.
#[test]
fn a_wildcard_covers_one_label() {
    let sans = vec!["*.example.com".to_string()];
    assert!(covers(&sans, "api.example.com"));
    assert!(
        covers(&sans, "API.example.com"),
        "the match ignores the case"
    );
    assert!(!covers(&sans, "a.b.example.com"), "two labels is too deep");
    assert!(!covers(&sans, "example.com"), "the base is not covered");
    assert!(!covers(&sans, "example.org"));
}

/// The exact name is covered, whatever its case and its trailing dot.
#[test]
fn an_exact_name_is_covered() {
    let sans = vec!["example.com".to_string()];
    assert!(covers(&sans, "example.com"));
    assert!(covers(&sans, "Example.Com"));
    assert!(covers(&sans, "example.com."));
    assert!(!covers(&sans, "www.example.com"));
}

/// A certificate with no SANs covers nothing — an empty list is not a
/// wildcard.
#[test]
fn an_empty_san_list_covers_nothing() {
    assert!(!covers(&[], "example.com"));
}

/// The digest is the well-known SHA-256 of the empty input.
#[test]
fn the_digest_is_the_well_known_sha256() {
    assert_eq!(
        sha256_hex_bytes(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(sha256_hex_bytes(b"abc").len(), 64);
}

/// The view of a stored certificate carries the row's own facts and
/// the digest of the blob.
#[test]
fn the_view_carries_the_row_and_the_digest() {
    let cert = Cert {
        domain: "example.com".to_string(),
        cert_file: "/certs/example.com".to_string(),
        key_file: "/certs/example.com".to_string(),
        expires_at: Some(
            chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        ),
        created_at: chrono::Utc::now(),
        sans: vec!["example.com".to_string()],
        source: "central".to_string(),
        acme_dns_provider: None,
        acme_account_id: None,
        issued_at: 1_700_000_000,
        status: crate::types::CertStatus::Issued,
        started_at: None,
        last_error: None,
        next_retry_at: None,
        error_class: None,
        attempt_count: 0,
        order_url: None,
    };
    let view = CertView::of(&cert, Some(b"the-blob"));
    assert_eq!(view.domain, "example.com");
    assert_eq!(view.source, "central");
    assert_eq!(view.status, "issued");
    assert_eq!(view.sans, vec!["example.com".to_string()]);
    assert_eq!(view.size, 8);
    assert_eq!(view.sha256, sha256_hex_bytes(b"the-blob"));
    assert_eq!(view.issued_at, 1_700_000_000);
    assert!(view.expires_at.is_some());

    // A certificate whose file is gone has no digest and no size.
    let view = CertView::of(&cert, None);
    assert_eq!(view.sha256, "");
    assert_eq!(view.size, 0);
}

/// The outcome of an issuance attempt says what happened.
#[test]
fn the_outcome_says_what_happened() {
    assert!(EnsureOutcome::Issued.issued());
    assert!(!EnsureOutcome::Ready.issued());
    assert_eq!(EnsureOutcome::Ready.reason(), None);
    assert_eq!(
        EnsureOutcome::Skipped("held_by_other".to_string()).reason(),
        Some("held_by_other")
    );
}
