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

/// A gateway with an empty database.
async fn test_app() -> (Arc<App>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app = Arc::new(
        App::new(
            db_path.to_str().expect("utf8"),
            pangolin_core::Config::default(),
            pangolin_core::CertManager::default(),
        )
        .expect("App::new"),
    );
    (app, dir)
}

/// The settings the channel is running on.
fn running_on() -> ChannelConfig {
    ChannelConfig {
        node_key: "the-node-key".into(),
        access_token: "the-access-token".into(),
        dash_api: "https://dash.example.com/".into(),
        // The channel only runs on a cluster node (issue #371).
        is_cluster: true,
    }
}

/// Write the row the channel is running on.
///
/// The write runs on the blocking pool (issue #254) — a test takes
/// the same rule as a route.
async fn seed(app: &Arc<App>, dash_api: &str) {
    let dash_api = dash_api.to_string();
    app.with_db_res(move |db| {
        pangolin_core::db::upsert_api_config(
            db,
            &pangolin_core::db::ApiConfigRow {
                id: 1,
                node_key: "the-node-key".into(),
                access_token: "the-access-token".into(),
                dash_api: dash_api.clone(),
                // The node dials the dashboard, so it is a cluster node
                // (issue #371).
                is_cluster: true,
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        )
    })
    .await
    .expect("the row is seeded");
}

/// The wait ends at once when the settings change (issue #368).
///
/// The operator saves a new address while the channel is sitting out
/// a backoff: the wait must not make them wait for it.
#[tokio::test]
async fn the_wait_ends_at_once_when_the_settings_change() {
    let (app, _dir) = test_app().await;
    seed(&app, "https://dash.example.com/").await;

    // The operator points the node somewhere else.
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            None,
            None,
            Some("https://other.example.com/"),
            None,
        )
    })
    .await
    .expect("the operator saves the new address");
    // The admin UI wakes the channel after it wrote the row.
    app.notify_dashboard_changed();

    let client = DashboardClient::new(app.clone(), api::protocol::signature::dashboard_key())
        .expect("the outbound client");
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        client.wait_for_a_change(
            &running_on(),
            Duration::from_secs(30),
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("the wait ends");
    assert_eq!(outcome, Wait::Changed);
}

/// A wake that changes nothing does not end the wait (issue #368).
///
/// The signal carries no payload: a stale permit must not turn the
/// backoff into a hot loop.
#[tokio::test]
async fn a_wake_that_changes_nothing_does_not_end_the_wait() {
    let (app, _dir) = test_app().await;
    seed(&app, "https://dash.example.com/").await;

    // A signal that arrives when nothing changed.
    app.notify_dashboard_changed();

    let client = DashboardClient::new(app.clone(), api::protocol::signature::dashboard_key())
        .expect("the outbound client");
    let outcome = tokio::time::timeout(
        Duration::from_millis(500),
        client.wait_for_a_change(
            &running_on(),
            Duration::from_secs(30),
            &CancellationToken::new(),
        ),
    )
    .await;
    assert!(
        outcome.is_err(),
        "a wake that changes nothing must not end the wait"
    );
}
