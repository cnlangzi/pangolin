//! TLS listener setup — SNI callback that loads per-host certs on demand.
//!
//! v2 design: each host must have its own cert blob at
//! `cert_dir/{host}` (or `{host}+rsa`). When a TLS handshake arrives,
//! we look up the blob by SNI. If the blob exists, parse the
//! combined key+cert PEM and attach it to the handshake. If not,
//! the callback returns without setting a cert, and the handshake
//! fails with an `unrecognized_name` alert.
//!
//! The previous v1 listener used `TlsSettings::intermediate(path, path)`
//! with a single fixed host (config-driven). The v2 listener is SNI-based
//! to support multi-tenant wildcard + per-domain certs in one listener.
//!
//! ## The parsed-certificate cache (issue #328)
//!
//! The blob is parsed **once per certificate**, not once per
//! handshake: the parsed result lives in the [`ParsedCertCache`],
//! keyed by the cert primary domain. A cache hit costs two map
//! lookups and no file system call; a miss reads the blob, parses it
//! and publishes it. The cache reconciles itself against the disk on
//! two levels — the ACME client invalidates the entry it just
//! rewrote, and a background service re-checks the file fingerprints
//! once a minute. See `docs/design/cert-link.md`.
//!
//! ## Per-SNI dynamic ALPN
//!
//! [`build_sni_settings`] installs an ALPN selection callback that
//! decides HTTP/2 vs HTTP/1.1 per connection based on the SNI:
//!
//! - If the SNI resolves to a site with a `tun_name:` backend prefix,
//!   the listener looks at the **transport** that site's tunnel runs
//!   on:
//!   - **QUIC** — the primary transport, one bidirectional stream per
//!     request, no multiplexer in between — follows
//!     `config.tls.enable_h2` exactly like a direct site. The tunnel
//!     is a byte splice, so the gateway terminates the client's h2 and
//!     writes HTTP/1.1 into the tunnel stream.
//!   - **WebSocket/TCP** — the fallback transport, which layers
//!     `tokio-yamux` over the WebSocket — offers **HTTP/1.1 only**.
//!     The `tokio-yamux` stream-state race breaks the h2 + tunnel
//!     path (issue #66 / commit `0c35ede`).
//!   - **offline / unknown** — HTTP/1.1 only, conservatively: a tun
//!     that comes back on the fallback must not be offered h2.
//! - Otherwise the listener follows `config.tls.enable_h2`.
//!
//! The decision is per-connection, so the operator-facing `tls.enable_h2`
//! flag still controls the default; the runtime override for a
//! WebSocket-tunneled site is transparent to clients — no 4xx, no 421,
//! no manual retry, just a fallback to h1 inside the handshake.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use openssl::pkey::PKey;
use openssl::ssl::AlpnError;
use openssl::x509::X509;
use pangolin_core::{App, CertLinkCache};
use pangolin_tun::TransportKind;
use pingora::listeners::TlsAccept;
use pingora_core::protocols::tls::TlsRef;
use pingora_core::tls::ssl::NameType;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;

use crate::cert_cache::{FileStamp, ParsedCert, ParsedCertCache};

/// Callback invoked during the TLS handshake to install a per-SNI cert.
///
/// The cert directory lookup happens here, in the handshake path, so
/// newly-issued certs are picked up automatically without restarting
/// the listener. The *parsing* of the blob does not: it happens once
/// per certificate, and the result is kept in the
/// [`ParsedCertCache`] (issue #328).
pub struct SniCertCallback {
    pub cert_dir: Arc<std::path::PathBuf>,
    pub cert_links: CertLinkCache,
    /// The parsed certificates, keyed by cert primary domain.
    pub parsed_certs: Arc<ParsedCertCache>,
}

impl SniCertCallback {
    pub fn new(
        cert_dir: Arc<std::path::PathBuf>,
        cert_links: CertLinkCache,
        parsed_certs: Arc<ParsedCertCache>,
    ) -> Self {
        Self {
            cert_dir,
            cert_links,
            parsed_certs,
        }
    }

