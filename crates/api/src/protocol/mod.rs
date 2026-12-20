//! The wire protocol of the dashboard channel.
//!
//! The three pieces:
//!
//! * [`canonical`] — the byte-level string the dashboard's signature
//!   is computed over.
//! * [`signature`] — the credentials of the channel and the
//!   dashboard's Ed25519 signature.
//! * [`error`] — the error envelope.
//!
//! The **authentication** of the channel lives in two directions and
//! nowhere else: the node presents its **node key** as the bearer
//! credential (issue #366 — the node's requests carry no signature
//! any more), and the dashboard signs its responses with its Ed25519
//! key, which the node verifies against the one compiled into the
//! binary.

use std::time::{SystemTime, UNIX_EPOCH};

pub mod canonical;
pub mod error;
pub mod signature;

/// The current Unix time, in seconds.
///
/// The timestamp of a request is part of its canonical string, so both
/// sides have to agree on what "now" means — down to the second.
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
