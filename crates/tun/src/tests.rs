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

        let prepared = prepare_gateways(&config, Path::new("/etc/pangolin/tun.yml"), dir.path())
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

        let prepared = prepare_gateways(&config, Path::new("/etc/pangolin/tun.yml"), dir.path())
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