    /// Resolve an SNI to a parsed certificate.
    ///
    /// The cache is consulted first: a hit costs two map lookups and
    /// **no file system call at all**. A miss reads the blob from
    /// disk, parses it and publishes the result under the epoch
    /// guard, so the next handshake for the same certificate is a
    /// hit.
    ///
    /// `None` means the handshake has to fail — no link, no blob on
    /// disk, or an unreadable/unparsable blob. Every case logs the
    /// reason; none of them is cached (a transient I/O error must not
    /// turn into a minute of failed handshakes).
    async fn resolve(&self, sni: &str) -> Option<Arc<ParsedCert>> {
        // Resolve the link: domain → cert primary. The cache does the
        // single-level wildcard walk (api.example.com → *.example.com
        // etc.) so the file system only sees an exact cert primary.
        let cert_domain = match self.cert_links.lookup(sni) {
            Some(c) => c,
            None => {
                log::debug!("TLS: no cert link for SNI '{}', handshake will fail", sni);
                return None;
            }
        };

        // The hit path: two map lookups, no file system call.
        if let Some(cert) = self.parsed_certs.get(&cert_domain) {
            return Some(cert);
        }

        // The miss path. Try ECDSA blob first, then +rsa variant. The
        // link points to the cert primary (e.g. "example.com" for a
        // *.example.com wildcard cert); both filenames are written
        // with identical content.
        let (blob_path, stamp) = match self.blob_path(&cert_domain) {
            Some(p) => p,
            None => {
                log::debug!(
                    "TLS: link stale for SNI '{}' → cert '{}' not on disk",
                    sni,
                    cert_domain
                );
                return None;
            }
        };

        // Read the epoch *before* the blob: an invalidation that
        // lands while we parse has to keep the parse out of the
        // cache (see `ParsedCertCache::publish`).
        let epoch = self.parsed_certs.epoch();

        // Load the combined key+cert PEM blob. The read is async, so
        // the blocking part of a cold handshake does not park the
        // pingora worker thread on the disk; the candidate `stat`s
        // above are metadata-only.
        let blob = match tokio::fs::read_to_string(&blob_path).await {
            Ok(s) => s,
            Err(e) => {
                log::error!(
                    "TLS: failed to read cert blob {}: {}",
                    blob_path.display(),
                    e
                );
                return None;
            }
        };

        let cert = match parse_and_publish(
            &self.parsed_certs,
            &cert_domain,
            epoch,
            &blob,
            blob_path.clone(),
            stamp,
        ) {
            Ok(c) => c,
            Err(e) => {
                log::error!(
                    "TLS: failed to parse cert blob {}: {}",
                    blob_path.display(),
                    e
                );
                return None;
            }
        };

        Some(cert)
    }

    /// The blob file of a cert primary domain, with its fingerprint.
    ///
    /// `None` when neither the ECDSA nor the `+rsa` file is there.
    /// The fingerprint is taken **before** the blob is read, so a
    /// concurrent replacement leaves the entry looking older than it
    /// is — the fallback round then drops it. The other order would
    /// make a stale entry look fresh.
    fn blob_path(&self, cert_domain: &str) -> Option<(PathBuf, FileStamp)> {
        blob_path(&self.cert_dir, cert_domain)
    }
}

/// The blob file of a cert primary domain, with its fingerprint.
///
/// `None` when neither the ECDSA nor the `+rsa` file is there. The
/// fingerprint is taken **before** the blob is read, so a concurrent
/// replacement leaves the entry looking older than it is — the
/// fallback round then drops it. The other order would make a stale
/// entry look fresh.
///
/// Shared by the TCP handshake and the QUIC one: the two must look at
/// the same file, or one of them would present a different
/// certificate than the other (issue #377, R10).
pub(crate) fn blob_path(cert_dir: &Path, cert_domain: &str) -> Option<(PathBuf, FileStamp)> {
    let ecdsa = cert_dir.join(cert_domain);
    if let Some(stamp) = FileStamp::of(&ecdsa) {
        return Some((ecdsa, stamp));
    }
    let rsa = cert_dir.join(format!("{}+rsa", cert_domain));
    FileStamp::of(&rsa).map(|stamp| (rsa, stamp))
}

