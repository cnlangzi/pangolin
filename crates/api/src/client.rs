//! The reference client — how the node talks to the dashboard.
//!
//! Since issue #366 the node's requests carry **no signature**. The
//! node key is the node's own identity on the channel and travels as
//! the bearer credential, so a signature under the same key would say
//! nothing the bearer does not. Three headers are left:
//!
//! ```http
//! Authorization: Bearer <node key>
//! X-Pangolin-Node-Ts: <unix seconds>
//! X-Pangolin-Node-Nonce: <32 hex characters>
//! ```
//!
//! The connect request adds two more: the organisation's **access
//! token** — the enrolment token — and the node's hostname, which is
//! readable information and takes part in no check.
//!
//! The dashboard's answer to the connect request is signed with the
//! dashboard's Ed25519 key, and the node verifies it against the key
//! compiled into the binary. That half of the protocol did not move.
//!
//! This module is the reference implementation of the node's side:
//! the dashboard side mirrors it, and the end-to-end suite drives it —
//! so the two cannot drift apart silently.
//!
//! The client does not open a socket — it hands the caller a
//! [`NodeRequest`] to put on the wire. That keeps the crate free of
//! an HTTP client dependency and lets the test suite use whatever
//! transport it already has.

use http::HeaderMap;

use crate::protocol::error::ApiError;
use crate::protocol::signature::{HEADER_AUTHORIZATION, HEADER_NODE_NONCE, HEADER_NODE_TS};

/// A request that is ready to be sent.
#[derive(Debug, Clone)]
pub struct NodeRequest {
    /// The HTTP method.
    pub method: String,
    /// The request target — path and query string, exactly as it goes
    /// on the wire.
    pub path: String,
    /// The headers, including the credentials.
    pub headers: HeaderMap,
    /// The raw body.
    pub body: Vec<u8>,
}

/// The node's side of the channel.
///
/// The client holds the **node key**: the credential the node
/// authenticates with and the identity the dashboard knows it by. The
/// node generates it itself (issue #366) — the dashboard only records
/// it.
#[derive(Debug, Clone)]
pub struct NodeClient {
    node_key: String,
}

impl NodeClient {
    /// A client that authenticates with `node_key`.
    ///
    /// The node key has to be a value an `Authorization` header can
    /// carry — visible ASCII, no space. A key that cannot is refused
    /// here: the channel would die on its first request otherwise, and
    /// the failure would look like a dead dashboard.
    pub fn new(node_key: impl Into<String>) -> Result<Self, ApiError> {
        let node_key = node_key.into();
        if !pangolin_core::credential::is_valid_token(&node_key) {
            return Err(ApiError::malformed(
                "the node key must be visible ASCII without spaces — it cannot be sent in a header",
            ));
        }
        Ok(Self { node_key })
    }

    /// The node key this client authenticates with.
    pub fn node_key(&self) -> &str {
        &self.node_key
    }

    /// A fresh nonce: 16 random bytes as 32 lower-case hex characters.
    pub fn nonce() -> String {
        use ring::rand::SecureRandom;
        let mut bytes = [0u8; 16];
        ring::rand::SystemRandom::new()
            .fill(&mut bytes)
            .expect("the system RNG is available");
        hex::encode(bytes)
    }

    /// Build a request.
    ///
    /// `path` is the request target — the query string included. The
    /// dashboard's signature covers the target **as it goes on the
    /// wire**, so the caller has to pass the target it is going to
    /// send, not the one it meant to send.
    pub fn request(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        ts: i64,
        nonce: &str,
    ) -> NodeRequest {
        let mut headers = HeaderMap::new();
        headers.insert(
            HEADER_AUTHORIZATION,
            format!("Bearer {}", self.node_key)
                .parse()
                .expect("the header value is valid"),
        );
        headers.insert(
            HEADER_NODE_TS,
            ts.to_string().parse().expect("the header value is valid"),
        );
        headers.insert(
            HEADER_NODE_NONCE,
            nonce.parse().expect("the header value is valid"),
        );

        NodeRequest {
            method: method.to_string(),
            path: path.to_string(),
            headers,
            body: body.to_vec(),
        }
    }

    /// A `GET`.
    pub fn get(&self, path: &str) -> NodeRequest {
        self.request(
            "GET",
            path,
            b"",
            crate::protocol::now_secs(),
            &Self::nonce(),
        )
    }

    /// A `POST`.
    pub fn post(&self, path: &str, body: &[u8]) -> NodeRequest {
        self.request(
            "POST",
            path,
            body,
            crate::protocol::now_secs(),
            &Self::nonce(),
        )
    }
}

#[cfg(test)]
mod tests;
