//! Pangolin tunnel node (tun) — entry point.
//!
//! Loads its config from `tun.yml` (path overridable via `--config`).
//! The previous CLI-only mode (`--server` / `--token` / `--name`) has
//! been removed: the config file is the single source of truth, and
//! keeping the surface tiny makes it obvious which knobs are tun's.
//!
//! The file names the **gateways** the tun connects to — one entry
//! per gateway, each with its own session (issue #298). Before it
//! connects, the tun takes an operating-system lock per entry and
//! holds it until the process exits: two tun processes for the same
//! node on one machine would fight over the same tunnel. See
//! `tun::instance_lock` and
//! [`docs/design/tunnel.md`](../../../docs/design/tunnel.md).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Parser;

mod config;

#[cfg(test)]
mod test_env;

use config::TunConfig;
use pangolin_core::init_logger;
use pangolin_tun::{TunSettings, TunnelClient};
use tun::instance_lock::{self, InstanceLock, LockError};

#[derive(Debug, clap::Parser)]
#[command(name = "tun")]
#[command(about = "Pangolin tunnel node — connects to ngx, proxies customer traffic")]
// The release workflow asserts that `--version` reports the tag the
// binary was built from (see docs/release.md), so the string is the
// workspace version behind a `v` — the same shape as the release tag
// and the published archive name.
#[command(version = concat!("v", env!("CARGO_PKG_VERSION")))]
struct Args {
    /// Path to config file (default: ./tun.yml)
    #[arg(short, long, default_value = "tun.yml")]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let tun_cfg = TunConfig::from_file(&args.config)?;
    init_logger(&tun_cfg.log);

    // The variables the flat format used address nothing any more,
    // and the loader drops them without a word.  The logger is up by
    // now, so this is the first moment the warning can be seen.
    for key in config::stale_env_keys() {
        log::warn!(
            "{key} addresses nothing any more — the gateway list is one variable: \
             TUN_GATEWAYS='[{{server=\"gw:9001\",token=\"t\",name=\"office\"}}]'"
        );
    }

    // One tun per node per machine (issue #290).  The lock is taken
    // after the configuration is loaded and validated and before the
    // client connects; the guard lives until the process exits, so
    // the lock covers the whole run.
    let lock_dir = tun_cfg.resolved_lock_dir();
    let Prepared { settings, locks } = prepare_gateways(&tun_cfg, &args.config, &lock_dir)?;
    // The locks belong to the process, not to a session: they are
    // held until the process exits, so a session that ends does not
    // release them.
    let _locks = locks;

    // The tunnel's protocol and its client live in the published
    // `pangolin-tun` crate (issue #159); this binary owns the
    // configuration file and hands the crate typed values.
    //
    // One client per gateway (issue #298): the crate's client is a
    // plain value around its settings and the only process-wide
    // state it has is the idempotent installation of the rustls
    // crypto provider, so several of them run in one process. A
    // session that drops reconnects on its own — the crate's client
    // owns that backoff — and the other sessions do not notice.
    let mut sessions = Vec::new();
    for settings in settings {
        // The label travels with the task: a session that ends has to
        // say which gateway it was.
        let label = format!("'{}' (tun name '{}')", settings.server, settings.name);
        let client = TunnelClient::new(settings);
        sessions.push((
            label,
            tokio::spawn(async move {
                client.run().await;
            }),
        ));
    }

    // `run()` never returns: a session that cannot connect retries
    // with a backoff, forever. The process therefore runs until it is
    // asked to stop — unless a session *ends*, which the crate's
    // client only does by panicking. A dead session leaves that
    // gateway's tunnel down for good, so the process exits non-zero
    // and the supervisor restarts it.
    let mut dead = 0usize;
    for (label, session) in sessions {
        if let Err(err) = session.await {
            dead += 1;
            log::error!("the tunnel session for the gateway {label} ended unexpectedly: {err}");
        }
    }
    if dead > 0 {
        anyhow::bail!(
            "{dead} tunnel session(s) ended unexpectedly — the process exits so the supervisor restarts it"
        );
    }

    Ok(())
}