#[async_trait]
impl TlsAccept for SniCertCallback {
    async fn certificate_callback(&self, ssl: &mut TlsRef) {
        // Pull SNI from the handshake.
        let sni = match ssl.servername(NameType::HOST_NAME) {
            Some(s) => normalize_sni(s).into_owned(),
            None => return, // no SNI → no cert → handshake fails
        };

        // The cached certificate, or a fresh read + parse.
        let cert = match self.resolve(&sni).await {
            Some(c) => c,
            None => return,
        };

        // Hand the cert + key + chain to the in-progress handshake.
        // Any error here aborts the handshake, which is what we want.
        if let Err(e) = pingora_openssl::ext::ssl_use_certificate(ssl, &cert.leaf) {
            log::error!("TLS: ssl_use_certificate failed: {}", e);
            return;
        }
        if let Err(e) = pingora_openssl::ext::ssl_use_private_key(ssl, &cert.key) {
            log::error!("TLS: ssl_use_private_key failed: {}", e);
            return;
        }
        for ca in &cert.chain {
            // `ssl_add_chain_cert` bumps the X509 refcount so the cert
            // outlives this local — see pingora-openssl/src/ext.rs.
            if let Err(e) = pingora_openssl::ext::ssl_add_chain_cert(ssl, ca) {
                log::error!("TLS: ssl_add_chain_cert failed: {}", e);
                return;
            }
        }
        log::debug!(
            "TLS: cert installed for SNI '{}' ({} intermediate(s))",
            sni,
            cert.chain.len()
        );
    }
}

/// Lowercase the SNI, without allocating when it is already
/// lowercase.
///
/// Both the certificate callback and the ALPN callback normalize the
/// SNI, and they **must** agree: a host that finds a certificate (so
/// the handshake reaches ALPN) yet is classified as non-tunnel in the
/// other callback would be offered h2 on the yamux path — the
/// h2+tunnel race of issue #66. One helper, one normalization.
///
/// The fast path is ASCII: a DNS name in a handshake is ASCII, and an
/// ASCII string without uppercase letters *is* its own lowercase
/// form. Anything else falls back to `str::to_lowercase`, which is
/// Unicode-aware.
///
/// The QUIC resolver normalizes the SNI the same way (issue #377):
/// the provider gate and the certificate lookup have to classify the
/// host exactly like the TCP path does.
pub(crate) fn normalize_sni(sni: &str) -> Cow<'_, str> {
    if sni.is_ascii() && !sni.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(sni)
    } else {
        Cow::Owned(sni.to_lowercase())
    }
}

/// Split a combined key+cert PEM blob (autocert DirCache native format:
/// key block first, then one or more certificate blocks in leaf-first
/// order) into the key PEM and **every** CERTIFICATE block.
///
/// We return the full chain (leaf + intermediates, optionally root) —
/// not just the leaf — because `X509::from_pem` only parses the first
/// cert in a PEM and `ssl_use_certificate` only installs the leaf.
/// The intermediates must be passed to `ssl_add_chain_cert` so the TLS
/// `Certificate` message ships them to the client; otherwise Chrome
/// (which has disabled AIA fetching) cannot build the chain and shows
/// "Your connection is not secure" despite a valid leaf.
pub(crate) fn split_blob(blob: &str) -> anyhow::Result<(String, Vec<String>)> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";

    // Locate the first CERTIFICATE block — that's the leaf.
    let cert_start = blob
        .find(BEGIN)
        .ok_or_else(|| anyhow::anyhow!("no CERTIFICATE block in blob"))?;
    let cert_end_rel = blob[cert_start..]
        .find(END)
        .ok_or_else(|| anyhow::anyhow!("malformed CERTIFICATE block"))?;
    let cert_end = cert_start + cert_end_rel + END.len();

    // The key is everything before the first CERTIFICATE block. Strip
    // trailing whitespace.
    let key_part = blob[..cert_start].trim_end().to_string();
    if !key_part.contains("PRIVATE KEY") {
        anyhow::bail!("no PRIVATE KEY block before the certificate");
    }

    // Collect the leaf + every subsequent CERTIFICATE block. The
    // chain is leaf-first (intermediates, optionally root) — see the
    // `parse_blob_expiry_picks_leaf_not_intermediate` test in
    // `acme.rs` for the layout guarantee from `instant_acme`.
    let mut certs = Vec::new();
    certs.push(blob[cert_start..cert_end].to_string());
    let mut cursor = &blob[cert_end..];
    while let Some(rel) = cursor.find(BEGIN) {
        let start = rel;
        let after = &cursor[start..];
        let Some(end_rel) = after.find(END) else {
            // Truncated trailing block — bail so the caller logs a
            // clear error instead of silently dropping an intermediate.
            anyhow::bail!("malformed CERTIFICATE block in chain");
        };
        let end = start + end_rel + END.len();
        certs.push(after[..end - start].to_string());
        cursor = &cursor[end..];
    }

    Ok((key_part, certs))
}

