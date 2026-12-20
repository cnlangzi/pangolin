//! The outbound dashboard channel — the end-to-end suite (issue #262,
//! reworked by issue #366).
//!
//! The node dials **out** to the dashboard: it opens an SSE
//! subscription, executes the commands that arrive on it and reports
//! every result back over an HTTP POST. This suite drives a **real
//! outbound client** against a **mock dashboard**
//! ([`crate::mock_dashboard`]) — the whole path: the handshake, the
//! SSE frames, the router and the result.
//!
//! The dashboard's Ed25519 signature is verified by the **mock**
//! verifier (issue #262, R9): the suite never touches a real key
//! pair, and the production key stays out of the test run.
//!
//! The dashboard is unreachable in one test — a real gateway is
//! started with a dash API that points at a closed port, and the
//! gateway has to keep proxying (issue #262, R16).

use std::sync::Arc;
use std::time::Duration;

use crate::mock_dashboard::{Handshake, MockDashboard, Permit};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ngx::dashboard_client::DashboardClient;
use pangolin_core::{App, CertManager, CertProvider};
use tokio_util::sync::CancellationToken;

/// The organisation's access token — what a node presents to enrol
/// itself.
const ACCESS_TOKEN: &str = "the-e2e-access-token";

/// A node key the dashboard already knows.
const KNOWN_NODE_KEY: &str = "the-known-node-key";

/// How long a test waits for the node to answer.
const REPORT_TIMEOUT: Duration = Duration::from_secs(15);

/// A running node: the gateway's state and the outbound client.
struct Node {
    app: Arc<App>,
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
    _dir: tempfile::TempDir,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.handle.abort();
    }
}

/// Start a node that dials `dash_api`.
///
/// `node_key` is the node's own credential and `access_token` the
/// organisation's enrolment token. An empty node key and an empty
/// access token mean "the node has nothing to dial with".
async fn start_node(dash_api: &str, node_key: &str, access_token: &str) -> Node {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("pangolin.db");
    // The log directories point into the tempdir — the default ones
    // are relative to the working directory, and a test must not write
    // into the repository.
    let mut config = pangolin_core::Config::default();
    config.log.bot.dir = dir.path().join("logs/bots");
    config.log.bot.cache_dir = dir.path().join("logs/bots/cache");
    config.log.referer.dir = dir.path().join("logs/referers");
    // The certificate directory points into the tempdir: the default
    // one is relative ("./certs"), and a test must not write into the
    // repository.
    let cert_manager = CertManager::new(
        dir.path().join("certs"),
        None,
        "https://acme-v02.api.letsencrypt.org/directory".to_string(),
        14,
        6,
        "ecdsa".to_string(),
    );
    let app = Arc::new(
        App::new(db_path.to_str().expect("utf8"), config, cert_manager).expect("App::new"),
    );
    {
        let db = app.db.lock().await;
        pangolin_core::db::upsert_api_config(
            &db,
            &pangolin_core::db::ApiConfigRow {
                id: 1,
                node_key: node_key.into(),
                access_token: access_token.into(),
                dash_api: dash_api.into(),
                // The node dials the dashboard, so it is a cluster
                // node (issue #371).
                is_cluster: true,
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        )
        .expect("seed the api_config row");
    }

    let client = DashboardClient::new(app.clone(), api::protocol::signature::dashboard_key())
        .expect("the outbound client");
    let shutdown = CancellationToken::new();
    let handle = {
        let shutdown = shutdown.clone();
        tokio::spawn(async move { client.run(shutdown).await })
    };

    Node {
        app,
        shutdown,
        handle,
        _dir: dir,
    }
}

/// Decode the body of a result.
fn decode_body(report: &serde_json::Value) -> Vec<u8> {
    let encoded = report["body"].as_str().expect("the body is base64");
    BASE64.decode(encoded).expect("the body is base64")
}

/// The SSE parser reads a command frame out of one chunk.
#[test]
fn the_sse_parser_reads_a_command_frame() {
    let mut parser = ngx::sse_client::SseParser::new();
    let frames = parser.push(b"data: {\"id\":\"c-1\"}\n\n");
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0].data, "{\"id\":\"c-1\"}");
}

/// A frame that is not a command is not executed.
///
/// The dashboard's own control traffic must not be run as an API
/// request — the node only executes the frames it is told to.
#[tokio::test]
async fn a_frame_that_is_not_a_command_is_not_executed() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let _node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    dashboard
        .send_frame(
            "keepalive",
            "{\"id\":\"c-12\",\"method\":\"GET\",\"path\":\"/api/v1/sites\"}",
        )
        .await;
    assert!(
        dashboard
            .wait_for_result(Duration::from_secs(3))
            .await
            .is_none(),
        "a frame that is not a command must not be executed"
    );
}

/// An answer that does not fit in a report is reported as an error.
///
/// The raw log of a busy day is bigger than a report may carry. The
/// dashboard has to learn that the command failed — not wait for an
/// answer that never comes.
#[tokio::test]
async fn an_answer_that_does_not_fit_is_reported_as_an_error() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    // A bot log bigger than a report may carry.
    let dir = node.app.config.log.bot.dir.clone();
    std::fs::create_dir_all(&dir).expect("mkdir the bot log dir");
    let date = chrono::Utc::now().date_naive();
    let path = pangolin_core::bot_log::file_path_for(&dir, date);
    std::fs::write(&path, vec![b'x'; 2 * 1024 * 1024]).expect("write the log file");

    let path = format!("/api/v1/logs/bot/raw?date={}", date.format("%Y-%m-%d"));
    dashboard.send_get("c-11", &path).await;
    let report = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");

    assert_eq!(report["id"], "c-11");
    assert_eq!(report["status"], 413, "{report}");
    let body = decode_body(&report);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("the body is json");
    assert_eq!(json["error"]["code"], "result_too_large");
}

