//! The offline configuration check (`pangolin-ngx --check`).
//!
//! The check answers one question: *would the gateway start with
//! this configuration?* It runs the validation steps of the real
//! startup and stops before anything is bound — no port is opened, no
//! service is started, no signal handler is installed and no PID file
//! is written.
//!
//! ## The steps
//!
//! 1. the crypto provider is installed (the process does it before
//!    the arguments are even parsed — rustls needs it),
//! 2. the configuration is parsed,
//! 3. the database is opened (`App::new`, which applies the pending
//!    migrations),
//! 4. the cert dir has to exist and has to be a directory,
//! 5. the certificates on disk are reconciled into the `certs` table,
//! 6. the SNI callback is built.
//!
//! ## What it is not
//!
//! The check is **not** a read-only operation. It opens the database
//! (which applies the pending migrations) and it reconciles the
//! certificates on disk into the `certs` table. That is deliberate:
//! a check that took a different path than the real startup would
//! answer a question nobody asked. The side effects are documented in
//! `--help` and in `docs/design/graceful-reload.md`.
//!
//! ## The cert dir
//!
//! The check **fails** when the cert dir is missing, and it does not
//! create it. The real startup creates the directory — a fresh
//! installation has none — but a check that creates what it is about
//! to complain about is no check at all. The operator creates the
//! directory (or points `acme.cert_dir` at an existing one) and runs
//! the check again.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pangolin_core::App;
use pangolin_core::config::Config;

/// Run the check against the configuration the gateway would start
/// with.
pub fn run_check(config: Config) -> anyhow::Result<()> {
    run_check_in(config, Path::new(crate::DB_PATH))
}

/// The check itself, with the database path spelled out.
///
/// The database path is a parameter so the unit tests can point it at
/// a throwaway file instead of the working directory.
fn run_check_in(config: Config, db_path: &Path) -> anyhow::Result<()> {
    // 3. The listen addresses. Every one of them is parsed by the
    // real startup, and every one of them is fatal when it does not
    // parse: `tunnel.addr` by the gateway itself (a clear error),
    // the three pingora ones by pingora's listener thread — which
    // leaves the process alive and serving nothing. A check that
    // skipped them would answer "yes" for a configuration the gateway
    // refuses to start with.
    check_listen_addresses(&config)?;

    // 4. The database. `App::new` opens it and applies the pending
    // migrations — the same thing the real startup does.
    let app = Arc::new(App::new(
        db_path,
        config.clone(),
        crate::cert_manager(&config),
    )?);

    // 4. The cert dir. It has to be there and it has to be a
    // directory; the check does not create it.
    let cert_dir = PathBuf::from(&config.acme.cert_dir);
    if !cert_dir.exists() {
        anyhow::bail!(
            "the cert dir {} does not exist — create it, or point acme.cert_dir at an existing directory",
            cert_dir.display()
        );
    }
    if !cert_dir.is_dir() {
        anyhow::bail!("the cert dir {} is not a directory", cert_dir.display());
    }

    // 6. The reconciliation. It is the step that imports a
    // certificate issued while the gateway was down into the
    // `certs` table; a check that skipped it would not notice a
    // certificate that the disk and the database disagree about.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(crate::acme::scan_and_reconcile_blobs(&app))?;

    // 7. The SNI callback. Building it is what proves that the
    // certificate blobs the gateway will serve can be loaded.
    //
    // The parsed-certificate cache (issue #328) is empty here: the
    // check does not serve traffic, so nothing would ever fill it.
    let parsed_certs = Arc::new(crate::cert_cache::ParsedCertCache::new());
    let _settings = crate::tls::build_sni_settings(cert_dir, app.clone(), parsed_certs)?;

    Ok(())
}

/// Check every listen address the gateway parses at startup.
///
/// Three shapes, because the startup parses them three ways:
///
/// * `tunnel.addr` is parsed by the gateway itself as a `SocketAddr`
///   — a hostname is not a valid value there.
/// * `addr.http` and `addr.https` are parsed by pingora, which
///   resolves them with `to_socket_addrs()` and so accepts a
///   hostname. The check resolves them the same way, which is what
///   makes the two agree on what "usable" means.
/// * `admin.addr` is parsed by the admin listener of the gateway
///   itself (issue #261). The check resolves it with the very
///   function the listener resolves it with, so the two cannot drift
///   apart.
///
/// The "off" switches are the ones the gateway honours: `addr.https:
/// ":0"` (or empty) keeps the gateway from adding the TLS listener at
/// all — pingora never sees those. `addr.http` has no such switch:
/// the gateway hands it to pingora as it is, and pingora cannot
/// resolve `":0"` — its listener thread panics and the process stays
/// up serving nothing.
fn check_listen_addresses(config: &Config) -> anyhow::Result<()> {
    config.tunnel.addr.parse::<SocketAddr>().map_err(|e| {
        anyhow::anyhow!(
            "tunnel.addr is not a valid host:port address ({:?}): {e}",
            config.tunnel.addr
        )
    })?;

    resolve_listen_address("addr.http", &config.addr.http)?;

    // The admin listener resolves the address itself — the check
    // asks the very same function, so a hostname that the runtime
    // would accept is a hostname the check accepts, and an address
    // that does not resolve fails both.
    resolve_listen_address("admin.addr", &config.admin.addr)?;

    if config.addr.https != ":0" && !config.addr.https.is_empty() {
        resolve_listen_address("addr.https", &config.addr.https)?;
    }

    Ok(())
}

/// Resolve one of the listen addresses.
///
/// The resolution is the gateway's own — the same function the admin
/// listener uses — so the check and the runtime cannot disagree on
/// what "usable" means. A hostname is a valid value; one that does
/// not resolve is not.
fn resolve_listen_address(key: &str, value: &str) -> anyhow::Result<()> {
    crate::serve::resolve_listen_address(key, value).map(|_| ())
}

#[cfg(test)]
mod tests;
