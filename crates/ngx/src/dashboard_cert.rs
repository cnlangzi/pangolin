//! The node's four outbound certificate calls (issue #371).
//!
//! A cluster node does not hold the certificate material of the whole
//! fleet: it asks the dashboard for a **permit** before it issues,
//! publishes the result to the dashboard's central store, and pulls
//! the challenges of its peers. Those four calls are here.
//!
//! They travel the **same outbound channel** as the rest of the
//! protocol and carry the **same credentials**: the node key as the
//! bearer credential, the timestamp and the nonce. There is no new
//! authentication scheme and no new header — see `docs/apis/dash.md`.
//!
//! The node has **no inbound management port**: everything the
//! dashboard wants of the node travels down the subscription as a
//! command frame, and the node executes it with its own `/api/v1/`
//! routes.

use std::sync::Arc;

use api::client::NodeClient;
use pangolin_core::App;
use serde::{Deserialize, Serialize};

/// The endpoint a node asks for a permit at, relative to the dash API
/// base.
pub const PERMITS_PATH: &str = "certs/permits";

/// The endpoint a node publishes a certificate at, relative to the
/// dash API base.
pub const CERTS_PATH: &str = "certs";

/// The endpoint a node publishes an http-01 challenge at, relative to
/// the dash API base.
pub const CHALLENGES_PATH: &str = "certs/challenges";

/// The answer to a permit request.
///
/// The dashboard grants at most one permit per certificate identifier:
/// `granted` is the whole answer, the rest tells the node what to do
/// next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermitAnswer {
    /// Whether the node may issue the certificate.
    #[serde(default)]
    pub granted: bool,
    /// The permit's id — the dashboard's handle for it.
    #[serde(default)]
    pub permit_id: Option<String>,
    /// When the permit expires, RFC-3339.
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Why the permit was refused: `held_by_other`, `covered` or
    /// `not_issuer`.
    #[serde(default)]
    pub reason: Option<String>,
    /// Which node holds the permit, when it was refused.
    #[serde(default)]
    pub holder: Option<String>,
    /// How long the node should wait before asking again.
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
}

impl PermitAnswer {
    /// The reason a refused permit carries, in words.
    ///
    /// The node logs this and waits for its next renewal tick — the
    /// permit is the dashboard's decision, not an error.
    pub fn refusal(&self) -> String {
        match self.reason.as_deref() {
            Some("held_by_other") => match self.holder.as_deref() {
                Some(holder) => format!("the permit is held by {holder}"),
                None => "the permit is held by another node".to_string(),
            },
            Some("covered") => {
                "the central store already has a certificate covering this name".to_string()
            }
            Some("not_issuer") => {
                "this node has no domain row for the name — it cannot sign it".to_string()
            }
            Some(other) => format!("the permit was refused: {other}"),
            None => "the permit was refused".to_string(),
        }
    }
}

/// The node's side of the certificate protocol.
pub struct DashboardCert {
    app: Arc<App>,
    http: reqwest::Client,
}

impl DashboardCert {
    /// Build the client.
    ///
    /// The HTTP client is the gateway's own control-plane client: it
    /// verifies the dashboard's certificate against the system's
    /// certificate store, the same way the provider range fetch does.
    pub fn new(app: Arc<App>) -> anyhow::Result<Self> {
        let http = crate::http_client::build_stream_client()?;
        Ok(Self { app, http })
    }

    /// Ask the dashboard for a permit to issue `domain`.
    ///
    /// The identifier is the certificate's primary domain — the same
    /// string every node of the fleet asks for, so the dashboard can
    /// hand out one permit and only one.
    pub async fn request_permit(&self, domain: &str) -> anyhow::Result<PermitAnswer> {
        let body = serde_json::json!({ "domain": domain });
        let body = serde_json::to_vec(&body)?;
        let answer = self.post(PERMITS_PATH, &body).await?;
        serde_json::from_value(answer)
            .map_err(|e| anyhow::anyhow!("the permit answer is not understood: {e}"))
    }