/// A tun read carries the four `last_error*` keys (issue #285, R14).
///
/// They are always there — `null` for a tun the gateway never refused
/// — and the token still never is.
#[tokio::test]
async fn a_tun_read_carries_the_last_error_keys() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;
    {
        let db = node.app.db.lock().await;
        pangolin_core::db::upsert_tun(
            &db,
            &pangolin_core::types::Tun {
                name: "office".into(),
                token: Some("the-tun-token".into()),
                token_hash: None,
                enabled: true,
                online: false,
                registered_at: None,
                last_seen_at: None,
                expires_at: None,
                last_error: None,
                last_error_kind: None,
                last_error_at: None,
                last_error_transport: None,
            },
        )
        .expect("seed the tun");
        assert!(
            pangolin_core::db::set_tun_last_error(
                &db,
                "office",
                pangolin_core::types::TunErrorKind::TokenMismatch,
                "the tunnel node presented a token that does not match the stored one",
                "quic",
            )
            .expect("record the error")
        );
    }

    dashboard.send_get("c-14", "/api/v1/tun/office").await;
    let report = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");

    assert_eq!(report["id"], "c-14");
    assert_eq!(report["status"], 200, "{report}");
    let body = decode_body(&report);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("the body is json");
    assert_eq!(json["last_error_kind"], "token_mismatch", "{json}");
    assert_eq!(
        json["last_error"],
        "the tunnel node presented a token that does not match the stored one"
    );
    assert_eq!(json["last_error_transport"], "quic");
    assert!(json["last_error_at"].is_string(), "{json}");
    let body = String::from_utf8_lossy(&body);
    assert!(!body.contains("the-tun-token"), "{body}");
}

/// The node subscribes and executes the command the dashboard sends.
#[tokio::test]
async fn the_node_executes_a_command_the_dashboard_sends() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let _node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    dashboard.send_get("c-1", "/api/v1/sites").await;
    let report = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");

    assert_eq!(report["id"], "c-1");
    assert_eq!(report["status"], 200);
    let body = decode_body(&report);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("the body is json");
    assert_eq!(json, serde_json::json!([]));
}

/// A command with a query string answers with the page it asked for.
///
/// The paging parameters are part of the request target, and the
/// target is what the node signs — so a paged read travels down the
/// channel without a change of the protocol.
#[tokio::test]
async fn a_paged_command_answers_with_the_page_it_asked_for() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    // Two sites, so a page of one is not the whole list.
    {
        let db = node.app.db.lock().await;
        let now = chrono::Utc::now().to_rfc3339();
        for name in ["first", "second"] {
            db.execute(
                "INSERT INTO sites (name, backend, enabled, host_mode, host_custom, created_at, updated_at)
                 VALUES (?1, 'http://127.0.0.1:9999', 1, 'passthrough', NULL, ?2, ?2)",
                rusqlite::params![name, now],
            )
            .expect("insert the site");
        }
    }

    dashboard
        .send_get("c-13", "/api/v1/sites?limit=1&offset=1")
        .await;
    let report = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");

    assert_eq!(report["id"], "c-13");
    assert_eq!(report["status"], 200, "{report}");
    let body = decode_body(&report);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("the body is json");
    assert_eq!(json.as_array().map(|a| a.len()), Some(1), "{json}");
    assert_eq!(json[0]["name"], "second", "{json}");
}

/// A write command is executed and its result reported.
#[tokio::test]
async fn the_node_executes_a_write_command() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    dashboard
        .send_command(serde_json::json!({
            "id": "c-2",
            "method": "POST",
            "path": "/api/v1/sites",
            "body": { "name": "e2e-site", "backend": "http://127.0.0.1:9999" },
        }))
        .await;
    let report = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");

    assert_eq!(report["id"], "c-2");
    assert_eq!(report["status"], 201);
    let body = decode_body(&report);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("the body is json");
    assert_eq!(json["name"], "e2e-site");

    // The site is really in the database — the command ran against
    // the node's own state.
    let db = node.app.db.lock().await;
    let sites = pangolin_core::db::list_sites(&db).expect("the sites");
    assert!(
        sites.iter().any(|s| s.name == "e2e-site"),
        "the site has to be in the database"
    );
}

/// A command for a resource that does not exist is answered with the
/// error envelope — and the node reports it like any other result.
#[tokio::test]
async fn the_node_reports_the_error_of_a_failing_command() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let _node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    dashboard.send_get("c-3", "/api/v1/sites/nope").await;
    let report = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");

    assert_eq!(report["status"], 404);
    let body = decode_body(&report);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("the body is json");
    assert_eq!(json["error"]["code"], "site_not_found");
}

/// The node rejects a connect answer that echoes a different nonce.
///
/// The regression this pins: a man in the middle that answers the
/// `connect` request with its own nonce must not get a command
/// executed on the node.
#[tokio::test]
async fn the_node_rejects_a_connect_response_with_a_wrong_nonce() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.set_handshake(Handshake::WrongNonce).await;
    let _node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    dashboard.send_get("c-4", "/api/v1/sites").await;
    assert!(
        dashboard
            .wait_for_result(Duration::from_secs(3))
            .await
            .is_none(),
        "the node must not execute a command on a handshake it refused"
    );
}

/// The node rejects a connect answer whose timestamp is outside
/// the window.
#[tokio::test]
async fn the_node_rejects_a_connect_response_outside_the_timestamp_window() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.set_handshake(Handshake::StaleTimestamp).await;
    let _node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    dashboard.send_get("c-5", "/api/v1/sites").await;
    assert!(
        dashboard
            .wait_for_result(Duration::from_secs(3))
            .await
            .is_none(),
        "the node must not execute a command on a handshake it refused"
    );
}

