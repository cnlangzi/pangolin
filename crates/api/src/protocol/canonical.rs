//! The canonical string a request is signed over.
//!
//! The canonical string is the **byte-level** contract between the
//! dashboard and the node. Every line is terminated by a `\n` — the
//! last one included — so the string is unambiguous: no field can
//! contain a newline, and no two different requests share a canonical
//! string.
//!
//! ```text
//! PANGOLIN-API-V3\n
//! {METHOD}\n
//! {PATH}\n
//! {TS}\n
//! {NONCE}\n
//! {sha256_hex(token)}\n
//! {sha256_hex(body)}\n
//! ```
//!
//! * `METHOD` — the upper-case method name.
//! * `PATH` — the request target **as sent**, query string included.
//!   It is *not* percent-decoded: the client signs the exact bytes it
//!   puts on the wire.
//! * `TS` — the decimal Unix timestamp in seconds.
//! * `NONCE` — the nonce, verbatim.
//! * `sha256_hex(token)` — the SHA-256 hex digest of the bearer token.
//!   The token is the shared secret of the channel: the node signs
//!   with it, the dashboard verifies with it, and neither puts it on
//!   the wire.
//! * `sha256_hex(body)` — the SHA-256 hex digest of the raw request
//!   body. An empty body hashes the empty string.
//!
//! The **v3** prefix marks the write semantics of issue #273: the
//! two global singletons are **replaced** by a dashboard write
//! instead of merged, so a dashboard written against v2 would
//! silently clear the fields it does not mention. The shape of the
//! string did not change — the version line names the protocol so a
//! future change to the shape cannot be produced by an old client by
//! accident.

use sha2::{Digest, Sha256};

/// The first line of every canonical string. It names the protocol
/// version, so a future v4 can change the shape without a v3 client
/// ever producing a v4 string by accident.
pub const CANONICAL_PREFIX: &str = "PANGOLIN-API-V3";

/// How far the request's timestamp may be from the node's clock, in
/// seconds. A request older or newer than that is refused.
pub const TIMESTAMP_WINDOW_SECS: i64 = 300;

/// How long a used nonce is remembered.
///
/// **Twice** the timestamp window: a request signed with a timestamp
/// that is *ahead* of the node's clock stays acceptable for the whole
/// window after it was signed, so a nonce remembered for only one
/// window would be forgotten while its request is still replayable.
/// The replay protection has to outlive the request it protects.
pub const NONCE_TTL_SECS: i64 = 2 * TIMESTAMP_WINDOW_SECS;

/// The number of hex characters a nonce carries (16 random bytes).
pub const NONCE_HEX_LEN: usize = 32;

/// The lower-case hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

/// The request a canonical string is built from.
#[derive(Debug, Clone, Copy)]
pub struct CanonicalRequest<'a> {
    /// The HTTP method.
    pub method: &'a str,
    /// The request target as sent — path **and** query string.
    pub path: &'a str,
    /// The request's Unix timestamp, in seconds.
    pub ts: i64,
    /// The nonce.
    pub nonce: &'a str,
    /// The bearer token.
    pub token: &'a str,
    /// The raw request body.
    pub body: &'a [u8],
}

/// Build the canonical string of a request.
///
/// Every field is followed by a `\n`, the last one included.
pub fn canonical_string(req: &CanonicalRequest<'_>) -> String {
    let mut out = String::with_capacity(256);
    out.push_str(CANONICAL_PREFIX);
    out.push('\n');
    out.push_str(&req.method.to_ascii_uppercase());
    out.push('\n');
    out.push_str(req.path);
    out.push('\n');
    out.push_str(&req.ts.to_string());
    out.push('\n');
    out.push_str(req.nonce);
    out.push('\n');
    out.push_str(&sha256_hex(req.token.as_bytes()));
    out.push('\n');
    out.push_str(&sha256_hex(req.body));
    out.push('\n');
    out
}

/// Whether a nonce has the shape the protocol demands: 32 hex
/// characters.
///
/// The case is not checked — the canonical string carries the nonce
/// verbatim, so a client may use either case as long as it signs the
/// value it sends.
pub fn is_valid_nonce(nonce: &str) -> bool {
    nonce.len() == NONCE_HEX_LEN && nonce.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `ts` is inside the ±[`TIMESTAMP_WINDOW_SECS`] window around
/// `now`.
///
/// `abs_diff` and not `(now - ts).abs()`: the subtraction overflows for
/// an extreme timestamp (`i64::MIN`), which panics in a debug build
/// and wraps in a release one.
pub fn is_in_window(now: i64, ts: i64) -> bool {
    now.abs_diff(ts) <= TIMESTAMP_WINDOW_SECS as u64
}

#[cfg(test)]
mod tests;
