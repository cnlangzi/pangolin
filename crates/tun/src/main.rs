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
mod tests {
    // `figment::Jail` returns `Result<(), figment::Error>` from its
    // closure; the Err variant is large, but it's test-only code so we
    // silence the lint.
    #![allow(clippy::result_large_err)]
    use super::*;
    use clap::CommandFactory;
    use tempfile::tempdir;

    /// The configuration of two gateways that share a tun name — the
    /// case the multi-gateway support exists for.
    const TWO_GATEWAYS: &str = r#"
        gateways:
          - server: gw1.example.com:9001
            token: t
            name: office
          - server: gw2.example.com:9001
            token: t
            name: office
    "#;

    /// A gateway whose lock another process holds is skipped; the
    /// other gateways of the same file keep running.
    ///
    /// A duplicate start is a local fact about one node — the other
    /// gateways have nothing to do with it.
    #[test]
    fn a_held_lock_skips_only_that_gateway() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let dir = tempdir().expect("a temporary directory");
            let config = TunConfig::from_str(TWO_GATEWAYS).expect("the configuration loads");
            let _holder = instance_lock::acquire(dir.path(), &config.gateways[0].lock_key())
                .expect("the other tun takes the lock");

            let prepared =
                prepare_gateways(&config, Path::new("/etc/pangolin/tun.yml"), dir.path())
                    .expect("the free gateway still runs");
            let settings = prepared.settings;
            let locks = prepared.locks;

            assert_eq!(
                settings.len(),
                1,
                "only the gateway whose lock is free may run"
            );
            assert_eq!(settings[0].server, "gw2.example.com:9001");
            assert_eq!(locks.len(), 1, "the running gateway holds its lock");
            Ok(())
        });
    }

    /// When every gateway of the file is already served by another
    /// process, the process has nothing left to do and exits with a
    /// non-zero code.
    #[test]
    fn every_gateway_held_stops_the_process() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let dir = tempdir().expect("a temporary directory");
            let config = TunConfig::from_str(TWO_GATEWAYS).expect("the configuration loads");
            let _first =
                instance_lock::acquire(dir.path(), &config.gateways[0].lock_key()).expect("held");
            let _second =
                instance_lock::acquire(dir.path(), &config.gateways[1].lock_key()).expect("held");

            let err = prepare_gateways(&config, Path::new("/etc/pangolin/tun.yml"), dir.path())
                .expect_err("a process with nothing to run must fail");
            assert!(
                err.to_string().contains("gateway"),
                "the error must say that no gateway could be started: {err}"
            );
            Ok(())
        });
    }

    /// A lock that cannot be taken for a system reason does **not**
    /// stop the gateway: an unusable lock directory must not take a
    /// working tunnel down.
    #[test]
    fn a_system_failure_does_not_stop_the_gateway() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let dir = tempdir().expect("a temporary directory");
            let config = TunConfig::from_str(TWO_GATEWAYS).expect("the configuration loads");
            // A regular file cannot be a directory, so the lock
            // directory below it cannot be created.
            let blocker = dir.path().join("blocker");
            std::fs::write(&blocker, b"not a directory").expect("the blocker is written");

            let prepared = prepare_gateways(
                &config,
                Path::new("/etc/pangolin/tun.yml"),
                &blocker.join("locks"),
            )
            .expect("a system failure must not stop the tunnel");
            let settings = prepared.settings;
            let locks = prepared.locks;
            assert_eq!(settings.len(), 2, "both gateways keep running");
            assert!(locks.is_empty(), "no lock was taken");
            Ok(())
        });
    }

    /// Two gateways may not end up with one pin file.
    ///
    /// The pin file is a trust boundary: a certificate one gateway
    /// presented would be accepted for the other, and the tun would
    /// then hand that gateway's token to a host it never meant to
    /// talk to. The derived names cannot collide, so this is about an
    /// explicit path that points at another entry's file.
    #[test]
    fn two_gateways_may_not_share_one_pin_file() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let dir = tempdir().expect("a temporary directory");
            let config_path = Path::new("/etc/pangolin/tun.yml");
            let mut config = TunConfig::from_str(TWO_GATEWAYS).expect("the configuration loads");
            // Point the second gateway's pin file at the first one's
            // *derived* path. The loader cannot see that collision —
            // the derived paths only exist once the configuration
            // file's own directory is known — so the startup has to.
            let first_pin = config.gateways[0].resolved_pin_path(config_path);
            config.gateways[1].pin_path = Some(first_pin);

            let err = prepare_gateways(&config, config_path, dir.path())
                .expect_err("two gateways may not share a pin file");
            assert!(
                err.to_string().contains("trust boundary"),
                "the refusal must name the reason: {err}"
            );
            Ok(())
        });
    }

    /// Every gateway of the file gets its own settings, and the state
    /// files of two gateways that share a tun name stay apart.
    #[test]
    fn every_gateway_gets_its_own_settings() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let dir = tempdir().expect("a temporary directory");
            let config = TunConfig::from_str(TWO_GATEWAYS).expect("the configuration loads");

            let prepared =
                prepare_gateways(&config, Path::new("/etc/pangolin/tun.yml"), dir.path())
                    .expect("both gateways run");
            let settings = prepared.settings;

            assert_eq!(settings.len(), 2);
            assert_eq!(settings[0].server, "gw1.example.com:9001");
            assert_eq!(settings[1].server, "gw2.example.com:9001");
            assert_ne!(
                settings[0].pin_path, settings[1].pin_path,
                "two gateways must not share one pin file"
            );
            assert_ne!(settings[0].quic_failure_path, settings[1].quic_failure_path);
            Ok(())
        });
    }

    /// The release workflow gates the upload on `--version` printing
    /// the tagged version (issue #128), so the `v` prefix and the
    /// workspace version must stay in lockstep. See
    /// `cli_version_is_workspace_version_with_v_prefix` in
    /// crates/ngx/src/main.rs — both binaries answer the same way.
    #[test]
    fn cli_version_is_workspace_version_with_v_prefix() {
        let cmd = Args::command();
        assert_eq!(
            cmd.get_version(),
            Some(concat!("v", env!("CARGO_PKG_VERSION")))
        );
    }

    /// The workflow matches the pushed tag against
    /// `^v(\d+\.\d+\.\d+…)$` and then asserts the binary reports
    /// `v<tag version>` — so the reported version has to be a
    /// `v`-prefixed semver, not merely a string containing a `v`.
    #[test]
    fn cli_version_is_a_v_prefixed_semver() {
        let cmd = Args::command();
        let version = cmd
            .get_version()
            .expect("the clap command declares a version");
        let core = version
            .strip_prefix('v')
            .expect("the version starts with 'v'")
            .split(['-', '+'])
            .next()
            .unwrap_or_default();
        let parts: Vec<&str> = core.split('.').collect();
        assert_eq!(
            parts.len(),
            3,
            "version '{version}' is not major.minor.patch"
        );
        assert!(
            parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
            "version '{version}' has a non-numeric component"
        );
    }
}