/// The node rejects a connect answer whose signature does not verify.
#[tokio::test]
async fn the_node_rejects_a_connect_response_with_a_bad_signature() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.set_handshake(Handshake::BadSignature).await;
    let _node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    dashboard.send_get("c-6", "/api/v1/sites").await;
    assert!(
        dashboard
            .wait_for_result(Duration::from_secs(3))
            .await
            .is_none(),
        "the node must not execute a command on a handshake it refused"
    );
}

/// The node does not dial the dashboard without a credential.
///
/// A gateway that was never configured — no access token, no node key
/// — reaches out to nothing and the proxy keeps serving (issue #262,
/// R13; issue #366, R12).
#[tokio::test]
async fn the_node_does_not_dial_without_a_credential() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", "").await;

    dashboard.send_get("c-7", "/api/v1/sites").await;
    assert!(
        dashboard
            .wait_for_result(Duration::from_secs(3))
            .await
            .is_none(),
        "a node without a credential must not dial"
    );
    assert_eq!(dashboard.connects(), 0, "the dashboard must not be called");
    assert!(
        !node.app.dashboard_status().state.is_online(),
        "the channel must not report itself online"
    );
}

/// The node enrols itself with the access token (issue #366).
///
/// The node holds no node key yet: it makes one, keeps it and
/// presents it with the access token. The dashboard registers it, and
/// the command round trip works.
#[tokio::test]
async fn the_node_enrols_itself_with_the_access_token() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    // The node connects at once — with the access token it was given.
    let connected = wait_for(|| dashboard.connects() >= 1, Duration::from_secs(10)).await;
    assert!(connected, "the node has to connect at once");

    // The node made a key and stored it.
    let key = {
        let db = node.app.db.lock().await;
        pangolin_core::db::get_api_config(&db)
            .expect("the row")
            .expect("the row exists")
            .node_key
    };
    assert_eq!(
        key.len(),
        43,
        "the node key is 43 base64url characters: {key}"
    );

    // The connect request carried the access token and the node key.
    let headers = dashboard.connect_headers().await;
    let node_id = pangolin_core::node_id();
    assert_eq!(
        headers.get("authorization").and_then(|v| v.to_str().ok()),
        Some(format!("Bearer {key}").as_str()),
        "the node key is the bearer credential"
    );
    assert_eq!(
        headers
            .get("x-pangolin-access-token")
            .and_then(|v| v.to_str().ok()),
        Some(ACCESS_TOKEN),
        "the access token is presented on the connect request"
    );
    assert_eq!(
        headers
            .get("x-pangolin-node-hostname")
            .and_then(|v| v.to_str().ok()),
        Some(node_id.as_str()),
        "the hostname travels as readable information"
    );
    assert!(
        headers.get("x-pangolin-node-sig").is_none(),
        "the node signs nothing any more"
    );

    // And the round trip works.
    dashboard.send_get("c-20", "/api/v1/sites").await;
    let result = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");
    assert_eq!(result["id"], "c-20");
    assert_eq!(result["status"], 200, "{result}");
}

/// The result request carries the credentials and nothing else.
///
/// The access token belongs to the connect request, and the hostname
/// is not a credential at all (issue #366).
#[tokio::test]
async fn the_result_request_carries_no_access_token_and_no_hostname() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let _node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    dashboard.send_get("c-21", "/api/v1/sites").await;
    let result = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");
    assert_eq!(result["id"], "c-21");

    let headers = dashboard.result_headers().await;
    assert!(
        headers.get("x-pangolin-access-token").is_none(),
        "the access token must not ride along on a result: {headers:?}"
    );
    assert!(
        headers.get("x-pangolin-node-hostname").is_none(),
        "the hostname must not ride along on a result: {headers:?}"
    );
    assert!(
        headers.get("x-pangolin-node-sig").is_none(),
        "the node signs nothing any more: {headers:?}"
    );
    assert!(
        headers.get("authorization").is_some(),
        "the node key is the bearer credential: {headers:?}"
    );
}

/// The dashboard refuses a node key it does not know, and says so in
/// its own words.
///
/// The two refusals an operator has to act on differently get two
/// different sentences (issue #366, R14).
#[tokio::test]
async fn the_two_dashboard_refusals_are_told_apart() {
    // The node holds a key the dashboard does not know and presents
    // no access token: `invalid_token`.
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "an-unknown-node-key", "").await;
    let refused = wait_for(
        || {
            node.app
                .dashboard_status()
                .last_error
                .is_some_and(|e| e.contains("does not know this node key"))
        },
        Duration::from_secs(20),
    )
    .await;
    assert!(
        refused,
        "the node must say that the dashboard does not know its key: {:?}",
        node.app.dashboard_status().last_error
    );

    // The node presents a key the dashboard does not know **and** an
    // access token the dashboard does not know: `invalid_access_token`.
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "an-unknown-node-key", "a-wrong-token").await;
    let refused = wait_for(
        || {
            node.app
                .dashboard_status()
                .last_error
                .is_some_and(|e| e.contains("refused the access token"))
        },
        Duration::from_secs(20),
    )
    .await;
    assert!(
        refused,
        "the node must say that the access token was refused: {:?}",
        node.app.dashboard_status().last_error
    );
}

/// A node key the dashboard already knows is let through — the access
/// token is ignored.
///
/// This is the "the dashboard already knows this key" case: the node
/// presents a key the dashboard has on file, and the access token is
/// not even looked at (issue #366).
#[tokio::test]
async fn a_known_node_key_is_let_through() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.enroll(KNOWN_NODE_KEY).await;
    let _node = start_node(dashboard.base_url(), KNOWN_NODE_KEY, "").await;

    let connected = wait_for(|| dashboard.connects() >= 1, Duration::from_secs(10)).await;
    assert!(connected, "a known node key must be let through");
}

