//! The QUIC endpoint and the certificate resolver behind it.
//!
//! The endpoint binds a UDP socket on the port number of
//! `addr.https` and speaks HTTP/3. The socket asks for
//! `SO_REUSEPORT` **before** the bind, so the two generations of a
//! handover can hold the port at the same time (issue #233).
//!
//! ## The certificate resolver
//!
//! rustls' `ResolvesServerCert` is a **synchronous** trait: it runs
//! inside the handshake and cannot await. The resolver therefore
//! reads the parsed-certificate cache and, on a miss, does one
//! **blocking** read of the blob and parses it. That is the price of
//! a cold certificate on the QUIC path; the TCP path pays the same
//! price with an `await` instead (issue #377, R10).
//!
//! The cache is the **same** cache the TCP handshake reads: one entry
//! per cert primary domain, holding both the OpenSSL and the rustls
//! representation of the same blob. Two caches would be two truths
//! about the same key material, and they could drift.
//!
//! ## The provider gate
//!
//! The handshake carries an SNI and nothing else, so the site — and
//! with it the site's effective provider — has to be resolved from
//! the SNI. A site behind a front CDN or load balancer never sees
//! HTTP/3: the CDN terminates the client's connection and talks
//! h1/h2 to the origin. So the handshake is refused unless the site's
//! effective provider is `direct` (issue #377, R3).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use log::{debug, warn};
use pangolin_core::App;
use pangolin_core::provider::ProviderKey;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

use crate::cert_cache::ParsedCertCache;

/// The ALPN the endpoint speaks.
///
/// HTTP/3 over QUIC has exactly one ALPN: `h3` (RFC 9114 §3.1). The
/// draft variants (`h3-29`) are not offered — a client that only
/// speaks a draft fails the handshake, which is the same outcome as
/// not offering HTTP/3 at all.
const H3_ALPN: &[u8] = b"h3";

/// The resolver that turns an SNI into the certificate the QUIC
/// handshake presents.
///
/// It holds the same three things the TCP SNI callback holds: the
/// application state (the cert links and the routing revision), the
/// parsed-certificate cache and the certificate directory.
pub struct SniResolver {
    /// The application state. The provider gate reads the routing
    /// revision from it.
    app: Arc<App>,
    /// The parsed certificates, keyed by cert primary domain.
    parsed_certs: Arc<ParsedCertCache>,
    /// Where the certificate blobs live.
    cert_dir: PathBuf,
}

impl SniResolver {
    /// Build the resolver.
    pub fn new(app: Arc<App>, parsed_certs: Arc<ParsedCertCache>, cert_dir: PathBuf) -> Self {
        Self {
            app,
            parsed_certs,
            cert_dir,
        }
    }
}

/// The resolver's own debug form: the two handles it holds are not
/// `Debug`, and the handshake only needs to say which resolver it
/// asked.
impl std::fmt::Debug for SniResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SniResolver")
            .field("cert_dir", &self.cert_dir)
            .finish_non_exhaustive()
    }
}

impl SniResolver {
    /// Does the gateway serve the site behind `sni` over HTTP/3?
    ///
    /// Only a site whose **effective** provider is `direct` is
    /// served: a front CDN or load balancer terminates the client's
    /// connection itself, so an HTTP/3 offer would be a false one
    /// (issue #377, R3).
    ///
    /// A host no site owns is refused too — there is nothing to
    /// serve, and the certificate lookup would refuse it as well.
    fn site_allows_h3(&self, sni: &str) -> bool {
        match self.app.provider_for_host(sni) {
            Some(ProviderKey::Direct) => true,
            Some(provider) => {
                warn!(
                    "h3: refusing the handshake for '{}' — the site is behind a {} \
                     provider, which terminates the client connection itself",
                    sni, provider
                );
                false
            }
            None => {
                debug!("h3: no site owns '{}' — the handshake is refused", sni);
                false
            }
        }
    }
}

