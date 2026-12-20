//! The credentials and the signature of the dashboard channel (issue
//! #262, reworked by issue #366).
//!
//! The channel between the node and the dashboard carries **one**
//! signature — the dashboard's:
//!
//! * **dashboard → node** — the dashboard proves it holds the
//!   dashboard's private key by signing the canonical string of its
//!   response with **Ed25519**. The node verifies it against the
//!   **compile-time embedded** public key: there is no runtime path
//!   that reads a key file and no configuration knob that replaces
//!   it, so changing the dashboard's key means a new release.
//!
//! The node's own direction carries **no** signature any more
//! (issue #366): the node key travels as the bearer credential of the
//! `Authorization` header, so a signature under the same key would
//! say nothing the bearer does not. What is left of the node's side
//! is the three headers the dashboard needs — the bearer, the
//! timestamp and the nonce — plus the two enrolment headers of the
//! connect request.
//!
//! `ring` is the crypto library for Ed25519: it is already in the
//! tree (rustls' provider), so the API adds no new crate to the build.

use std::sync::Arc;

use ring::signature::{ED25519, KeyPair as _, UnparsedPublicKey};

/// The length of an Ed25519 public key, in bytes.
pub const PUBLIC_KEY_LEN: usize = 32;

/// The length of an Ed25519 signature, in bytes.
pub const SIGNATURE_LEN: usize = 64;

/// The dashboard's public key, embedded at compile time.
///
/// The file holds the raw 32-byte public key in lower-case hex — NOT
/// a PEM file and NOT a DER SubjectPublicKeyInfo: the key is the last
/// thing that needs a parser.
///
/// The file may carry `#` comment lines — they are ignored, so the
/// key can be documented in place.
pub const DASHBOARD_PUBLIC_KEY_HEX: &str = include_str!("../dashboard.pub");

// ---- The headers of the channel ----------------------------------------

/// The header carrying the bearer credential — the node key.
pub const HEADER_AUTHORIZATION: &str = "authorization";
/// The header carrying the node's request timestamp.
pub const HEADER_NODE_TS: &str = "x-pangolin-node-ts";
/// The header carrying the node's request nonce.
pub const HEADER_NODE_NONCE: &str = "x-pangolin-node-nonce";
/// The header carrying the organisation's **access token**.
///
/// Only the connect request carries it: it is the enrolment token.
/// The node presents it on **every** connect request for as long as it
/// is configured — the dashboard consults it only for a node key it
/// does not know yet, and ignores it for one it already knows.
pub const HEADER_ACCESS_TOKEN: &str = "x-pangolin-access-token";
/// The header carrying the node's hostname.
///
/// Readable information only — the hostname is not the node's
/// identity and takes part in no check.
pub const HEADER_NODE_HOSTNAME: &str = "x-pangolin-node-hostname";
/// The header carrying the dashboard's response timestamp.
pub const HEADER_DASHBOARD_TS: &str = "x-pangolin-dashboard-ts";
/// The header carrying the dashboard's echoed nonce.
pub const HEADER_DASHBOARD_NONCE: &str = "x-pangolin-dashboard-nonce";
/// The header carrying the dashboard's Ed25519 signature.
pub const HEADER_DASHBOARD_SIG: &str = "x-pangolin-dashboard-sig";

/// Parse a hex-encoded 32-byte public key.
///
/// Comment lines (`#`) and blank lines are ignored.
pub fn parse_public_key(text: &str) -> Option<[u8; PUBLIC_KEY_LEN]> {
    let mut hex = String::with_capacity(PUBLIC_KEY_LEN * 2);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        hex.push_str(line);
    }
    let bytes = hex::decode(hex.trim()).ok()?;
    if bytes.len() != PUBLIC_KEY_LEN {
        return None;
    }
    let mut key = [0u8; PUBLIC_KEY_LEN];
    key.copy_from_slice(&bytes);
    Some(key)
}

/// The public key the node trusts.
pub fn embedded_dashboard_key() -> [u8; PUBLIC_KEY_LEN] {
    parse_public_key(DASHBOARD_PUBLIC_KEY_HEX).expect(
        "the embedded dashboard public key must be 32 hex-encoded bytes — \
         the file ships with the crate and cannot be edited at runtime",
    )
}

/// The fingerprint of a public key: its SHA-256 hex digest.
///
/// The dashboard shows it so an operator can tell at a glance which
/// key the node trusts.
pub fn fingerprint(public_key: &[u8; PUBLIC_KEY_LEN]) -> String {
    crate::protocol::canonical::sha256_hex(public_key)
}

/// Verify an Ed25519 signature over `message`.
///
/// A malformed signature, a wrong key or a changed message all fail
/// the same way — the caller learns nothing beyond "no".
pub fn verify(public_key: &[u8; PUBLIC_KEY_LEN], message: &[u8], signature: &[u8]) -> bool {
    if signature.len() != SIGNATURE_LEN {
        return false;
    }
    UnparsedPublicKey::new(&ED25519, public_key.as_slice())
        .verify(message, signature)
        .is_ok()
}