/// A dashboard that answers `401` and holds the body open must not
/// park the channel.
///
/// The node reads the refusal's error code out of the body — and
/// gives up on it after a few seconds rather than waiting for ever.
/// Without the bound the node would neither back off nor reconnect,
/// and a cancelled shutdown would not be seen (issue #366).
#[tokio::test]
async fn a_dashboard_that_holds_a_refusal_open_does_not_park_the_channel() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.hold_the_refusal(true).await;
    let _node = start_node(dashboard.base_url(), "an-unknown-node-key", "").await;

    // The node tries again — it did not get stuck on the first
    // refusal.
    let reconnected = wait_for(|| dashboard.connects() >= 2, Duration::from_secs(40)).await;
    assert!(
        reconnected,
        "the node has to back off and try again (connects: {})",
        dashboard.connects()
    );
}

/// An access token that cannot travel in a request header is refused
/// **by name**.
///
/// The settings page refuses one, but the database can be edited by
/// hand — and the operator has to learn which credential is wrong
/// (issue #366).
#[tokio::test]
async fn an_access_token_that_cannot_travel_in_a_header_is_refused_by_name() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", "a token with a space").await;

    let refused = wait_for(
        || {
            node.app
                .dashboard_status()
                .last_error
                .is_some_and(|e| e.contains("the access token cannot travel in a request header"))
        },
        Duration::from_secs(20),
    )
    .await;
    assert!(
        refused,
        "the node must name the access token: {:?}",
        node.app.dashboard_status().last_error
    );
    assert_eq!(
        dashboard.connects(),
        0,
        "the dashboard must not be called with a broken credential"
    );
}

/// The node reconnects after the subscription ends.
#[tokio::test]
async fn the_node_reconnects_after_the_subscription_ends() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let _node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    // Wait for the first subscription.
    let joined = wait_for(|| dashboard.connects() >= 1, Duration::from_secs(10)).await;
    assert!(joined, "the node has to subscribe at least once");

    dashboard.close_subscriptions().await;

    // The node comes back on its own — within the backoff window.
    let rejoined = wait_for(|| dashboard.connects() >= 2, Duration::from_secs(30)).await;
    assert!(
        rejoined,
        "the node has to reconnect after the subscription ended (connects: {})",
        dashboard.connects()
    );
}

/// A dashboard that accepts the connection and then says nothing must
/// not park the channel.
///
/// The connect request has a bound on its **headers**: without one,
/// the node would neither back off nor reconnect, and the operator
/// would watch a channel that is neither online nor offline
/// (issue #368).
#[tokio::test]
async fn a_dashboard_that_answers_never_does_not_park_the_channel() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.hold_the_connect(true).await;
    let node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    // The node gives up on the attempt — and says why.
    let failed = wait_for(
        || {
            node.app
                .dashboard_status()
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("accepted the connection"))
        },
        Duration::from_secs(40),
    )
    .await;
    assert!(
        failed,
        "the node must give up on the silent dashboard: {:?}",
        node.app.dashboard_status().last_error
    );

    // And it tries again.
    let reconnected = wait_for(|| dashboard.connects() >= 2, Duration::from_secs(30)).await;
    assert!(
        reconnected,
        "the node has to back off and try again (connects: {})",
        dashboard.connects()
    );
}

/// The node dials the new address at once when the operator changes
/// the settings.
///
/// The channel is sitting out a backoff, and the operator points it
/// somewhere else: the change must not wait out the backoff
/// (issue #368).
///
/// The row is written **without** a signal: the admin UI and the
/// channel are not always in the same process, and the poll is what
/// makes the change take effect then.
#[tokio::test]
async fn the_node_reconnects_at_once_when_the_settings_change() {
    // A dashboard that is not there: the node fails and backs off.
    let node = start_node("http://127.0.0.1:1/api/v1/", "", ACCESS_TOKEN).await;
    // Let the node fail a few times, so the backoff has grown.
    tokio::time::sleep(Duration::from_secs(3)).await;

    // The operator points the node at a dashboard that is there.
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    {
        let db = node.app.db.lock().await;
        pangolin_core::db::update_api_settings(&db, None, None, Some(dashboard.base_url()), None)
            .expect("the operator saves the new address");
    }

    let connected = wait_for(|| dashboard.connects() >= 1, Duration::from_secs(10)).await;
    assert!(
        connected,
        "the node must dial the new address at once (connects: {})",
        dashboard.connects()
    );
}

/// The node reconnects when the operator asks for it.
///
/// The "reconnect now" button: the channel may be sitting out a
/// backoff, and the operator wants the dial to happen without waiting
/// for it (issue #368).
#[tokio::test]
async fn the_node_reconnects_when_the_operator_asks_for_it() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    let joined = wait_for(|| dashboard.connects() >= 1, Duration::from_secs(10)).await;
    assert!(joined, "the node has to subscribe at least once");

    // The operator asks for a reconnect.
    node.app.request_dashboard_reconnect();

    let rejoined = wait_for(|| dashboard.connects() >= 2, Duration::from_secs(15)).await;
    assert!(
        rejoined,
        "the node must reconnect when the operator asks for it (connects: {})",
        dashboard.connects()
    );
}

/// The channel dials with the **new** key after a rotation.
///
/// The rotation is the one thing the operator may do with the node
/// key — and it has to take effect at once: the channel comes back
/// with the new bearer (issue #368).
#[tokio::test]
async fn the_channel_dials_with_the_rotated_node_key() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    let joined = wait_for(|| dashboard.connects() >= 1, Duration::from_secs(10)).await;
    assert!(joined, "the node has to subscribe at least once");

    // The operator rotates the node key.
    let rotated = pangolin_core::credential::generate_node_key();
    {
        let db = node.app.db.lock().await;
        pangolin_core::db::update_api_settings(&db, Some(&rotated), None, None, None)
            .expect("the operator rotates the key");
    }
    // The admin UI wakes the channel after it wrote the row.
    node.app.notify_dashboard_changed();

    let rejoined = wait_for(|| dashboard.connects() >= 2, Duration::from_secs(15)).await;
    assert!(
        rejoined,
        "the node must reconnect after the rotation (connects: {})",
        dashboard.connects()
    );
    let headers = dashboard.connect_headers().await;
    assert_eq!(
        headers.get("authorization").and_then(|v| v.to_str().ok()),
        Some(format!("Bearer {rotated}").as_str()),
        "the channel must present the new key"
    );
}

