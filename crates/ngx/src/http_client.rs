//! The gateway's outbound HTTPS client.
//!
//! Every outbound HTTPS request of the gateway goes through this
//! builder, so they all trust the **same** roots: the system's own
//! certificate store. The client is built with
//! `rustls-tls-manual-roots`, so the native roots are loaded and
//! added explicitly — there is no bundled root set, and there is no
//! "skip verification" path. A dashboard with an invalid certificate
//! is refused, exactly like a provider range list served by one.
//!
//! The two callers differ in one thing only: the dashboard's SSE
//! subscription must not be cut off by a total timeout, so it gets a
//! client without one.

use std::time::Duration;

/// The user agent every outbound request carries.
const USER_AGENT: &str = concat!("pangolin-ngx/", env!("CARGO_PKG_VERSION"));

/// The client for a one-shot control-plane request.
///
/// `timeout` bounds the **whole** request — the connect, the
/// transfer and the body.
pub fn build_request_client(timeout: Duration) -> anyhow::Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(USER_AGENT);
    let (builder, _roots) = with_native_roots(builder)?;
    Ok(builder.build()?)
}

/// The client for a long-lived stream — the dashboard's subscription.
///
/// There is **no** total timeout: the stream is supposed to stay
/// open for hours. The connect is still bounded, so a dashboard that
/// accepts the connection and then says nothing does not hold a
/// socket forever.
pub fn build_stream_client() -> anyhow::Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .user_agent(USER_AGENT);
    let (builder, _roots) = with_native_roots(builder)?;
    Ok(builder.build()?)
}

/// Add the system's certificate store to the client.
///
/// The roots are the **native** ones — the store the operating system
/// keeps up to date. A certificate reqwest rejects is skipped: the
/// others still make the client usable.
fn with_native_roots(
    mut builder: reqwest::ClientBuilder,
) -> anyhow::Result<(reqwest::ClientBuilder, usize)> {
    // A store that cannot be read is **not** fatal: the client goes
    // out with no roots, so every HTTPS request fails its
    // verification — and the failure stays inside the channel that
    // made the request. The gateway still starts.
    let certs = match rustls_native_certs::load_native_certs() {
        Ok(certs) => certs,
        Err(e) => {
            log::warn!(
                "http: the native certificate store could not be read: {e} — the outbound \
                 HTTPS requests cannot verify any certificate"
            );
            Vec::new()
        }
    };
    if certs.is_empty() {
        log::warn!(
            "http: the native certificate store is empty — the outbound HTTPS \
             requests cannot verify any certificate"
        );
    }
    let mut added = 0;
    for cert in certs {
        match reqwest::Certificate::from_der(cert.as_ref()) {
            Ok(c) => {
                builder = builder.add_root_certificate(c);
                added += 1;
            }
            Err(e) => log::warn!("http: skipping a native certificate: {e}"),
        }
    }
    Ok((builder, added))
}

#[cfg(test)]
mod tests;
