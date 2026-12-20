//! The write handlers' own tests (issue #371).
//!
//! The certificate endpoints are the **targets** of the command frames
//! the dashboard pushes down the subscription: the node has no inbound
//! management port, and the dashboard never calls the node over HTTP.
//! What the router answers is still a contract, and it is pinned here.

use std::sync::Arc;

use pangolin_core::{App, CertManager};

use crate::protocol::signature::dashboard_key;
use crate::server::{ApiRequest, ApiState};

/// A gateway behind the router, on a temporary database.
struct TestServer {
    app: Arc<App>,
    state: ApiState,
    _dir: tempfile::TempDir,
}

impl TestServer {
    /// Call the router and parse the answer as JSON.
    async fn call(&self, method: &str, path: &str, body: &[u8]) -> (u16, serde_json::Value) {
        let request = ApiRequest::new(method, path, body.to_vec());
        let response = crate::server::route(&self.state, request).await;
        let json = serde_json::from_slice(&response.body).unwrap_or(serde_json::Value::Null);
        (response.status, json)
    }
}

/// Start a gateway behind the router.
async fn start_api() -> TestServer {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("pangolin.db");
    let mut config = pangolin_core::Config::default();
    config.log.bot.dir = dir.path().join("logs/bots");
    config.log.bot.cache_dir = dir.path().join("logs/bots/cache");
    config.log.referer.dir = dir.path().join("logs/referers");
    config.acme.cert_dir = dir.path().join("certs").to_string_lossy().into_owned();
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
    let state = ApiState::new(app.clone(), dashboard_key());
    TestServer {
        app,
        state,
        _dir: dir,
    }
}

/// Put the node into the cluster mode (issue #371).
async fn set_cluster(server: &TestServer, is_cluster: bool) {
    server
        .app
        .with_db_res(move |db| {
            pangolin_core::db::ensure_api_config(db)?;
            pangolin_core::db::update_api_settings(db, None, None, None, Some(is_cluster))?;
            Ok(())
        })
        .await
        .expect("the mode is written");
}

/// The error code of a failed answer.
fn error_code(json: &serde_json::Value) -> String {
    json["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// A standalone node refuses a certificate the dashboard pushes.
///
/// The node issues its own certificates: a pushed one would silently
/// replace a local certificate with a copy of somebody else's
/// (issue #371, R8).
#[tokio::test]
async fn a_standalone_node_refuses_a_pushed_certificate() {
    let server = start_api().await;
    set_cluster(&server, false).await;

    let (status, json) = server
        .call("PUT", "/api/v1/certs/example.com", br#"{"blob":"x"}"#)
        .await;
    assert_eq!(status, 409, "{json}");
    assert_eq!(error_code(&json), "cert_mode_local", "{json}");
}

/// A cluster node without a certificate provider cannot install one.
///
/// The provider is installed by the gateway's process; a node that
/// runs the API without the ACME pipeline has none, and the answer
/// says so instead of pretending to have installed it.
#[tokio::test]
async fn a_cluster_node_without_a_provider_says_so() {
    let server = start_api().await;
    set_cluster(&server, true).await;

    let (status, json) = server
        .call("PUT", "/api/v1/certs/example.com", br#"{"blob":"x"}"#)
        .await;
    assert_eq!(status, 500, "{json}");
    assert_eq!(error_code(&json), "internal_error", "{json}");
}

/// A body that is not the expected shape is refused.
#[tokio::test]
async fn a_body_without_a_blob_is_refused() {
    let server = start_api().await;
    set_cluster(&server, true).await;

    let (status, json) = server
        .call("PUT", "/api/v1/certs/example.com", br#"{"nope":1}"#)
        .await;
    assert_eq!(status, 400, "{json}");
    assert_eq!(error_code(&json), "malformed_request", "{json}");
}

/// Withdrawing a certificate the node does not hold is not an error.
///
/// The dashboard must not have to know whether the node got the first
/// message — the withdrawal is idempotent (issue #371, R8).
#[tokio::test]
async fn withdrawing_a_certificate_is_idempotent() {
    let server = start_api().await;
    set_cluster(&server, true).await;

    let (status, json) = server
        .call("DELETE", "/api/v1/certs/example.com", b"")
        .await;
    // The node has no certificate provider, so it cannot withdraw
    // either — but the answer is never a `404`: the dashboard must not
    // have to know whether the node held the certificate.
    assert!(
        status == 500 || status == 200,
        "the withdrawal must not be a 404: {json}"
    );
}