/// A command the dashboard retries is answered with a conflict the
/// second time — and the write of the first attempt is not undone.
///
/// The dashboard's timeout must not roll the node back: the create
/// happened, and the retry says so (issue #262, R17).
#[tokio::test]
async fn a_retried_create_returns_conflict_and_the_dashboard_treats_it_as_success() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    let node = start_node(dashboard.base_url(), "", ACCESS_TOKEN).await;

    let command = serde_json::json!({
        "id": "c-9",
        "method": "POST",
        "path": "/api/v1/sites",
        "body": { "name": "retried-site", "backend": "http://127.0.0.1:9999" },
    });
    dashboard.send_command(command.clone()).await;
    let first = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");
    assert_eq!(first["status"], 201, "{first}");

    // The dashboard did not see the answer and retries the command.
    dashboard.send_command(command).await;
    let second = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");
    assert_eq!(second["status"], 409, "{second}");
    assert_eq!(second["id"], "c-9");

    // The write of the first attempt is still there — the retry did
    // not undo it.
    let db = node.app.db.lock().await;
    let sites = pangolin_core::db::list_sites(&db).expect("the sites");
    assert!(
        sites.iter().any(|s| s.name == "retried-site"),
        "the site has to survive the retry"
    );
}

/// A dashboard that is unreachable does not affect the gateway's
/// forwarding.
///
/// The gateway is the **real binary** here: it has to keep proxying
/// while its dashboard channel is failing (issue #262, R16).
#[tokio::test]
async fn a_dashboard_outage_does_not_affect_forwarding() {
    use crate::harness::{InspectingBackend, NgxProcess, init_pangolin_db, raw_request};

    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = rusqlite::Connection::open(db_path).expect("open the database");
        // A dash API that points at a closed port: the channel fails
        // from the first attempt on.
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO api_config (id, node_key, access_token, dash_api, is_cluster, updated_at)
             VALUES (1, 'the-e2e-node-key', 'the-e2e-access-token',
                     'http://127.0.0.1:1/api/v1/', 1, ?1)",
            rusqlite::params![now],
        )
        .expect("seed the api_config row");
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO sites (name, backend, enabled, host_mode, host_custom, created_at, updated_at)
             VALUES ('direct-site', ?1, 1, 'passthrough', NULL, ?2, ?2)",
            rusqlite::params![format!("http://{backend_addr}"), now],
        )
        .expect("insert the site");
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO domains (domain, site_name, enabled, created_at) VALUES ('direct.test', 'direct-site', 1, ?1)",
            rusqlite::params![now],
        )
        .expect("insert the domain");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, body) = raw_request(&addr, "direct.test", "GET", "/api/echo", b"").await;
    assert_eq!(
        status, 200,
        "the gateway has to keep proxying while the dashboard is down (body={body:?})"
    );

    // The channel really was failing — the node could not reach the
    // dashboard it was told to dial.
    let log = ngx.log_string();
    assert!(
        log.contains("dashboard:"),
        "the dashboard channel has to report its failure:\n{log}"
    );
}

/// The node's outbound client refuses a dashboard whose certificate
/// no root store signs.
///
/// The client's roots are the **system's** certificate store (issue
/// #262, R18): a dashboard with a self-signed certificate is refused,
/// exactly like a provider range list served by one. There is no
/// "skip verification" path.
#[tokio::test]
async fn the_outbound_client_refuses_an_invalid_certificate() {
    use std::convert::Infallible;
    use std::sync::Arc;

    use bytes::Bytes;
    use http_body_util::Full;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tokio::net::TcpListener;

    // A certificate nobody signed.
    let cert_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("generate the self-signed certificate");
    let certs = vec![
        CertificateDer::from_pem_reader(cert_key.cert.pem().as_bytes())
            .expect("the certificate parses"),
    ];
    let key = PrivateKeyDer::from_pem_reader(cert_key.signing_key.serialize_pem().as_bytes())
        .expect("the key parses");
    let server_config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("the server config builds");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the TLS server");
    let port = listener.local_addr().expect("the local address").port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let service = service_fn(|_req| async {
                    Ok::<_, Infallible>(hyper::Response::new(Full::new(Bytes::from_static(b"ok"))))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });

    let client = ngx::http_client::build_stream_client().expect("the outbound client builds");
    let error = client
        .get(format!("https://localhost:{port}/"))
        .send()
        .await
        .expect_err("an untrusted certificate has to be refused");
    let message = format!("{error:?}");
    assert!(
        message.to_lowercase().contains("certificate"),
        "the refusal has to name the certificate: {message}"
    );
}

/// Wait until `condition` holds.
async fn wait_for<F: Fn() -> bool>(condition: F, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    condition()
}

// ── The certificate extension (issue #371) ───────────────────────────────