    /// Publish a signed certificate to the dashboard's central store.
    pub async fn publish_cert(&self, domain: &str, blob: &str) -> anyhow::Result<()> {
        let body = serde_json::json!({ "domain": domain, "blob": blob });
        let body = serde_json::to_vec(&body)?;
        self.post(CERTS_PATH, &body).await?;
        Ok(())
    }

    /// Publish an http-01 challenge the node is answering.
    ///
    /// A peer node has no copy of the challenge file, so the issuer
    /// node publishes it: the validator may hit the peer, and the peer
    /// pulls the answer from the dashboard.
    pub async fn publish_challenge(
        &self,
        domain: &str,
        token: &str,
        key_authorization: &str,
    ) -> anyhow::Result<()> {
        let body = serde_json::json!({
            "domain": domain,
            "token": token,
            "key_authorization": key_authorization,
        });
        let body = serde_json::to_vec(&body)?;
        self.post(CHALLENGES_PATH, &body).await?;
        Ok(())
    }

    /// Pull the key authorization of a challenge from the dashboard.
    ///
    /// `None` means "the dashboard does not know this token" — the
    /// caller answers `404`.
    pub async fn pull_challenge(&self, token: &str) -> anyhow::Result<Option<String>> {
        // The token is opaque, but it goes into a path: a token with a
        // slash in it would change the path's shape.
        let path = format!("{CHALLENGES_PATH}/{}", urlencoding::encode(token));
        let answer = self.get(&path).await?;
        // The answer is a JSON object; a dashboard that answers with the
        // bare key authorization is accepted too — the shape is the
        // dashboard's, and the node must not fail on a cosmetic
        // difference.
        if let Some(text) = answer.get("key_authorization").and_then(|v| v.as_str()) {
            return Ok(Some(text.to_string()));
        }
        if let Some(text) = answer.as_str() {
            return Ok(Some(text.to_string()));
        }
        Ok(None)
    }

    /// The credentials and the target of one request.
    ///
    /// `None` when the node has nothing to authenticate with — a node
    /// without a node key cannot call the dashboard.
    async fn request(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> anyhow::Result<(reqwest::Url, http::HeaderMap)> {
        let row = self
            .app
            .with_db_or(|db| pangolin_core::db::get_api_config(db).unwrap_or(None))
            .await;
        let Some(row) = row else {
            anyhow::bail!("the dashboard is not configured");
        };
        if row.node_key.trim().is_empty() {
            anyhow::bail!("there is no node key to authenticate with");
        }
        let target = crate::dashboard_client::endpoint(row.effective_dash_api(), path)?;
        let client = NodeClient::new(row.node_key.clone())?;
        let request = client.request(
            method,
            &target.target,
            body,
            api::protocol::now_secs(),
            &NodeClient::nonce(),
        );
        Ok((target.url, request.headers))
    }

    /// A `POST` to the dashboard.
    async fn post(&self, path: &str, body: &[u8]) -> anyhow::Result<serde_json::Value> {
        let (url, headers) = self.request("POST", path, body).await?;
        let mut builder = self
            .http
            .post(url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_vec());
        for (name, value) in headers.iter() {
            builder = builder.header(name, value);
        }
        let response = builder
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("the request to {} failed: {e}", url))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| anyhow::anyhow!("the answer from {} could not be read: {e}", url))?;
        if !status.is_success() {
            anyhow::bail!("the dashboard refused the request: {status}");
        }
        if bytes.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("the answer from {} is not JSON: {e}", url))
    }

    /// A `GET` to the dashboard.
    async fn get(&self, path: &str) -> anyhow::Result<serde_json::Value> {
        let (url, headers) = self.request("GET", path, b"").await?;
        let mut builder = self.http.get(url.clone());
        for (name, value) in headers.iter() {
            builder = builder.header(name, value);
        }
        let response = builder
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("the request to {} failed: {e}", url))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| anyhow::anyhow!("the answer from {} could not be read: {e}", url))?;
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(serde_json::Value::Null);
        }
        if !status.is_success() {
            anyhow::bail!("the dashboard refused the request: {status}");
        }
        if bytes.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("the answer from {} is not JSON: {e}", url))
    }
}

#[cfg(test)]
mod tests;
