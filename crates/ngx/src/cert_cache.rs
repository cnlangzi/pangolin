//! The parsed-certificate cache behind the SNI callback (issue #328).
//!
//! Why this exists: the SNI callback used to read the certificate
//! blob from disk and parse the PEM on **every** handshake. That is
//! blocking I/O plus CPU-bound parsing on a pingora worker thread, so
//! the handshake rate of a gateway with many short-lived connections
//! was bounded by the disk rather than by the network.
//!
//! The cache holds the *parsed* result — the leaf certificate, the
//! chain and the private key — keyed by the **cert primary domain**
//! (the `certs.domain` the cert-link cache points at). One wildcard
//! certificate therefore occupies one entry no matter how many SNIs
//! it covers.
//!
//! ## How it stays in sync with the disk
//!
//! The cache is derived data (invariant 3: configuration in YAML,
//! state in SQLite, only derived data in memory). It is reconciled
//! against the disk on two levels:
//!
//! 1. **Explicit** — the ACME client invalidates the entry right
//!    after it writes a new blob.
//! 2. **Fallback** — a background service re-checks every entry
//!    against the `(mtime, len)` fingerprint of the file it was
//!    parsed from, once a minute.
//!
//! The fallback exists for the writes the explicit level does not
//! know about (an operator replacing a blob by hand). It is a
//! *fallback*, not a replacement: the explicit level is what makes a
//! renewal visible at once, and the fallback is what bounds how long
//! an out-of-band change stays invisible.
//!
//! The fallback costs a `stat` per cached certificate, once a minute,
//! on a background thread — never on the handshake path.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use dashmap::DashMap;
use openssl::pkey::{PKey, Private};
use openssl::x509::X509;
use parking_lot::Mutex;
use rustls::sign::CertifiedKey;

use crate::runtime::{Service, ServiceContext};

/// How often the fallback revalidation runs.
///
/// A constant, not a configuration key: the configuration keys are a
/// published contract (invariant 7) and this knob is not worth one.
/// Sixty seconds is the window an out-of-band change to a blob stays
/// invisible — the price of the "no file system call on the hit path"
/// goal. See `docs/design/cert-link.md`.
pub const REVALIDATE_INTERVAL: Duration = Duration::from_secs(60);

/// The fingerprint of a blob file at the moment it was parsed.
///
/// `(mtime, len)` is a cheap proxy for "this file did not change".
/// It cannot tell a rewrite that keeps both the modification time and
/// the length apart — a known blind spot, documented in
/// `docs/design/cert-link.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    /// The file's modification time.
    pub mtime: SystemTime,
    /// The file's length in bytes.
    pub len: u64,
}

impl FileStamp {
    /// The fingerprint of `path`, or `None` when it is not a readable
    /// regular file.
    ///
    /// A directory (or anything else that is not a regular file) is
    /// reported as absent: the miss path of the SNI callback used to
    /// reject it with an `is_file()` check, and that behaviour is
    /// kept.
    pub fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        // A platform that cannot report the modification time still
        // gets a usable fingerprint: the length alone is a weaker
        // signal, but it beats refusing to serve the certificate.
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        Some(Self {
            mtime,
            len: meta.len(),
        })
    }
}

/// A parsed certificate blob: the leaf, its chain and the key.
///
/// The three openssl objects are what a handshake needs, and they are
/// `Send + Sync`, so one parsed certificate can serve many concurrent
/// handshakes. `SSL_use_certificate`, `SSL_use_PrivateKey` and
/// `SSL_add1_chain_cert` each take their own reference, so the
/// shared entry outlives every handshake that installs it.
///
/// The entry also carries the **rustls** representation of the very
/// same blob: the QUIC endpoint presents the certificate through
/// rustls, not through OpenSSL, and a second parse would be a second
/// truth about the same key material (issue #377, R10). It is
/// `Option` because a key rustls cannot use must not cost the
/// OpenSSL path its certificate — the TCP handshake still works, and
/// only the QUIC handshake is refused.
pub struct ParsedCert {
    /// The leaf certificate — the one the handshake presents.
    pub leaf: X509,
    /// The intermediates (and optionally the root), in the order the
    /// blob had them, without the leaf.
    pub chain: Vec<X509>,
    /// The private key that belongs to the leaf.
    pub key: PKey<Private>,
    /// The rustls view of the same certificate: the chain in DER and
    /// the signing key.
    ///
    /// `None` when the key is not one rustls' provider supports. The
    /// parse logs the reason; the TCP path is unaffected.
    pub rustls: Option<Arc<CertifiedKey>>,
    /// The blob file this was parsed from.
    pub source: PathBuf,
    /// That file's fingerprint at parse time.
    pub stamp: FileStamp,
}

/// What a fallback round found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RevalidateOutcome {
    /// Entries whose source file changed on disk.
    pub changed: usize,
    /// Entries whose source file is gone.
    pub removed: usize,
}

/// The cache: cert primary domain → parsed certificate.
///
/// Read-mostly by a wide margin — every handshake reads, only an
/// issuance writes — so the map is a `DashMap` and the writes do not
/// block the readers.
pub struct ParsedCertCache {
    /// The entries. The key is the **cert primary domain**, not the
    /// SNI: one wildcard certificate covers many SNIs and occupies
    /// one entry.
    map: Arc<DashMap<String, Arc<ParsedCert>>>,
    /// The write epoch.
    ///
    /// A handshake reads the epoch *before* it reads the blob and
    /// hands it back to [`publish`](Self::publish) after the parse.
    /// An invalidation that lands in between moves the epoch, and the
    /// parse is refused — otherwise a renewal that collides with a
    /// concurrent handshake would leave the *old* certificate in the
    /// cache until the next fallback round.
    ///
    /// The epoch is global: one invalidation cancels the pending
    /// publishes of every other domain too. The price is one extra
    /// parse; the alternative is a per-domain epoch and a second map.
    epoch: AtomicU64,
    /// Serializes "check the epoch, then publish" against "bump the
    /// epoch, then drop the entry".
    ///
    /// Without it the check and the insert could straddle an
    /// invalidation, and the stale entry would survive until the next
    /// fallback round. The critical sections hold no user code and
    /// last a few instructions.
    gate: Mutex<()>,
}