/// A self-signed certificate with the given name, generated on the
/// spot.
///
/// The node parses the blob with openssl, so the test generates a real
/// certificate rather than a PEM-looking string: a stub would not fail
/// when the parsing contract changes.
fn self_signed(domain: &str) -> String {
    use openssl::asn1::Asn1Time;
    use openssl::bn::{BigNum, MsbOption};
    use openssl::hash::MessageDigest;
    use openssl::nid::Nid;
    use openssl::x509::extension::SubjectAlternativeName;
    use openssl::x509::{X509, X509NameBuilder};

    let group = openssl::ec::EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).expect("curve");
    let ec_key = openssl::ec::EcKey::generate(&group).expect("ec key");
    let key_pem = String::from_utf8(ec_key.private_key_to_pem().expect("key pem")).expect("utf8");
    let pkey = openssl::pkey::PKey::from_ec_key(ec_key).expect("pkey");

    let mut builder = X509::builder().expect("builder");
    builder.set_version(2).expect("version");
    let mut name = X509NameBuilder::new().expect("name builder");
    name.append_entry_by_text("CN", domain).expect("cn");
    let name = name.build();
    builder.set_subject_name(&name).expect("subject");
    builder.set_issuer_name(&name).expect("issuer");
    builder.set_pubkey(&pkey).expect("pubkey");
    builder
        .set_not_before(&Asn1Time::days_from_now(0).expect("not before"))
        .expect("set not before");
    builder
        .set_not_after(&Asn1Time::days_from_now(365).expect("not after"))
        .expect("set not after");
    let mut serial = BigNum::new().expect("bn");
    serial
        .rand(64, MsbOption::MAYBE_ZERO, false)
        .expect("serial");
    builder
        .set_serial_number(&serial.to_asn1_integer().expect("serial integer"))
        .expect("set serial");
    let mut san = SubjectAlternativeName::new();
    san.dns(domain);
    let san = san.build(&builder.x509v3_context(None, None)).expect("san");
    builder.append_extension(san).expect("append san");
    builder.sign(&pkey, MessageDigest::sha256()).expect("sign");

    format!(
        "{}\n{}\n",
        key_pem.trim_end(),
        String::from_utf8(builder.build().to_pem().expect("cert pem"))
            .expect("utf8")
            .trim_end()
    )
}

/// A cluster node with a domain that has a valid certificate.
///
/// The blob is on disk and the row points at it — the node finds the
/// certificate valid and does not issue, which is what lets the test
/// drive the **permit** and the **publication** without an ACME
/// server.
async fn cluster_node_with_a_certificate(
    dashboard: &MockDashboard,
    domain: &str,
) -> (Arc<App>, std::path::PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = pangolin_core::Config::default();
    config.log.bot.dir = dir.path().join("logs/bots");
    config.log.bot.cache_dir = dir.path().join("logs/bots/cache");
    config.log.referer.dir = dir.path().join("logs/referers");
    config.acme.cert_dir = dir.path().join("certs").to_string_lossy().into_owned();
    // The ACME directory points at a closed port: the test drives the
    // **permit** and the **publication**, and the node must never
    // reach a real ACME server from a test.
    config.acme.acme_directory = "http://127.0.0.1:1/directory".to_string();
    // The certificate directory points into the tempdir: the default
    // one is relative ("./certs"), and a test must not write into the
    // repository.
    let cert_manager = CertManager::new(
        dir.path().join("certs"),
        None,
        "https://acme-v02.api.letsencrypt.org/directory".to_string(),
        14,
        6,
        "ecdsa".to_string(),
    );
    let app = Arc::new(
        App::new(
            dir.path().join("pangolin.db").to_str().expect("utf8"),
            config,
            cert_manager,
        )
        .expect("App::new"),
    );
    {
        let db = app.db.lock().await;
        pangolin_core::db::upsert_api_config(
            &db,
            &pangolin_core::db::ApiConfigRow {
                id: 1,
                node_key: KNOWN_NODE_KEY.into(),
                access_token: ACCESS_TOKEN.into(),
                dash_api: dashboard.base_url().into(),
                is_cluster: true,
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        )
        .expect("the row is seeded");
    }

    // The certificate: a real blob on disk and the row that points at
    // it.
    let cert_dir = app.cert_manager.cert_dir.clone();
    std::fs::create_dir_all(&cert_dir).expect("the cert dir");
    let blob = self_signed(domain);
    let path = cert_dir.join(domain);
    std::fs::write(&path, blob.as_bytes()).expect("the blob");

    {
        let db = app.db.lock().await;
        let now = chrono::Utc::now();
        pangolin_core::db::upsert_domain(
            &db,
            &pangolin_core::types::Domain {
                domain: domain.to_string(),
                site_name: "the-site".into(),
                enabled: true,
                auto_issue: true,
                dns_provider: None,
                challenge_kind: None,
                created_at: now,
            },
        )
        .expect("the domain row");
        pangolin_core::db::upsert_cert(
            &db,
            &pangolin_core::types::Cert {
                domain: domain.to_string(),
                cert_file: path.to_string_lossy().into_owned(),
                key_file: path.to_string_lossy().into_owned(),
                expires_at: Some(now + chrono::Duration::days(365)),
                created_at: now,
                sans: vec![domain.to_string()],
                source: "acme".into(),
                acme_dns_provider: None,
                acme_account_id: None,
                issued_at: now.timestamp(),
                status: pangolin_core::types::CertStatus::Issued,
                started_at: None,
                last_error: None,
                next_retry_at: None,
                error_class: None,
                attempt_count: 0,
                order_url: None,
            },
        )
        .expect("the certificate row");
    }
    // The temporary directory is returned with the node: dropping it
    // would take the certificate away from under the node's feet.
    (app, path, dir)
}

/// A cluster node that has no `domains` row for the name.
///
/// It can ask for a permit, but it cannot sign: the issuance fails
/// right after the permit — which is the window the permit
/// arbitration exists for (issue #371, R6).
async fn cluster_node_without_a_domain(
    dashboard: &MockDashboard,
) -> (Arc<App>, std::path::PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = pangolin_core::Config::default();
    config.log.bot.dir = dir.path().join("logs/bots");
    config.log.bot.cache_dir = dir.path().join("logs/bots/cache");
    config.log.referer.dir = dir.path().join("logs/referers");
    config.acme.acme_directory = "http://127.0.0.1:1/directory".to_string();
    let cert_manager = CertManager::new(
        dir.path().join("certs"),
        None,
        "http://127.0.0.1:1/directory".to_string(),
        14,
        6,
        "ecdsa".to_string(),
    );
    let app = Arc::new(
        App::new(
            dir.path().join("pangolin.db").to_str().expect("utf8"),
            config,
            cert_manager,
        )
        .expect("App::new"),
    );
    {
        let db = app.db.lock().await;
        pangolin_core::db::upsert_api_config(
            &db,
            &pangolin_core::db::ApiConfigRow {
                id: 1,
                node_key: KNOWN_NODE_KEY.into(),
                access_token: ACCESS_TOKEN.into(),
                dash_api: dashboard.base_url().into(),
                is_cluster: true,
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        )
        .expect("the row is seeded");
    }
    (app, dir.path().join("certs"), dir)
}

/// The cluster provider of a node.
fn cluster_provider(app: Arc<App>) -> Arc<ngx::cert_provider::NodeCertProvider> {
    let parsed_certs = Arc::new(ngx::cert_cache::ParsedCertCache::new());
    let acme = Arc::new(ngx::acme::AcmeState::empty(parsed_certs));
    let dash = Arc::new(
        ngx::dashboard_cert::DashboardCert::new(app.clone()).expect("the dashboard client"),
    );
    ngx::cert_provider::NodeCertProvider::new(app, acme, dash)
}

/// A granted permit lets the node finish and publish the certificate.
///
/// The node asks the dashboard for a permit **before** it issues; the
/// permit is granted, and the certificate it holds is published to the
/// dashboard's central store (issue #371, R5).
#[tokio::test]
async fn a_granted_permit_lets_the_node_publish_its_certificate() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.enroll(KNOWN_NODE_KEY).await;
    dashboard.set_permit(Permit::Granted).await;

    let (app, path, _dir) = cluster_node_with_a_certificate(&dashboard, "example.com").await;
    assert!(path.exists(), "the certificate must be on disk: {path:?}");
    let provider = cluster_provider(app.clone());

    let outcome = provider
        .ensure_cert("example.com")
        .await
        .expect("the attempt finishes");
    assert!(
        !outcome.issued(),
        "the certificate was already valid: {outcome:?}"
    );

    // The permit was asked for — with the certificate's identifier.
    let permits = dashboard.permits().await;
    assert_eq!(permits.len(), 1, "{permits:?}");
    assert_eq!(permits[0].0, "example.com");
    assert!(permits[0].1, "the permit must be granted: {permits:?}");

    // The certificate was published to the central store.
    let published = dashboard.published_certs().await;
    assert_eq!(published.len(), 1, "{published:?}");
    assert_eq!(published[0].0, "example.com");
    assert!(
        published[0].1.contains("-----BEGIN CERTIFICATE-----"),
        "the PEM must be published: {}",
        published[0].1
    );
}

/// A refused permit stops the issuance — and the reason is visible.
///
/// The node does not decide whether it may issue: the dashboard does.
/// A refusal is not an error, it is a decision (issue #371, R5).
#[tokio::test]
async fn a_refused_permit_stops_the_issuance() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.enroll(KNOWN_NODE_KEY).await;
    dashboard.set_permit(Permit::HeldByOther).await;

    let (app, path, _dir) = cluster_node_with_a_certificate(&dashboard, "example.com").await;
    assert!(path.exists(), "the certificate must be on disk: {path:?}");
    let provider = cluster_provider(app.clone());

    let outcome = provider
        .ensure_cert("example.com")
        .await
        .expect("the attempt finishes");
    let reason = outcome.reason().expect("the attempt was skipped");
    assert!(
        reason.contains("gw-02"),
        "the holder must be named: {reason}"
    );

    // Nothing was published: the node did not issue.
    assert!(
        dashboard.published_certs().await.is_empty(),
        "a refused permit must not publish anything"
    );
}

