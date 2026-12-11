use super::*;

#[test]
fn an_endpoint_of_the_dash_api_is_built_from_its_base() {
    let endpoint = endpoint("https://dash.example.com/api/v1/", "join").expect("the url parses");
    assert_eq!(
        endpoint.url.as_str(),
        "https://dash.example.com/api/v1/join"
    );
    assert_eq!(endpoint.target, "/api/v1/join");
}

#[test]
fn a_base_without_a_trailing_slash_still_resolves_to_a_child() {
    // `Url::join` would replace the last segment of a base
    // without a slash — the node would end up at `/api/join`.
    let endpoint = endpoint("https://dash.example.com/api/v1", "join").expect("the url parses");
    assert_eq!(
        endpoint.url.as_str(),
        "https://dash.example.com/api/v1/join"
    );
    assert_eq!(endpoint.target, "/api/v1/join");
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
