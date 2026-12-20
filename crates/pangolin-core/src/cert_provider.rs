//! The certificate provider — the seam between the node and whoever
//! issues its certificates (issue #371).
//!
//! A node runs in one of two modes (issue #371):
//!
//! * **standalone** — the node issues its certificates itself, from
//!   its own DNS credentials, and never talks to a dashboard;
//! * **cluster** — the node asks a dashboard for a **permit** before
//!   every issuance, publishes the result to the dashboard's central
//!   store, and installs the certificates the dashboard hands back.
//!
//! The two modes share one ACME engine; they differ in *who decides
//! whether a certificate is issued*. That difference is exactly what
//! this trait captures, so the callers — the renewal loop, the proxy's
//! challenge answering, the API's certificate endpoints — do not have
//! to know which mode the node runs in.
//!
//! The trait lives here, in `core`, and the implementations live in
//! `ngx` — the same arrangement as [`crate::CertRetrier`]: `admin` and
//! `api` need the seam but cannot depend on `ngx` (it would pull
//! pingora and TLS into their compile tree).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::types::Cert;

/// The SHA-256 hex digest of `bytes` — lowercase, 64 characters.
///
/// The same digest the token hashes use ([`crate::db::sha256_hex`]),
/// over raw bytes: a blob is read from disk, not as a string.
pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

/// The view of one certificate, as the dashboard sees it.
///
/// The **SAN list**, the expiry and the issuance time are parsed from
/// the leaf certificate by the node — the node does not take an
/// external claim about them on trust. `sha256` and `size` describe
/// the blob the node holds, so the dashboard can tell whether the copy
/// in its central store is behind the one on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertView {
    /// The certificate's identifier: its primary domain.
    pub domain: String,
    /// The names the leaf certificate covers.
    pub sans: Vec<String>,
    /// The lifecycle state (`issued`, `pending`, `failed`, …).
    pub status: String,
    /// Where the blob came from: `acme`, `manual` or `central`.
    pub source: String,
    /// When the leaf certificate expires, RFC-3339.
    pub expires_at: Option<String>,
    /// When the leaf certificate was issued (Unix seconds).
    pub issued_at: i64,
    /// The SHA-256 hex digest of the blob file.
    pub sha256: String,
    /// The size of the blob file, in bytes.
    pub size: u64,
}

impl CertView {
    /// Build the view of a stored certificate.
    ///
    /// `blob` is the material the node holds for it; `None` means the
    /// file is gone — the digest and the size are then empty rather
    /// than a digest of nothing.
    pub fn of(cert: &Cert, blob: Option<&[u8]>) -> Self {
        let (sha256, size) = match blob {
            Some(bytes) => (sha256_hex_bytes(bytes), bytes.len() as u64),
            None => (String::new(), 0),
        };
        Self {
            domain: cert.domain.clone(),
            sans: cert.sans.clone(),
            status: cert.status.as_str().to_string(),
            source: cert.source.clone(),
            expires_at: cert.expires_at.map(|t| t.to_rfc3339()),
            issued_at: cert.issued_at,
            sha256,
            size,
        }
    }
}

/// A certificate the dashboard wants the node to install.
///
/// The body carries the **blob** and nothing else: the private key
/// followed by the certificate chain, PEM. Everything else — the SAN
/// list, the expiry, the issuance time — is parsed from the leaf
/// certificate by the node, so a dashboard cannot talk the node into
/// believing something the material does not say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertInstall {
    /// The identifier the certificate is filed under.
    pub domain: String,
    /// The blob: the private key PEM followed by the chain PEM.
    pub blob: String,
}

/// Why a certificate could not be installed.
///
/// The two cases are told apart because the dashboard acts on them
/// differently: an **invalid** material is the dashboard's mistake and
/// it must not be retried, a **storage** failure is the node's and it
/// may be a temporary one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CertError {
    /// The material is not usable: the PEM does not parse, the private
    /// key does not belong to the leaf certificate, the leaf's SANs do
    /// not cover the name, or the certificate is expired.
    #[error("{0}")]
    Invalid(String),
    /// The node could not store the material.
    #[error("{0}")]
    Storage(String),
    /// The node's runtime mode refuses the operation: a standalone
    /// node does not accept a certificate the dashboard pushes
    /// (issue #371).
    #[error("{0}")]
    WrongMode(String),
}

/// What an issuance attempt came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureOutcome {
    /// A usable certificate is in place; nothing was issued.
    Ready,
    /// A certificate was issued (or installed) for the identifier.
    Issued,
    /// Nothing was issued, and this is why.
    ///
    /// A cluster node that was refused a permit ends up here: the
    /// dashboard holds the identifier, or the central store already has
    /// a certificate that covers the name.
    Skipped(String),
}

impl EnsureOutcome {
    /// The reason, when the attempt was skipped.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Skipped(reason) => Some(reason),
            _ => None,
        }
    }

    /// Whether a certificate was issued.
    pub fn issued(&self) -> bool {
        matches!(self, Self::Issued)
    }
}

/// The node's certificate provider.
///
/// One implementation per runtime mode, both registered on the [`App`]
/// as an `Arc<dyn CertProvider>`.
#[async_trait::async_trait]
pub trait CertProvider: Send + Sync {
    /// Make `domain` have a usable certificate.
    ///
    /// The **trigger** is the node's own renewal loop in both modes:
    /// the node knows its renewal window, and the dashboard does not
    /// have to guess it. The modes differ in *who decides whether the
    /// issuance happens* — the standalone node decides itself, the
    /// cluster node needs a permit from the dashboard first.
    async fn ensure_cert(&self, domain: &str) -> anyhow::Result<EnsureOutcome>;

    /// The key authorization of an ACME HTTP-01 challenge.
    ///
    /// The node answers a challenge from its **local** file first and
    /// asks the dashboard only when the file is not there: a peer node
    /// has no copy of the challenge the issuer node is validating.
    ///
    /// `None` means "no answer for this token" — the caller answers
    /// `404`.
    async fn challenge_response(&self, token: &str) -> Option<String>;

    /// Install a certificate the dashboard handed down.
    ///
    /// The installation **overwrites** the certificate the node holds:
    /// one fleet, one certificate. The node validates the material
    /// first — the private key has to belong to the leaf certificate,
    /// the leaf's SANs have to cover the identifier, and the
    /// certificate must not be expired.
    async fn install_cert(&self, req: &CertInstall) -> Result<CertView, CertError>;

    /// Withdraw a certificate.
    ///
    /// Idempotent: withdrawing a certificate the node does not hold is
    /// not an error.
    async fn remove_cert(&self, domain: &str) -> anyhow::Result<()>;
}

/// Whether a certificate covers `domain`.
///
/// A wildcard covers **one** level of subdomains: `*.example.com`
/// covers `api.example.com` but neither `example.com` nor
/// `a.b.example.com`. The base domain is covered by the SAN list of a
/// wildcard certificate itself — the issuer puts both names in it.
pub fn covers(sans: &[String], domain: &str) -> bool {
    let target = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    for san in sans {
        let san = san.trim().trim_end_matches('.').to_ascii_lowercase();
        if san == target {
            return true;
        }
        if let Some(suffix) = san.strip_prefix("*.") {
            // A wildcard covers exactly one label in front of its
            // suffix.
            if let Some((_, rest)) = target.split_once('.')
                && rest == suffix
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests;