/// The node publishes the challenges it answers, and pulls the ones
/// its peers published (issue #371, R9 and R10).
#[tokio::test]
async fn the_node_publishes_and_pulls_its_challenges() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.enroll(KNOWN_NODE_KEY).await;

    let (app, _path, _dir) = cluster_node_with_a_certificate(&dashboard, "example.com").await;
    let provider = cluster_provider(app.clone());

    // The dashboard published a challenge of the issuer's node.
    dashboard
        .publish_challenge("the-peer-token", "the-peer-key-authorization")
        .await;

    // The node pulls it — its own file does not have it.
    let answer = provider
        .challenge_response("the-peer-token")
        .await
        .expect("the challenge is answered");
    assert_eq!(answer, "the-peer-key-authorization");

    // A challenge nobody published is not answered.
    assert!(
        provider
            .challenge_response("the-unknown-token")
            .await
            .is_none(),
        "an unknown challenge must not be answered"
    );
}

/// A standalone node does not dial the dashboard at all.
///
/// The node has credentials and a dashboard address, and it still does
/// not dial: the runtime mode is the node's product shape, and a
/// standalone node has no fleet (issue #371, R3).
#[tokio::test]
async fn a_standalone_node_does_not_dial_the_dashboard() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.enroll(KNOWN_NODE_KEY).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = pangolin_core::Config::default();
    config.log.bot.dir = dir.path().join("logs/bots");
    config.log.bot.cache_dir = dir.path().join("logs/bots/cache");
    config.log.referer.dir = dir.path().join("logs/referers");
    // The certificate directory points into the tempdir: the default
    // one is relative ("./certs"), and a test must not write into the
    // repository.
    let cert_manager = CertManager::new(
        dir.path().join("certs"),
        None,
        "https://acme-v02.api.letsencrypt.org/directory".to_string(),
        14,
        6,
        "ecdsa".to_string(),
    );
    let app = Arc::new(
        App::new(
            dir.path().join("pangolin.db").to_str().expect("utf8"),
            config,
            cert_manager,
        )
        .expect("App::new"),
    );
    {
        let db = app.db.lock().await;
        pangolin_core::db::upsert_api_config(
            &db,
            &pangolin_core::db::ApiConfigRow {
                id: 1,
                node_key: KNOWN_NODE_KEY.into(),
                access_token: ACCESS_TOKEN.into(),
                dash_api: dashboard.base_url().into(),
                // The node is a standalone node — and it does not dial.
                is_cluster: false,
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        )
        .expect("the row is seeded");
    }

    let client = ngx::dashboard_client::DashboardClient::new(
        app.clone(),
        api::protocol::signature::dashboard_key(),
    )
    .expect("the outbound client");
    let shutdown = CancellationToken::new();
    let handle = {
        let shutdown = shutdown.clone();
        tokio::spawn(async move { client.run(shutdown).await })
    };

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        dashboard.connects(),
        0,
        "a standalone node must not dial the dashboard"
    );

    shutdown.cancel();
    handle.abort();
}

