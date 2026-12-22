use super::*;

/// The h3 request's `:authority` becomes the request URI's
/// authority — and **no** `Host` header is created.
///
/// RFC 9114 §4.3 forbids a `Host` header on an HTTP/3 request: the
/// authority travels in the `:authority` pseudo-header. The gateway
/// reads the host from the URI when the header is absent, exactly
/// like it does for an HTTP/2 request (issue #377).
#[test]
fn the_authority_becomes_the_uri_authority_and_no_host_header_is_created() {
    let request = http::Request::builder()
        .method("GET")
        .uri("https://app.example.com/index.html")
        .body(())
        .unwrap();
    let header = request_header(&request).expect("the request converts");

    assert_eq!(
        header.uri.authority().map(|a| a.as_str()),
        Some("app.example.com"),
        "the authority is the URI's authority"
    );
    assert_eq!(
        header.headers.get("host"),
        None,
        "an HTTP/3 request carries no Host header"
    );
    assert_eq!(header.uri.path(), "/index.html");
    assert_eq!(header.method, http::Method::GET);
}

/// The query string is part of the target, and the version says
/// HTTP/3 — the version is not a decoration: it is what tells
/// pingora's executor that the request carries an authority and no
/// `Host` header.
#[test]
fn the_query_string_travels_with_the_path() {
    let request = http::Request::builder()
        .method("GET")
        .uri("https://app.example.com/search?q=pangolin&page=2")
        .body(())
        .unwrap();
    let header = request_header(&request).expect("the request converts");

    assert_eq!(header.uri.path(), "/search");
    assert_eq!(header.uri.query(), Some("q=pangolin&page=2"));
    assert_eq!(header.version, http::Version::HTTP_3);
}

/// The headers the client sent travel to the upstream request as
/// they are — the h3 layer does not filter them.
#[test]
fn the_request_headers_are_carried_over() {
    let request = http::Request::builder()
        .method("POST")
        .uri("https://app.example.com/upload")
        .header("content-type", "application/json")
        .header("x-custom", "value")
        .body(())
        .unwrap();
    let header = request_header(&request).expect("the request converts");

    assert_eq!(
        header.headers.get("content-type").map(|v| v.as_bytes()),
        Some(b"application/json".as_slice())
    );
    assert_eq!(
        header.headers.get("x-custom").map(|v| v.as_bytes()),
        Some(b"value".as_slice())
    );
}

/// A request without a `Content-Length` has no body: an HTTP/3
/// request has no `Transfer-Encoding`, and the body is framed by the
/// DATA frames (RFC 9114 §4.1).
#[test]
fn a_request_without_a_content_length_has_no_body() {
    let request = http::Request::builder()
        .method("GET")
        .uri("https://app.example.com/")
        .body(())
        .unwrap();
    let header = request_header(&request).expect("the request converts");

    assert!(!request_has_body(&header));
}

/// A request with a `Content-Length` has a body.
#[test]
fn a_request_with_a_content_length_has_a_body() {
    let request = http::Request::builder()
        .method("POST")
        .uri("https://app.example.com/upload")
        .header("content-length", "42")
        .body(())
        .unwrap();
    let header = request_header(&request).expect("the request converts");

    assert!(request_has_body(&header));
}
