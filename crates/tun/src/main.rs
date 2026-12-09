//! Pangolin tunnel node (tun) — entry point.
//!
//! Loads its config from `tun.yml` (path overridable via `--config`).
//! The previous CLI-only mode (`--server` / `--token` / `--name`) has
//! been removed: the config file is the single source of truth, and
//! keeping the surface tiny makes it obvious which knobs are tun's.
//!
//! Before it connects, the tun takes an operating-system lock on a
//! per-name lock file and holds it until the process exits: two tun
//! processes with the same name on one machine would fight over the
//! same tunnel. See `tun::instance_lock` and
//! [`docs/design/tunnel.md`](../../../docs/design/tunnel.md).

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

    // One tun per name per machine (issue #290).  The lock is taken
    // after the configuration is loaded and validated and before the
    // client connects; the guard lives until the process exits, so
    // the lock covers the whole run.
    let lock_dir = tun_cfg.resolved_lock_dir();
    let _instance_lock = take_instance_lock(&lock_dir, &tun_cfg.name)?;

    // The tunnel's protocol and its client live in the published
    // `pangolin-tun` crate (issue #159); this binary owns the
    // configuration file and hands the crate typed values.
    //
    // The trust-on-first-use pin file and the record of the last
    // failed QUIC attempt live next to the configuration file — see
    // `TunConfig::pin_path`.  A configuration that names the paths
    // explicitly wins: the packaged deployment keeps its
    // configuration in `/etc/pangolin/`, which the service user
    // cannot write to.
    //
    // The paths are resolved before the settings are built, because
    // building them moves the configuration's own fields out.
    let pin_path = tun_cfg.resolved_pin_path(&args.config);
    let quic_failure_path = tun_cfg.resolved_quic_failure_path(&args.config);
    let client = TunnelClient::new(TunSettings {
        server: tun_cfg.server,
        token: tun_cfg.token,
        name: tun_cfg.name,
        transport: tun_cfg.transport,
        pin_path,
        quic_failure_path,
    });
    client.run().await;

    Ok(())
}

/// Take the instance lock for this tun, or decide that the tunnel may
/// run without it.
///
/// The two failures are not the same kind of news:
///
/// * a **held** lock means another tun for this name is already
///   running on this machine — a local duplicate start. The tunnel
///   must not start: two processes would fight over the same session.
/// * a **system** failure (an unwritable directory, a missing
///   permission) says nothing about other processes. The tunnel keeps
///   running; only the single-instance guarantee is lost, and a
///   tunnel without it beats no tunnel at all.
fn take_instance_lock(dir: &Path, name: &str) -> Result<Option<InstanceLock>> {
    match instance_lock::acquire(dir, name) {
        Ok(lock) => Ok(Some(lock)),
        Err(err @ LockError::Contended { .. }) => {
            log::error!("local duplicate start: {err}");
            Err(err.into())
        }
        Err(err @ LockError::System { .. }) => {
            log::warn!("{err} — the tunnel runs without the single-instance lock");
            Ok(None)
        }
        // Unreachable from the binary: the configuration loader
        // refuses a name the lock cannot use, before the lock is
        // taken. It is a configuration error, so the tunnel must not
        // start.
        Err(err @ LockError::InvalidName { .. }) => {
            log::error!("{err}");
            Err(err.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use tempfile::tempdir;

    /// A lock that is already held stops the tunnel: that is a local
    /// duplicate start, and two processes would fight over the same
    /// session.
    #[test]
    fn a_held_lock_stops_the_tunnel() {
        let dir = tempdir().expect("a temporary directory");
        let _holder =
            instance_lock::acquire(dir.path(), "office").expect("the first tun takes the lock");
        let err = take_instance_lock(dir.path(), "office")
            .expect_err("a duplicate start must stop the tunnel");
        let message = err.to_string();
        assert!(
            message.contains("office"),
            "the error must name the tun: {message}"
        );
    }

    /// A lock that cannot be taken for a system reason does **not**
    /// stop the tunnel: an unusable lock directory must not take a
    /// working tunnel down.
    #[test]
    fn a_system_failure_does_not_stop_the_tunnel() {
        let dir = tempdir().expect("a temporary directory");
        // A regular file cannot be a directory, so the lock
        // directory below it cannot be created.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").expect("the blocker is written");
        let lock = take_instance_lock(&blocker.join("locks"), "office")
            .expect("a system failure must not stop the tunnel");
        assert!(lock.is_none(), "the tunnel runs without the lock");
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
