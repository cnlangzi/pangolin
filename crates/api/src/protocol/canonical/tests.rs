use super::*;

fn req<'a>(body: &'a [u8]) -> CanonicalRequest<'a> {
    CanonicalRequest {
        method: "get",
        path: "/api/v1/sites",
        ts: 1_700_000_000,
        nonce: "0123456789abcdef0123456789abcdef",
        bearer: "s3cr3t",
        body,
    }
}

#[test]
fn the_canonical_string_is_the_documented_bytes() {
    // The exact bytes are the contract with the dashboard — a
    // regression here silently breaks every client.
    let expected = format!(
        "PANGOLIN-API-V4\nGET\n/api/v1/sites\n1700000000\n0123456789abcdef0123456789abcdef\n{}\n{}\n",
        sha256_hex(b"s3cr3t"),
        sha256_hex(b""),
    );
    assert_eq!(canonical_string(&req(b"")), expected);
}

#[test]
fn the_protocol_prefix_is_v4() {
    // v4 is the version of the **enrolment** protocol (issue #366):
    // the endpoints were renamed and the node's requests are no
    // longer signed. A dashboard that still speaks v3 has to be told,
    // not silently accepted — the two protocols do not interoperate.
    assert_eq!(CANONICAL_PREFIX, "PANGOLIN-API-V4");
    assert!(canonical_string(&req(b"")).starts_with("PANGOLIN-API-V4\n"));
}

#[test]
fn every_line_is_terminated_including_the_last_one() {
    let s = canonical_string(&req(b""));
    assert!(s.ends_with('\n'), "{s:?}");
    assert_eq!(s.matches('\n').count(), 7, "{s:?}");
}

#[test]
fn the_method_is_upper_cased() {
    let mut r = req(b"");
    r.method = "post";
    assert!(canonical_string(&r).contains("\nPOST\n"));
}

#[test]
fn the_query_string_is_part_of_the_signed_path() {
    let mut r = req(b"");
    r.path = "/api/v1/logs/bot/raw?date=2026-01-02";
    let s = canonical_string(&r);
    assert!(
        s.contains("/api/v1/logs/bot/raw?date=2026-01-02\n"),
        "{s:?}"
    );
}

#[test]
fn the_body_digest_changes_with_the_body() {
    let a = canonical_string(&req(b"{}"));
    let b = canonical_string(&req(b"{\"a\":1}"));
    assert_ne!(a, b);
}

#[test]
fn an_empty_body_hashes_the_empty_string() {
    // The empty digest is a fixed value — sha256("") — and the
    // client and the server must agree on it.
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn a_nonce_must_be_thirty_two_hex_characters() {
    assert!(is_valid_nonce("0123456789abcdef0123456789abcdef"));
    assert!(!is_valid_nonce("0123456789abcdef"));
    assert!(!is_valid_nonce("0123456789abcdef0123456789abcdeg"));
    assert!(!is_valid_nonce(""));
}

#[test]
fn the_window_is_three_hundred_seconds_wide() {
    assert!(is_in_window(1_000, 1_000 - 299));
    assert!(is_in_window(1_000, 1_000 + 299));
    assert!(!is_in_window(1_000, 1_000 - 301));
    assert!(!is_in_window(1_000, 1_000 + 301));
}

#[test]
fn an_extreme_timestamp_does_not_overflow_the_window_check() {
    // `now - ts` overflows for `ts = i64::MIN`: in a debug build
    // it panics, in a release build it wraps. Neither may decide
    // whether the request is inside the window.
    assert!(!is_in_window(1_700_000_000, i64::MIN));
    assert!(!is_in_window(1_700_000_000, i64::MAX));
    assert!(!is_in_window(0, i64::MIN));
    assert!(is_in_window(0, 0));
}