/// Sign `message` with the Ed25519 seed.
///
/// The seed is the 32-byte private key. The dashboard holds it; the
/// node never does. It lives in the crate so the **specification**
/// has one executable copy of it: the dashboard side has moved into
/// its own repository, and this is the half of the protocol the node
/// has to be able to check.
pub fn sign_with_seed(seed: &[u8; 32], message: &[u8]) -> Option<Vec<u8>> {
    let pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(seed).ok()?;
    let sig = pair.sign(message);
    Some(sig.as_ref().to_vec())
}

/// The public key of an Ed25519 seed.
pub fn public_key_from_seed(seed: &[u8; 32]) -> Option<[u8; PUBLIC_KEY_LEN]> {
    let pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(seed).ok()?;
    let mut key = [0u8; PUBLIC_KEY_LEN];
    key.copy_from_slice(pair.public_key().as_ref());
    Some(key)
}

/// Something that can verify the dashboard's signature.
///
/// The production implementation trusts the compile-time embedded
/// public key. The end-to-end suite builds with the
/// `test-dashboard-key` feature, which swaps in a **mock** verifier:
/// it accepts one sentinel signature and rejects every other one, so
/// the suite never needs a real key pair — and never touches the
/// production key.
///
/// The trait is the seam: the outbound client never names a concrete
/// verifier, so the same code path is exercised by both builds.
pub trait DashboardKey: Send + Sync + std::fmt::Debug {
    /// The fingerprint of the key this verifier trusts — the SHA-256
    /// hex digest of the raw public key.
    fn fingerprint(&self) -> String;
    /// Whether `signature` is a valid signature of `message`.
    fn verify(&self, message: &[u8], signature: &[u8]) -> bool;
}

/// The production verifier: the compile-time embedded public key.
#[derive(Debug, Clone, Copy)]
pub struct EmbeddedDashboardKey {
    key: [u8; PUBLIC_KEY_LEN],
}

impl EmbeddedDashboardKey {
    /// The embedded key.
    pub fn new() -> Self {
        Self {
            key: embedded_dashboard_key(),
        }
    }

    /// A verifier for an explicit key.
    pub fn from_bytes(key: [u8; PUBLIC_KEY_LEN]) -> Self {
        Self { key }
    }

    /// The raw public key.
    pub fn as_bytes(&self) -> &[u8; PUBLIC_KEY_LEN] {
        &self.key
    }
}

impl Default for EmbeddedDashboardKey {
    fn default() -> Self {
        Self::new()
    }
}

impl DashboardKey for EmbeddedDashboardKey {
    fn fingerprint(&self) -> String {
        fingerprint(&self.key)
    }

    fn verify(&self, message: &[u8], signature: &[u8]) -> bool {
        verify(&self.key, message, signature)
    }
}

/// The signature the mock verifier accepts.
///
/// A fixed, printable sentinel — the test build's stand-in for a real
/// Ed25519 signature.
#[cfg(feature = "test-dashboard-key")]
pub const MOCK_SIGNATURE: &[u8] = b"pangolin-test-dashboard-signature";

/// The mock verifier — the test build's stand-in for the dashboard's
/// Ed25519 key.
///
/// It accepts **one** sentinel signature and rejects every other one:
/// a test that signs with the wrong key still fails, so the mock does
/// not turn a real regression into a green test.
///
/// Its fingerprint is still the **production** key's: the fingerprint
/// is what the operator reads on the settings page, and it must not
/// depend on how the binary was built.
#[cfg(feature = "test-dashboard-key")]
#[derive(Debug, Clone, Copy, Default)]
pub struct MockDashboardKey;

#[cfg(feature = "test-dashboard-key")]
impl DashboardKey for MockDashboardKey {
    fn fingerprint(&self) -> String {
        fingerprint(&embedded_dashboard_key())
    }

    fn verify(&self, _message: &[u8], signature: &[u8]) -> bool {
        signature == MOCK_SIGNATURE
    }
}

/// The dashboard key this build trusts.
///
/// The production build trusts the compile-time embedded key. A build
/// with the `test-dashboard-key` feature trusts the **mock** verifier
/// instead — and says so loudly, because a binary that trusts a mock
/// must never be pointed at a real dashboard.
pub fn dashboard_key() -> Arc<dyn DashboardKey> {
    #[cfg(feature = "test-dashboard-key")]
    {
        log::warn!(
            "api: the MOCK dashboard key is compiled in — the dashboard's Ed25519 \
             signatures are not verified. This build is for tests only."
        );
        Arc::new(MockDashboardKey)
    }
    #[cfg(not(feature = "test-dashboard-key"))]
    {
        Arc::new(EmbeddedDashboardKey::new())
    }
}

#[cfg(test)]
mod tests;
