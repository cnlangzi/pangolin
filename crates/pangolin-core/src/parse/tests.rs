use super::*;

#[test]
fn charset_lowercase_only() {
    assert!(matches_tun_name_charset("office"));
    assert!(matches_tun_name_charset("home_1"));
    assert!(matches_tun_name_charset("a-b-c"));
    assert!(!matches_tun_name_charset("Office"));
    assert!(!matches_tun_name_charset("office.home"));
    assert!(!matches_tun_name_charset(""));
}

#[test]
fn charset_length_limit() {
    assert!(matches_tun_name_charset(&"a".repeat(32)));
    assert!(!matches_tun_name_charset(&"a".repeat(33)));
}

#[test]
fn tun_name_rejects_all_digits() {
    assert!(!is_valid_tun_name("0"));
    assert!(!is_valid_tun_name("12345"));
    assert!(is_valid_tun_name("0x"));
    assert!(is_valid_tun_name("a1"));
}

#[test]
fn tun_name_accepts_alphanumeric_underscore_dash() {
    assert!(is_valid_tun_name("office"));
    assert!(is_valid_tun_name("home_1"));
    assert!(is_valid_tun_name("a-b-c"));
    assert!(is_valid_tun_name("x9"));
}

#[test]
fn domain_wildcard_single_layer_only() {
    assert!(is_valid_domain("*.example.com"));
    assert!(is_valid_domain("*.foo.bar.com"));
    assert!(!is_valid_domain("*.*.example.com"));
    assert!(!is_valid_domain("foo.*.com"));
    // Plain (non-wildcard) domains are also accepted by is_valid_domain —
    // it's a character-shape check, not a "is this a wildcard?" check.
    assert!(is_valid_domain("app.example.com"));
}

#[test]
fn domain_empty_rejected() {
    assert!(!is_valid_domain(""));
}

#[test]
fn detect_scheme_basic() {
    assert_eq!(detect_scheme("http://x"), Some(BackendScheme::Http));
    assert_eq!(detect_scheme("https://x"), Some(BackendScheme::Https));
    assert_eq!(detect_scheme("file:///x"), Some(BackendScheme::File));
    assert_eq!(detect_scheme("mailto:foo"), None);
    assert_eq!(detect_scheme("ftp://x"), None);
}

#[test]
fn file_url_to_path_basic() {
    assert_eq!(
        file_url_to_path("file:///var/www/static"),
        Some("/var/www/static")
    );
    assert_eq!(
        file_url_to_path("file:///home/user/docs"),
        Some("/home/user/docs")
    );
    assert_eq!(file_url_to_path("http://x"), None);
}

#[test]
fn parse_backend_direct_http() {
    let (tun, url) = parse_backend("http://127.0.0.1:8080").unwrap();
    assert_eq!(tun, "");
    assert_eq!(url, "http://127.0.0.1:8080");
}

#[test]
fn parse_backend_direct_https() {
    let (tun, url) = parse_backend("https://x.example.com").unwrap();
    assert_eq!(tun, "");
    assert_eq!(url, "https://x.example.com");
}

#[test]
fn parse_backend_direct_file() {
    let (tun, url) = parse_backend("file:///var/www/static").unwrap();
    assert_eq!(tun, "");
    assert_eq!(url, "file:///var/www/static");
}

#[test]
fn parse_backend_tunnel_http() {
    let (tun, url) = parse_backend("office:http://192.168.1.x").unwrap();
    assert_eq!(tun, "office");
    assert_eq!(url, "http://192.168.1.x");
}

#[test]
fn parse_backend_tunnel_https_with_port() {
    // README example: 'home:https://10.0.0.5:443' → tun='home', url keeps the second ':' (port)
    let (tun, url) = parse_backend("home:https://10.0.0.5:443").unwrap();
    assert_eq!(tun, "home");
    assert_eq!(url, "https://10.0.0.5:443");
}

#[test]
fn parse_backend_tunnel_file() {
    let (tun, url) = parse_backend("office:file:///home/user/docs").unwrap();
    assert_eq!(tun, "office");
    assert_eq!(url, "file:///home/user/docs");
}

#[test]
fn parse_backend_rejects_pure_digit_tun_name() {
    // '0' was the historical explicit-direct syntax; we removed it.
    // '5:http://x' is the old numeric tunid; now rejected.
    assert!(parse_backend("0:http://x").is_err());
    assert!(parse_backend("5:http://x").is_err());
    assert!(parse_backend("12345:http://x").is_err());
}

#[test]
fn parse_backend_rejects_unsupported_scheme() {
    // mailto is not http/https/file → fail
    assert!(matches!(
        parse_backend("office:mailto:foo@bar.com"),
        Err(ParseError::UnsupportedScheme(_))
    ));
    // ftp → fail
    assert!(parse_backend("ftp://x").is_err());
}

#[test]
fn parse_backend_rejects_empty() {
    assert!(matches!(parse_backend(""), Err(ParseError::Empty)));
}

#[test]
fn parse_backend_rejects_invalid_tun_name() {
    // Uppercase → invalid
    assert!(parse_backend("Office:http://x").is_err());
    // Dot → invalid
    assert!(parse_backend("foo.bar:http://x").is_err());
}

#[test]
fn parse_backend_first_colon_not_last() {
    // README explicitly says: cut FIRST `:`, not last.
    // 'office:https://x:y:z' has 3 colons; first split gives
    // tun='office', url='https://x:y:z' (which has 2 more colons).
    let (tun, url) = parse_backend("office:https://x:y:z").unwrap();
    assert_eq!(tun, "office");
    assert_eq!(url, "https://x:y:z");
}
