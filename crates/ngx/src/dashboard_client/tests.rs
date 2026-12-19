use super::*;

#[test]
fn an_endpoint_of_the_dash_api_is_built_from_its_base() {
    let endpoint = endpoint("https://dash.example.com/api/v1/", "connect").expect("the url parses");
    assert_eq!(
        endpoint.url.as_str(),
        "https://dash.example.com/api/v1/connect"
    );
    assert_eq!(endpoint.target, "/api/v1/connect");
}

#[test]
fn a_base_without_a_trailing_slash_still_resolves_to_a_child() {
    // `Url::join` would replace the last segment of a base
    // without a slash — the node would end up at `/api/connect`.
    let endpoint = endpoint("https://dash.example.com/api/v1", "connect").expect("the url parses");
    assert_eq!(
        endpoint.url.as_str(),
        "https://dash.example.com/api/v1/connect"
    );
    assert_eq!(endpoint.target, "/api/v1/connect");
}

/// The generated node key is a value an `Authorization` header can
/// carry — 43 base64url characters, no padding.
#[test]
fn a_generated_node_key_is_a_header_safe_value() {
    let key = generate_node_key();
    assert_eq!(key.len(), 43, "{key}");
    assert!(
        pangolin_core::credential::is_valid_token(&key),
        "the node key has to travel in a header: {key}"
    );
    assert!(!key.contains('='), "base64url without padding: {key}");
    assert!(!key.contains('+'), "base64url, not base64: {key}");
    assert!(!key.contains('/'), "base64url, not base64: {key}");
}

/// Two generated node keys are two keys.
#[test]
fn two_generated_node_keys_differ() {
    assert_ne!(generate_node_key(), generate_node_key());
}

/// The channel dials a plain-HTTP address on any host (issue #366).
///
/// The address is the operator's to fill in: a self-hosted deployment
/// or a test environment has no certificate.
#[test]
fn a_plain_http_dash_api_is_dialed() {
    assert!(check_dash_api("http://dash.example.com/api/v1/").is_ok());
    assert!(check_dash_api("https://dash.example.com/api/v1/").is_ok());
}

/// A scheme that is neither http nor https is a typo, and a typo is
/// refused before the dial.
#[test]
fn a_dash_api_with_an_unsupported_scheme_is_refused() {
    assert!(check_dash_api("ftp://dash.example.com/api/v1/").is_err());
    assert!(check_dash_api("not a url").is_err());
}

/// The two refusals an operator has to act on differently get two
/// different sentences — and neither of them echoes the dashboard's
/// own message.
#[test]
fn the_two_refusals_are_told_apart() {
    let access = refusal_message(
        Some(codes::INVALID_ACCESS_TOKEN),
        reqwest::StatusCode::UNAUTHORIZED,
    );
    let token = refusal_message(
        Some(codes::INVALID_TOKEN),
        reqwest::StatusCode::UNAUTHORIZED,
    );
    assert_ne!(access, token);
    assert!(access.contains("access token"), "{access}");
    assert!(token.contains("node key"), "{token}");
}

/// A refusal the node cannot classify still says what happened.
#[test]
fn an_unclassifiable_refusal_names_the_status() {
    let message = refusal_message(Some("something_else"), reqwest::StatusCode::BAD_GATEWAY);
    assert!(message.contains("502"), "{message}");
    assert!(message.contains("something_else"), "{message}");
}

#[test]
fn the_backoff_grows_and_stays_inside_its_ceiling() {
    let mut backoff = Backoff::default();
    let mut seen = Vec::new();
    for _ in 0..12 {
        let delay = backoff.next();
        assert!(delay <= BACKOFF_MAX, "{delay:?}");
        assert!(delay >= BACKOFF_BASE / 2, "{delay:?}");
        seen.push(delay);
    }
    // The ceiling is reached and held.
    assert!(seen[11] >= BACKOFF_MAX / 2, "{seen:?}");
}

#[test]
fn the_backoff_is_reset_when_the_channel_comes_up() {
    let mut backoff = Backoff::default();
    backoff.next();
    backoff.next();
    backoff.reset();
    let delay = backoff.next();
    assert!(delay <= BACKOFF_BASE, "{delay:?}");
}