impl Default for ParsedCertCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ParsedCertCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self {
            map: Arc::new(DashMap::new()),
            epoch: AtomicU64::new(0),
            gate: Mutex::new(()),
        }
    }

    /// The parsed certificate for `domain`, if the cache holds one.
    ///
    /// This is the whole hit path of the SNI callback: one map
    /// lookup, no file system call.
    pub fn get(&self, domain: &str) -> Option<Arc<ParsedCert>> {
        self.map.get(domain).map(|entry| entry.value().clone())
    }

    /// The current write epoch. See [`ParsedCertCache::epoch`].
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Publish a freshly parsed certificate under `domain`.
    ///
    /// `epoch` is the value [`epoch`](Self::epoch) returned before the
    /// parse. The publish is refused — and `false` returned — when the
    /// epoch moved in the meantime: the parse is stale and must not
    /// enter the cache.
    pub fn publish(&self, domain: &str, epoch: u64, cert: Arc<ParsedCert>) -> bool {
        let _guard = self.gate.lock();
        if self.epoch.load(Ordering::Acquire) != epoch {
            return false;
        }
        self.map.insert(domain.to_string(), cert);
        true
    }

    /// Drop the entry for `domain` and move the epoch on.
    ///
    /// Called right after the ACME client writes a new blob: the
    /// cached parse of the old blob is worthless from that moment on.
    pub fn invalidate(&self, domain: &str) {
        let _guard = self.gate.lock();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.map.remove(domain);
    }

    /// Drop the entry of the blob with this file name.
    ///
    /// The cache is keyed by the cert primary domain, and a blob's
    /// file name *is* that domain — plus the `+rsa` suffix for the
    /// RSA variant — so the file name is the key.
    pub fn invalidate_blob(&self, blob_filename: &str) {
        let domain = blob_filename.strip_suffix("+rsa").unwrap_or(blob_filename);
        self.invalidate(domain);
    }

    /// Re-check every entry against the file it was parsed from.
    ///
    /// An entry whose source file is gone or whose fingerprint moved
    /// is dropped — the next handshake parses the file again. The
    /// epoch moves once for the whole round, so the parses that are
    /// in flight for the dropped domains are not published either.
    pub fn revalidate(&self) -> RevalidateOutcome {
        // An empty cache has nothing to re-check.
        if self.is_empty() {
            return RevalidateOutcome::default();
        }

        // Collect first, mutate after: removing an entry while the
        // DashMap's iterator holds its shard would deadlock.
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        for entry in self.map.iter() {
            match FileStamp::of(&entry.value().source) {
                Some(stamp) if stamp == entry.value().stamp => {}
                Some(_) => changed.push(entry.key().clone()),
                None => removed.push(entry.key().clone()),
            }
        }
        if changed.is_empty() && removed.is_empty() {
            return RevalidateOutcome::default();
        }

        let _guard = self.gate.lock();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        for key in changed.iter().chain(removed.iter()) {
            self.map.remove(key);
        }
        RevalidateOutcome {
            changed: changed.len(),
            removed: removed.len(),
        }
    }

    /// The number of cached certificates.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the cache holds no certificate.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// The background service that re-checks the cache against the disk.
///
/// It never fails. A service that returns `Err` cancels the shared
/// shutdown token and takes the gateway down with it (invariant 6 —
/// failures stay local), and a cache that cannot be revalidated is a
/// cache that serves a stale certificate for a while: not worth a
/// process exit.
pub struct CertCacheService {
    cache: Arc<ParsedCertCache>,
}

impl CertCacheService {
    /// Serve the given cache.
    pub fn new(cache: Arc<ParsedCertCache>) -> Self {
        Self { cache }
    }
}

#[async_trait]
impl Service for CertCacheService {
    fn name(&self) -> &'static str {
        "cert-cache"
    }

    async fn run(&self, ctx: ServiceContext) -> anyhow::Result<()> {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(REVALIDATE_INTERVAL) => {
                    // The `stat` calls are blocking; they run on the
                    // blocking pool so they do not park a host
                    // runtime worker.
                    let cache = self.cache.clone();
                    let outcome = match tokio::task::spawn_blocking(move || cache.revalidate()).await {
                        Ok(outcome) => outcome,
                        Err(e) => {
                            log::warn!("cert cache: revalidation task failed: {}", e);
                            continue;
                        }
                    };
                    if outcome.changed > 0 || outcome.removed > 0 {
                        log::info!(
                            "cert cache: dropped {} stale entry(ies) ({} changed, {} removed), {} left",
                            outcome.changed + outcome.removed,
                            outcome.changed,
                            outcome.removed,
                            self.cache.len(),
                        );
                    }
                }
                _ = ctx.shutdown.cancelled() => break,
            }
        }
        Ok(())
    }
}

/// Test-only helpers for the cache.
///
/// The module is `pub(crate)` so a test in another module can reach
/// the certificate generator; it only exists in the test build.
#[cfg(test)]
pub(crate) mod tests;