/// One permit per identifier: the second applicant is refused.
///
/// The dashboard holds the identifier while the permit is live, and
/// the issuance's result releases it (issue #371, R6).
///
/// The first applicant here **fails** to issue — it has no `domains`
/// row for the name — so it never publishes a result and the
/// identifier stays held. That is the window the arbitration exists
/// for: the issuer took the permit and did not deliver.
#[tokio::test]
async fn only_one_node_gets_the_permit_for_an_identifier() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.enroll(KNOWN_NODE_KEY).await;
    dashboard.set_permit(Permit::Granted).await;

    // The first applicant takes the permit — and then cannot sign.
    let (app, _path, _dir) = cluster_node_without_a_domain(&dashboard).await;
    let provider = cluster_provider(app.clone());
    let first = provider.ensure_cert("example.com").await;
    assert!(
        first.is_err(),
        "the issuance cannot succeed without a domain row: {first:?}"
    );

    // The second one is refused: the identifier is held.
    let (app, _path, _dir) = cluster_node_without_a_domain(&dashboard).await;
    let provider = cluster_provider(app.clone());
    let second = provider
        .ensure_cert("example.com")
        .await
        .expect("the second attempt");
    let reason = second.reason().expect("the second attempt was refused");
    assert!(
        reason.contains("gw-01"),
        "the holder must be named: {reason}"
    );

    // The permits the dashboard saw.
    let permits = dashboard.permits().await;
    assert_eq!(permits.len(), 2, "{permits:?}");
    assert!(
        permits[0].1,
        "the first permit must be granted: {permits:?}"
    );
    assert!(
        !permits[1].1,
        "the second permit must be refused: {permits:?}"
    );
}

/// The dashboard hands a certificate down and the node installs it.
///
/// The installation is a **command frame** down the subscription — the
/// node has no inbound management port (issue #371, R7).
#[tokio::test]
async fn a_certificate_the_dashboard_hands_down_is_installed() {
    let dashboard = MockDashboard::start(ACCESS_TOKEN).await;
    dashboard.enroll(KNOWN_NODE_KEY).await;

    // A node with the channel up and the certificate provider
    // installed — the peer of the issuer.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = pangolin_core::Config::default();
    config.log.bot.dir = dir.path().join("logs/bots");
    config.log.bot.cache_dir = dir.path().join("logs/bots/cache");
    config.log.referer.dir = dir.path().join("logs/referers");
    config.acme.acme_directory = "http://127.0.0.1:1/directory".to_string();
    let cert_manager = CertManager::new(
        dir.path().join("certs"),
        None,
        "http://127.0.0.1:1/directory".to_string(),
        14,
        6,
        "ecdsa".to_string(),
    );
    let app = Arc::new(
        App::new(
            dir.path().join("pangolin.db").to_str().expect("utf8"),
            config,
            cert_manager,
        )
        .expect("App::new"),
    );
    {
        let db = app.db.lock().await;
        pangolin_core::db::upsert_api_config(
            &db,
            &pangolin_core::db::ApiConfigRow {
                id: 1,
                node_key: KNOWN_NODE_KEY.into(),
                access_token: ACCESS_TOKEN.into(),
                dash_api: dashboard.base_url().into(),
                is_cluster: true,
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        )
        .expect("the row is seeded");
    }
    // The certificate provider of the node: the API's `PUT` handler
    // dispatches through it.
    let provider = cluster_provider(app.clone());
    app.set_cert_provider(provider).await;

    let client = DashboardClient::new(app.clone(), api::protocol::signature::dashboard_key())
        .expect("the outbound client");
    let shutdown = CancellationToken::new();
    let handle = {
        let shutdown = shutdown.clone();
        tokio::spawn(async move { client.run(shutdown).await })
    };

    // The dashboard hands the certificate down.
    let blob = self_signed("example.com");
    dashboard
        .send_command(serde_json::json!({
            "id": "c-cert",
            "method": "PUT",
            "path": "/api/v1/certs/example.com",
            "body": { "blob": blob },
        }))
        .await;
    let report = dashboard
        .wait_for_result(REPORT_TIMEOUT)
        .await
        .expect("the node reports the result");
    assert_eq!(report["id"], "c-cert");
    assert_eq!(report["status"], 200, "{report}");

    // The node holds the certificate, and it came from the central
    // store.
    let row = app
        .with_db_or(|db| pangolin_core::db::get_cert(db, "example.com").unwrap_or(None))
        .await
        .expect("the row is there");
    assert_eq!(row.source, "central", "the row must be filed as central");
    assert_eq!(row.status, pangolin_core::types::CertStatus::Issued);
    assert_eq!(row.sans, vec!["example.com".to_string()]);

    // And the blob on disk is the one the dashboard sent.
    let on_disk = tokio::fs::read_to_string(&row.cert_file)
        .await
        .expect("the blob");
    assert_eq!(on_disk, blob, "the blob must be the one that was sent");

    shutdown.cancel();
    handle.abort();
}