/// Parse the blob of `cert_domain` and publish it in the cache.
///
/// The caller has already read the blob — the TCP path awaits
/// `tokio::fs`, the QUIC path reads it synchronously because rustls'
/// resolver cannot await — and has taken the epoch **before** the
/// read. This does the rest, so the two paths cannot drift apart: the
/// epoch ordering and the publish semantics are one piece of code,
/// not two that have to be kept in step by hand.
pub(crate) fn parse_and_publish(
    parsed_certs: &ParsedCertCache,
    cert_domain: &str,
    epoch: u64,
    blob: &str,
    source: PathBuf,
    stamp: FileStamp,
) -> anyhow::Result<Arc<ParsedCert>> {
    let cert = Arc::new(parse_blob(blob, source, stamp)?);
    // A refused publish only costs one extra parse later; publishing
    // a stale parse would serve the old certificate until the next
    // fallback round.
    if !parsed_certs.publish(cert_domain, epoch, cert.clone()) {
        log::debug!(
            "the cert for '{}' was not cached — it was invalidated while it was parsed",
            cert_domain
        );
    }
    Ok(cert)
}

/// Parse a combined key+cert PEM blob into a [`ParsedCert`].
///
/// The blob is parsed **once**, and the entry carries **both**
/// representations of it: the OpenSSL objects the TCP handshake
/// installs and the rustls [`CertifiedKey`] the QUIC handshake
/// presents (issue #377, R10). One parse, one cache entry, two
/// consumers — a second cache would be a second truth about the same
/// key material, and the two could drift.
///
/// The function is **pure**: it takes the blob's text and hands back
/// the entry. Reading the file is the caller's job, because the two
/// callers read it differently — the TCP path awaits
/// `tokio::fs`, the QUIC path (a synchronous resolver) reads the
/// file in one blocking call.
///
/// The rustls representation is optional: a key rustls' provider
/// cannot use is logged and left out, so the OpenSSL path keeps its
/// certificate. Only the QUIC handshake is refused then.
pub(crate) fn parse_blob(
    blob: &str,
    source: PathBuf,
    stamp: FileStamp,
) -> anyhow::Result<ParsedCert> {
    let (key_pem, cert_pems) = split_blob(blob)?;

    let pkey = PKey::private_key_from_pem(key_pem.as_bytes())
        .map_err(|e| anyhow::anyhow!("private key parse failed: {e}"))?;

    // Parse every cert block in order: the first is the leaf,
    // the rest are intermediates (and optionally the root) that
    // Let's Encrypt returns leaf-first. We must install the
    // intermediates on the SSL object too — otherwise the TLS
    // `Certificate` message ships only the leaf, the client can't
    // build the chain, and Chrome (which has disabled AIA
    // fetching) shows "Your connection is not secure" even though
    // the leaf itself is valid.
    let mut parsed_certs = Vec::with_capacity(cert_pems.len());
    for pem in &cert_pems {
        parsed_certs.push(
            X509::from_pem(pem.as_bytes())
                .map_err(|e| anyhow::anyhow!("certificate parse failed: {e}"))?,
        );
    }
    // `split_blob` always returns at least the leaf.
    let leaf = parsed_certs.remove(0);
    let intermediates = parsed_certs;

    // The rustls view of the same material. A failure here is a
    // warning, not an error: the certificate is still good for the
    // OpenSSL handshake.
    let rustls = match rustls_key(&key_pem, &cert_pems) {
        Ok(k) => Some(k),
        Err(e) => {
            log::warn!(
                "TLS: the certificate in {} cannot be presented over QUIC ({}); \
                 it stays available over TCP",
                source.display(),
                e
            );
            None
        }
    };

    Ok(ParsedCert {
        leaf,
        chain: intermediates,
        key: pkey,
        rustls,
        source,
        stamp,
    })
}

/// The rustls view of a blob: the chain in DER and the signing key.
///
/// The key may be PKCS#8, PKCS#1 or SEC1 — the ACME client writes
/// ECDSA keys as SEC1 and RSA keys as PKCS#1, and a hand-installed
/// blob may be PKCS#8. `PrivateKeyDer`'s own PEM reader tells the
/// three apart.
fn rustls_key(key_pem: &str, cert_pems: &[String]) -> anyhow::Result<Arc<CertifiedKey>> {
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .map_err(|e| anyhow::anyhow!("rustls private key parse failed: {e}"))?;
    let mut chain = Vec::with_capacity(cert_pems.len());
    for pem in cert_pems {
        chain.push(
            CertificateDer::from_pem_slice(pem.as_bytes())
                .map_err(|e| anyhow::anyhow!("rustls certificate parse failed: {e}"))?,
        );
    }
    let signing = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|e| anyhow::anyhow!("rustls does not support this key: {e}"))?;
    Ok(Arc::new(CertifiedKey::new(chain, signing)))
}

