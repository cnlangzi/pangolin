use super::*;

const NODE_KEY: &str = "the-node-key";

fn client() -> NodeClient {
    NodeClient::new(NODE_KEY).expect("the node key is usable")
}

#[test]
fn a_request_carries_the_three_credentials() {
    let req = client().get("/api/v1/connect");
    assert_eq!(req.headers.len(), 3, "{:?}", req.headers);
    assert_eq!(
        req.headers.get(HEADER_AUTHORIZATION).unwrap(),
        "Bearer the-node-key"
    );
    assert!(req.headers.get(HEADER_NODE_TS).is_some());
    assert!(req.headers.get(HEADER_NODE_NONCE).is_some());
}

#[test]
fn a_request_carries_no_signature() {
    // The node key travels as the bearer credential (issue #366): a
    // signature under the same key would say nothing the bearer does
    // not, and the header is gone from the protocol.
    let req = client().get("/api/v1/connect");
    assert!(
        req.headers.get("x-pangolin-node-sig").is_none(),
        "the node signs nothing any more: {:?}",
        req.headers
    );
}

#[test]
fn the_node_key_is_the_bearer_credential() {
    let req = client().get("/api/v1/connect");
    assert_eq!(client().node_key(), NODE_KEY);
    assert_eq!(
        req.headers
            .get(HEADER_AUTHORIZATION)
            .unwrap()
            .to_str()
            .unwrap(),
        "Bearer the-node-key"
    );
}

#[test]
fn a_node_key_that_cannot_travel_in_a_header_is_refused() {
    // A node key with a space, a control character or a non-ASCII
    // character cannot go into the `Authorization` header: the
    // channel would die on its first request.
    for key in ["the key", "the\nkey", "tökén", ""] {
        assert!(
            NodeClient::new(key).is_err(),
            "the node key {key:?} must be refused"
        );
    }
    assert!(NodeClient::new("the-node-key").is_ok());
}

#[test]
fn two_requests_carry_two_nonces() {
    let a = client().get("/api/v1/connect");
    let b = client().get("/api/v1/connect");
    assert_ne!(
        a.headers.get(HEADER_NODE_NONCE),
        b.headers.get(HEADER_NODE_NONCE)
    );
}

#[test]
fn a_request_carries_its_own_body() {
    let req = client().post("/api/v1/result", b"{\"id\":\"c-1\"}");
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/api/v1/result");
    assert_eq!(req.body, b"{\"id\":\"c-1\"}");
    assert_eq!(req.headers.len(), 3);
}
