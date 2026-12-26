//! The edge cache's key.
//!
//! A cache entry is identified by two things (issue #259):
//!
//! * the **primary key** — the scheme, the normalized host and the
//!   path, *without* the query string;
//! * the **variance** — the request's `Accept-Encoding`.
//!
//! The query string is left out on purpose: `/app.css?v=1` and
//! `/app.css?v=2` are the same asset for as long as the origin keeps
//! serving them from the same file, and the `cache.types` whitelist is
//! the guard that says "the response of a whitelisted path does not
//! depend on the query". The cost of that choice — a version bump
//! that only changes the query string is not visible to the cache — is
//! written down in `docs/design/cache.md`.

use pangolin_core::cache::CacheEntryLabel;
use pingora::cache::CacheKey;
use pingora::cache::key::{CacheHashKey, HashBinary, hash_key};

/// The marker hashed for a request that carries no `Accept-Encoding`.
///
/// A NUL byte cannot appear in a header value, so it cannot collide
/// with a real encoding list.
const NO_ENCODING: [u8; 1] = [0u8];

/// The primary cache key of a request.
///
/// `scheme`, `host` and `path` are framed by their length before
/// they are hashed: without the framing, the scheme `ab` + the host
/// `c` and the scheme `a` + the host `bc` would hash to the same
/// key.
pub fn primary_key(scheme: &str, host: &str, path: &str) -> CacheKey {
    let mut primary = Vec::with_capacity(scheme.len() + host.len() + path.len() + 24);
    frame(&mut primary, scheme.as_bytes());
    frame(&mut primary, host.as_bytes());
    frame(&mut primary, path.as_bytes());
    CacheKey::new(primary, "")
}

/// The variance of a request: its `Accept-Encoding`.
///
/// The origin's own `Vary` declaration takes **no** part in it. The
/// cache varies on the encoding only — the scope of the cache is the
/// static-asset whitelist, whose responses are the same for every
/// visitor, so the only response difference a client can provoke is
/// the encoding.
pub fn encoding_variance(accept_encoding: Option<&str>) -> HashBinary {
    match accept_encoding {
        None => hash_key(NO_ENCODING),
        Some(value) => hash_key(value.as_bytes()),
    }
}

/// Append one length-prefixed component to a key's primary bytes.
fn frame(out: &mut Vec<u8>, part: &[u8]) {
    out.extend_from_slice(&(part.len() as u64).to_be_bytes());
    out.extend_from_slice(part);
}

/// The 128-bit digest of a cache key.
///
/// The digest is the key's own hash — the same value the storage
/// files are named after — so the admission policy and the storage
/// agree on what "the same key" means without a second hash.
pub fn digest(key: &CacheKey) -> u128 {
    u128::from_be_bytes(key.combined_bin())
}

/// The hex form of a digest — the name of the key's file on disk.
///
/// The bytes are rendered in the order they were hashed, so the hex
/// matches the engine's own `CacheKey::combined`.
pub fn digest_hex(digest: u128) -> String {
    format!("{digest:032x}")
}

/// Put the request's label into the key's extensions.
///
/// The label is the entry's own address: the storage is keyed by a
/// digest and by nothing else, so an entry that does not carry its
/// address cannot be listed — and the disk tier, the tier that
/// survives a restart, could not be listed at all (issue #418).
///
/// The label travels in the key's **extensions** — a type map — rather
/// than in the key's bytes: the bytes are hashed, and a label in them
/// would change every digest the cache has ever written.
pub fn set_label(key: &mut CacheKey, label: CacheEntryLabel) {
    key.extensions.insert(label);
}

/// The label the key carries, if it has one.
///
/// A key without a label is a key the cache did not build — the
/// storage answers for it without an address, and the catalog skips
/// it.
pub fn label(key: &CacheKey) -> Option<&CacheEntryLabel> {
    key.extensions.get::<CacheEntryLabel>()
}

/// Whether the key names its path's **primary slot**.
///
/// The primary slot is the entry stored under the path's primary
/// digest — the first variant stored for that path. The other
/// encodings live under the combined digest `Blake2b(primary‖variance)`,
/// and the engine tells the two apart by the variance the key carries
/// (issue #418).
pub fn is_primary(key: &CacheKey) -> bool {
    key.get_variance_key().is_none()
}

#[cfg(test)]
mod tests;