/// The gateways that are going to run, and the locks they hold.
#[derive(Debug)]
struct Prepared {
    /// One settings set per gateway that may run.
    settings: Vec<TunSettings>,
    /// The instance locks, held for as long as this value lives.
    ///
    /// They belong to the *process*, not to a session: the caller
    /// keeps them alive for the whole run, so a session that ends does
    /// not release them.
    locks: Vec<InstanceLock>,
}

/// Take the instance lock of every gateway entry and build the
/// settings of the ones that may run.
///
/// The three outcomes of the lock are kept apart, because they mean
/// different things to an operator:
///
/// * a **held** lock means another tun for this node is already
///   running on this machine — a local duplicate start. That gateway
///   is skipped; the other gateways of the same file are untouched.
/// * a **system** failure (an unwritable directory, a missing
///   permission) says nothing about other processes. The gateway
///   keeps running; only the single-instance guarantee is lost, and a
///   tunnel without it beats no tunnel at all.
/// * an **unusable key** cannot happen — the key is derived from the
///   entry — but it is a configuration error, so the gateway is
///   skipped rather than started unprotected.
///
/// Every skipped gateway is named in the log with its address and its
/// tun name, so an operator can tell which one of them did not come
/// up. The locks are returned next to the settings: they belong to
/// the process, not to a session, and have to be held until the
/// process exits.
fn prepare_gateways(config: &TunConfig, config_path: &Path, lock_dir: &Path) -> Result<Prepared> {
    let mut settings = Vec::new();
    let mut locks = Vec::new();
    let mut contended = 0usize;
    let mut unusable = 0usize;
    for entry in &config.gateways {
        match instance_lock::acquire(lock_dir, &entry.lock_key()) {
            Ok(lock) => {
                locks.push(lock);
                settings.push(entry.settings(config_path));
            }
            Err(err @ LockError::Contended { .. }) => {
                contended += 1;
                log::error!(
                    "local duplicate start: the gateway '{}' (tun name '{}') is already served by another process: {err}",
                    entry.server,
                    entry.name
                );
            }
            Err(err @ LockError::System { .. }) => {
                log::warn!(
                    "{err} — the tunnel to the gateway '{}' (tun name '{}') runs without the single-instance lock",
                    entry.server,
                    entry.name
                );
                settings.push(entry.settings(config_path));
            }
            Err(err @ LockError::InvalidName { .. }) => {
                unusable += 1;
                log::error!(
                    "the instance lock of the gateway '{}' (tun name '{}') cannot be used: {err}",
                    entry.server,
                    entry.name
                );
            }
        }
    }
    if settings.is_empty() {
        // The two reasons mean different things to the operator, so
        // the message names both instead of guessing.
        let mut because = Vec::new();
        if contended > 0 {
            because.push(format!(
                "{contended} of them {} already served by another process",
                if contended == 1 { "is" } else { "are" }
            ));
        }
        if unusable > 0 {
            because.push(format!(
                "{unusable} of them cannot take their instance lock"
            ));
        }
        anyhow::bail!(
            "none of the {} configured gateways could be started — {}",
            config.gateways.len(),
            because.join(" and ")
        );
    }
    // Two gateways must not share a state file.  The pin file is a
    // trust boundary: one file for two gateways would accept a
    // certificate one of them presented for the other, and the tun
    // would then hand that gateway's token to a host it never meant
    // to talk to.  The derived names cannot collide — they carry the
    // tun's name and the address's hash — so this catches an explicit
    // path that points at another entry's file.
    let mut pins: HashMap<PathBuf, &str> = HashMap::new();
    let mut quic_failures: HashMap<PathBuf, &str> = HashMap::new();
    for entry in &config.gateways {
        let pin = entry.resolved_pin_path(config_path);
        if let Some(previous) = pins.insert(pin.clone(), entry.server.as_str()) {
            anyhow::bail!(
                "the gateways '{}' and '{}' would share the pin file '{}' — the pin file is a trust boundary, so every gateway needs its own",
                previous,
                entry.server,
                pin.display()
            );
        }
        let failure = entry.resolved_quic_failure_path(config_path);
        if let Some(previous) = quic_failures.insert(failure.clone(), entry.server.as_str()) {
            anyhow::bail!(
                "the gateways '{}' and '{}' would share the QUIC-failure record '{}' — every gateway needs its own",
                previous,
                entry.server,
                failure.display()
            );
        }
    }
    Ok(Prepared { settings, locks })
}

#[cfg(test)]
mod tests;