/// Build a `TlsSettings` configured with the SNI cert callback AND a
/// per-SNI dynamic ALPN selection callback.
///
/// The ALPN callback is installed via `SslAcceptorBuilder::set_alpn_select_callback`
/// (reachable through `TlsSettings`'s `Deref<Target = SslAcceptorBuilder>`).
/// It is called by openssl/boringssl during the TLS handshake, in a sync
/// C context, on a pingora tokio worker thread. The callback:
///
/// 1. Reads the SNI from the in-progress `SslRef`.
/// 2. Looks up the SNI in the tunnel classification of the currently
///    published routing revision (`App::tunnel_classification`; the
///    revision is swapped atomically on every admin-triggered
///    `App::reload_indexes`).
/// 3. Resolves the tunnel node that serves the SNI and asks which
///    transport its live session runs on (`App::tun_kind`).
/// 4. Picks the target protocol: `h2` for a QUIC-tunneled site if
///    `config.tls.enable_h2`, `http/1.1` for a WebSocket-tunneled or
///    offline site, `h2` for a non-tunnel site if `config.tls.enable_h2`,
///    otherwise `http/1.1`.
/// 5. Walks the client-offered ALPN list and returns the first match;
///    falls back to the other protocol if the target is not offered.
///
/// We do NOT call `TlsSettings::enable_h2()` here — that would install
/// a static h2-preferring ALPN callback that ignores SNI. Dynamic
/// per-SNI selection is the whole point of this function.
pub fn build_sni_settings(
    cert_dir: std::path::PathBuf,
    app: Arc<App>,
    parsed_certs: Arc<ParsedCertCache>,
) -> anyhow::Result<pingora::listeners::tls::TlsSettings> {
    let cert_links = app.cert_links.clone();
    let cb: pingora::listeners::TlsAcceptCallbacks = Box::new(SniCertCallback::new(
        Arc::new(cert_dir),
        cert_links,
        parsed_certs,
    ));
    let mut settings = pingora::listeners::tls::TlsSettings::with_callbacks(cb)?;

    // Install per-SNI dynamic ALPN selection.
    install_dynamic_alpn(&mut settings, app);

    Ok(settings)
}

/// Install the per-SNI ALPN selection callback. See module-level docs
/// and [`build_sni_settings`].
fn install_dynamic_alpn(settings: &mut pingora::listeners::tls::TlsSettings, app: Arc<App>) {
    // Capture the config snapshot once. `app.config` is set at startup
    // and never mutated, so this is safe; if it ever changes, the listener
    // would need to be rebuilt anyway (cert dir, SNI map, etc.).
    let global_enable_h2 = app.config.tls.enable_h2;

    settings.set_alpn_select_callback(move |ssl_ref, alpn_in| {
        // 1. Pull SNI. If the client didn't send SNI, we have no way to
        //    route; return NOACK so openssl closes the handshake. The cert
        //    callback will also fail because it can't find a cert blob.
        let sni = match ssl_ref.servername(NameType::HOST_NAME) {
            Some(s) => normalize_sni(s),
            None => return Err(AlpnError::NOACK),
        };

        // 1a. **Normalization must match the SNI cert callback.**
        // Both callbacks see the same SNI and have to classify it
        // identically — otherwise a host can find a cert (so the
        // handshake reaches ALPN) yet be classified as non-tunnel
        // here, and we'd offer h2 to a site that's about to run the
        // yamux tunnel path. That's the h2+yamux race (issue #66).
        // The SNI cert callback's `cert_link::lookup` strips a
        // trailing dot; we do the same here so `host_matches_set`
        // sees the same string.
        let sni = sni.trim_end_matches('.');

        // 2. Sync lookup: is this SNI a tunnel site, and which tun
        //    serves it? Both views come from the currently published
        //    routing revision — the same publication the request
        //    path's routing table comes from, so the two views are
        //    never out of step (issue #212) and never a revision
        //    apart from each other (issue #210).
        let classification = app.tunnel_classification();
        let is_tunnel = pangolin_core::index::host_matches_set(&classification.domains, sni);

        // 3. The transport that tun's live session runs on. `None`
        //    when the tun is offline — or when the classification and
        //    the map disagree, which cannot happen by construction.
        let transport = if is_tunnel {
            pangolin_core::index::host_lookup_tun(&classification.hosts, sni)
                .and_then(|tun| app.tun_kind(tun))
        } else {
            None
        };

        select_alpn(is_tunnel, transport, global_enable_h2, alpn_in)
    });
}

