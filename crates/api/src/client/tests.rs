use super::*;

const TOKEN: &str = "the-shared-token";

fn client() -> NodeClient {
    NodeClient::new(TOKEN).expect("the token is usable")
}

#[test]
fn a_signed_request_carries_the_four_credentials() {
    let req = client().get("/api/v1/join");
    assert_eq!(req.headers.len(), 4);
    assert_eq!(
        req.headers.get(HEADER_AUTHORIZATION).unwrap(),
        "Bearer the-shared-token"
    );
    assert!(req.headers.get(HEADER_NODE_TS).is_some());
    assert!(req.headers.get(HEADER_NODE_NONCE).is_some());
    assert!(req.headers.get(HEADER_NODE_SIG).is_some());
}

#[test]
fn a_signed_request_is_accepted_by_the_dashboard_side() {
    let req = client().get("/api/v1/join");
    let now = crate::protocol::now_secs();
    assert!(verify_node_request(&req.headers, "GET", "/api/v1/join", b"", TOKEN, now).is_ok());
}

#[test]
fn a_request_signed_with_another_token_is_refused() {
    let req = client().get("/api/v1/join");
    let now = crate::protocol::now_secs();
    let err = verify_node_request(
        &req.headers,
        "GET",
        "/api/v1/join",
        b"",
        "another-token",
        now,
    )
    .expect_err("the request is refused");
    assert_eq!(err.code, codes::INVALID_TOKEN);
}

#[test]
fn a_tampered_path_is_refused() {
    let req = client().get("/api/v1/join");
    let now = crate::protocol::now_secs();
    let err = verify_node_request(&req.headers, "GET", "/api/v1/report", b"", TOKEN, now)
        .expect_err("the request is refused");
    assert_eq!(err.code, codes::INVALID_SIGNATURE);
}

#[test]
fn a_tampered_body_is_refused() {
    let req = client().post("/api/v1/report", b"{}");
    let now = crate::protocol::now_secs();
    let err = verify_node_request(
        &req.headers,
        "POST",
        "/api/v1/report",
        b"{\"id\":\"c-1\"}",
        TOKEN,
        now,
    )
    .expect_err("the request is refused");
    assert_eq!(err.code, codes::INVALID_SIGNATURE);
}

#[test]
fn a_request_without_the_credentials_is_malformed() {
    let req = client().get("/api/v1/join");
    let now = crate::protocol::now_secs();
    let mut headers = req.headers.clone();
    headers.remove(HEADER_NODE_SIG);
    let err = verify_node_request(&headers, "GET", "/api/v1/join", b"", TOKEN, now)
        .expect_err("the request is refused");
    assert_eq!(err.status, 400);
    assert_eq!(err.code, codes::MALFORMED_REQUEST);
}

#[test]
fn a_timestamp_outside_the_window_is_refused() {
    let req = client().signed_request(
        "GET",
        "/api/v1/join",
        b"",
        crate::protocol::now_secs() - 301,
        &NodeClient::nonce(),
    );
    let now = crate::protocol::now_secs();
    let err = verify_node_request(&req.headers, "GET", "/api/v1/join", b"", TOKEN, now)
        .expect_err("the request is refused");
    assert_eq!(err.status, 401);
    assert_eq!(err.code, codes::TIMESTAMP_OUT_OF_WINDOW);
}

#[test]
fn a_token_that_cannot_travel_in_a_header_is_refused() {
    // A token with a space, a control character or a non-ASCII
    // character cannot go into the `Authorization` header: the
    // channel would die on its first request.
    for token in ["the token", "the\ntoken", "tökén", ""] {
        assert!(
            NodeClient::new(token).is_err(),
            "the token {token:?} must be refused"
        );
    }
    assert!(NodeClient::new("the-token").is_ok());
}

#[test]
fn two_requests_carry_two_nonces() {
    let a = client().get("/api/v1/join");
    let b = client().get("/api/v1/join");
    assert_ne!(
        a.headers.get(HEADER_NODE_NONCE),
        b.headers.get(HEADER_NODE_NONCE)
    );
}