impl ResolvesServerCert for SniResolver {
    fn resolve(&self, client_hello: ClientHello) -> Option<Arc<CertifiedKey>> {
        // No SNI, no certificate — the same rule the TCP path follows.
        let sni = match client_hello.server_name() {
            Some(s) => {
                let s = crate::tls::normalize_sni(s);
                // The trailing dot is not part of the host name: the
                // certificate link strips it and the ALPN callback
                // trims it, so the provider gate has to as well — the
                // three have to classify the host the same way.
                s.trim_end_matches('.').to_string()
            }
            None => {
                debug!("h3: the client sent no SNI — the handshake is refused");
                return None;
            }
        };

        // ── The provider gate ──────────────────────────────────
        //
        // A site behind a front CDN or load balancer terminates the
        // client's connection itself, so HTTP/3 would never reach
        // the gateway on such a site: offering it is a false offer.
        // The gate runs **before** the certificate lookup, so a
        // refused handshake does not even look at the key material.
        if !self.site_allows_h3(&sni) {
            return None;
        }

        // ── The certificate ─────────────────────────────────────
        //
        // The same link, the same cache and the same entry as the
        // TCP path: SNI → cert primary domain → parsed certificate.
        let cert_domain = match self.app.cert_links.lookup(&sni) {
            Some(c) => c,
            None => {
                debug!(
                    "h3: no cert link for SNI '{}' — the handshake is refused",
                    sni
                );
                return None;
            }
        };

        // The hit path: two map lookups, no file system call — the
        // same promise the TCP path makes (issue #328).
        if let Some(cert) = self.parsed_certs.get(&cert_domain) {
            return cert.rustls.clone();
        }

        // The miss path. rustls' resolver is synchronous, so the read
        // is a blocking one: a cold certificate parks this handshake
        // on the disk for the length of the read. That is the price
        // of the QUIC path, and it is paid once per certificate.
        let (blob_path, stamp) = match crate::tls::blob_path(&self.cert_dir, &cert_domain) {
            Some(p) => p,
            None => {
                debug!(
                    "h3: link stale for SNI '{}' → cert '{}' not on disk",
                    sni, cert_domain
                );
                return None;
            }
        };

        // The epoch is read **before** the blob: an invalidation
        // that lands while the parse runs has to keep the parse out
        // of the cache (see `ParsedCertCache::publish`).
        let epoch = self.parsed_certs.epoch();

        let blob = match std::fs::read_to_string(&blob_path) {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "h3: failed to read cert blob {}: {}",
                    blob_path.display(),
                    e
                );
                return None;
            }
        };

        // The parse and the publish are the TCP path's code: the two
        // must not drift apart, or the QUIC handshake would present a
        // different certificate than the TCP one.
        let cert = match crate::tls::parse_and_publish(
            &self.parsed_certs,
            &cert_domain,
            epoch,
            &blob,
            blob_path.clone(),
            stamp,
        ) {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    "h3: failed to parse cert blob {}: {}",
                    blob_path.display(),
                    e
                );
                return None;
            }
        };

        cert.rustls.clone()
    }
}

/// Bind the HTTP/3 endpoint on `addr`.
///
/// The socket is bound by this crate — not by quinn — because
/// `SO_REUSEPORT` has to be set **before** the bind, and quinn's own
/// `Endpoint::server` binds the socket itself.
///
/// The endpoint speaks the `h3` ALPN only, so it cannot be confused
/// with the tunnel's QUIC endpoint on the same port number (the
/// tunnel has a port of its own, and the two never share a socket).
pub fn bind_endpoint(
    addr: SocketAddr,
    resolver: Arc<SniResolver>,
) -> anyhow::Result<quinn::Endpoint> {
    let socket = crate::reuseport::bind_udp(addr)
        .map_err(|e| anyhow::anyhow!("bind the h3 socket on udp {addr}: {e}"))?;
    // quinn is told the socket's **own** address: the "port 0" case
    // means the kernel picked the port.
    let local = socket
        .local_addr()
        .map_err(|e| anyhow::anyhow!("the h3 socket has no local address: {e}"))?;
    let Some(runtime) = quinn::default_runtime() else {
        anyhow::bail!("the h3 endpoint needs a tokio runtime");
    };

    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| anyhow::anyhow!("the h3 tls protocol versions: {e}"))?
    .with_no_client_auth()
    .with_cert_resolver(resolver);
    tls.alpn_protocols = vec![H3_ALPN.to_vec()];
    // 0-RTT stays off: rustls' `max_early_data_size` defaults to 0,
    // and a proxy's POST is not safe to replay — the early data is
    // granted per stream, not per method, so the gateway cannot
    // refuse it for the unsafe verbs alone (issue #377, R11).
    if tls.max_early_data_size != 0 {
        anyhow::bail!("the HTTP/3 endpoint must not accept 0-RTT early data");
    }

    let quic_config = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
        .map_err(|e| anyhow::anyhow!("the h3 quic configuration: {e}"))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(quic_config));
    config.transport_config(Arc::new(transport_config()?));

    quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(config),
        socket,
        runtime,
    )
    .map_err(|e| anyhow::anyhow!("bind the h3 quic endpoint on udp {local}: {e}"))
}

/// The QUIC transport settings of the HTTP/3 endpoint.
///
/// A browser keeps an h3 connection open between the requests of a
/// page — and a page can sit idle for minutes — so the default
/// thirty-second idle timeout would close the connection under the
/// client's feet and make every navigation pay a fresh handshake.
///
/// The keep-alive is what carries the connection through a NAT that
/// forgets it: it has to be **shorter** than the idle timeout, or the
/// connection dies before the first keep-alive goes out.
fn transport_config() -> anyhow::Result<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(std::time::Duration::from_secs(10)));
    // The conversion only fails for a duration beyond the varint
    // range — a minute is nowhere near it, so the error is a
    // formality rather than a branch worth taking.
    let idle = quinn::IdleTimeout::try_from(std::time::Duration::from_secs(60))
        .map_err(|e| anyhow::anyhow!("the h3 idle timeout: {e}"))?;
    transport.max_idle_timeout(Some(idle));
    Ok(transport)
}

#[cfg(test)]
mod tests;