/// Pure ALPN-selection helper. Extracted from the openssl callback so the
/// per-SNI policy is unit-testable without a real `SslRef` / handshake.
///
/// Policy:
/// - Tunnel sites on the **QUIC** transport: the target follows
///   `tls.enable_h2`; if the target is not offered, fall back to the
///   other protocol. QUIC carries one bidirectional stream per request
///   and no multiplexer, so the h2 + yamux race cannot happen there.
/// - Tunnel sites on the **WebSocket/TCP fallback** (or on no session at
///   all — offline, or the transport is unknown): `http/1.1` ONLY. If
///   the client doesn't offer it, return `NOACK`. Never fall back to
///   `h2` — h2 + yamux tunnel trips the `tokio-yamux` stream-state
///   race (issue #66 / commit `0c35ede`), and pingora then emits
///   `400 Bad Request: missing required Host header`. Modern browsers
///   automatically retry with h1 when h2 isn't advertised, so NOACK is
///   transparent in practice.
/// - Non-tunnel sites: target follows `tls.enable_h2`; if the target is
///   not offered, fall back to the other protocol so h1-only clients
///   (curl --http1.1) still work.
/// - If neither h2 nor http/1.1 is offered, return `NOACK` so openssl
///   sends a fatal alert (matches `prefer_h2` / `h1_only` in vendored
///   pingora).
///
/// **The decision is per connection, the transport is per session.** A
/// tun that fails over from QUIC to the WebSocket/TCP fallback
/// changes the policy for the *next* handshake; a connection that
/// already negotiated `h2` keeps it, and its requests then travel
/// over the fallback's yamux session. That window belongs to the
/// established connection, not to the policy — the same window a
/// direct site that is re-pointed at a tunnel opens. See
/// `docs/design/routing-and-index.md`.
fn select_alpn(
    is_tunnel: bool,
    transport: Option<TransportKind>,
    global_enable_h2: bool,
    alpn_in: &[u8],
) -> Result<&[u8], AlpnError> {
    // 3a. A tunnel on the WebSocket/yamux fallback — and a tunnel with
    //     no live session, whose transport is therefore unknown —
    //     stay on http/1.1. See the policy above. A transport the
    //     gateway does not know yet falls into this branch too: the
    //     conservative answer is the safe one.
    if is_tunnel && !matches!(transport, Some(TransportKind::Quic)) {
        return pick_protocol(alpn_in, b"http/1.1").ok_or(AlpnError::NOACK);
    }

    // 3b. Non-tunnel sites, and tunnel sites on QUIC — the QUIC path
    //     never touches yamux, so it follows the global knob exactly
    //     like a direct site does.
    let target: &[u8] = if global_enable_h2 { b"h2" } else { b"http/1.1" };
    if let Some(p) = pick_protocol(alpn_in, target) {
        return Ok(p);
    }
    let fallback: &[u8] = if target == b"h2" { b"http/1.1" } else { b"h2" };
    if let Some(p) = pick_protocol(alpn_in, fallback) {
        return Ok(p);
    }

    // Client offered neither h2 nor http/1.1 — return NOACK.
    Err(AlpnError::NOACK)
}

/// Walk an ALPN wire-format list (`len || proto || len || proto …`)
/// and return the first protocol matching `target`. The returned slice
/// has the same lifetime as `alpn_in`, so it satisfies the
/// `set_alpn_select_callback` lifetime contract.
fn pick_protocol<'a>(alpn_in: &'a [u8], target: &[u8]) -> Option<&'a [u8]> {
    let mut bytes = alpn_in;
    while !bytes.is_empty() {
        let len = bytes[0] as usize;
        // Defensive: malformed input. The ALPN spec requires
        // `0 < len <= 255` and that the rest of the buffer can hold
        // the protocol bytes. Bail out on any violation.
        if len == 0 || 1 + len > bytes.len() {
            return None;
        }
        let proto = &bytes[1..1 + len];
        if proto == target {
            return Some(proto);
        }
        bytes = &bytes[1 + len..];
    }
    None
}

// Suppress unused import on non-openssl builds.
#[allow(dead_code)]
fn _force_use_path(_p: &Path) {}

#[cfg(test)]
mod tests;
