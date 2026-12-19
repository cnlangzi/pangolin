// `figment::Jail` returns `Result<(), figment::Error>` from its
// closure; the Err variant is large, but it's test-only code so we
// silence the lint.
#![allow(clippy::result_large_err)]

use super::*;

use crate::test_env::with_clean_env;

// Tests that exercise `TunConfig::from_str` go through
// `with_clean_env`. It (a) clears the ambient env so a leaked
// `TUN_*` from the developer's shell or the Makefile's `.env`-export
// can't pollute the YAML expectations, and (b) holds a **lock** so
// parallel tests don't race on env state.
//
// The lock is the point, and it is not the jail that provides it:
// `figment::Jail` mutates the environment of the **process**, and
// the tests of this binary run in parallel threads. A test that read
// the configuration while another one cleared the environment read one
// that nobody set up — the CI run of issue #338 failed exactly that
// way ("name office should be valid"). The hand-rolled `ENV_LOCK`
// mutex this file used to keep is what the jail does **not** replace.

/// A configuration read waits for the environment (issue #338).
///
/// The loader reads the `TUN_*` variables of the **process**. A test
/// that reads them while another test is inside the jail — which
/// wipes the environment — reads one that nobody set up: the CI run
/// of issue #338 failed with "name office should be valid" for
/// exactly that reason.
///
/// The read therefore happens **inside** the jail, under its lock.
#[test]
fn a_configuration_read_waits_for_the_environment() {
    use std::sync::mpsc;
    use std::time::Duration;

    let (held_tx, held_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let holder = std::thread::spawn(move || {
        figment::Jail::expect_with(|jail| {
            jail.set_env("TUN_GATEWAYS", r#"[{server="x:1",token="t",name="other"}]"#);
            held_tx
                .send(())
                .expect("the holder announces the environment");
            release_rx.recv().expect("the holder waits");
            Ok(())
        })
    });
    held_rx.recv().expect("the holder has the environment");

    // The read is jailed: it waits for the holder to be done.
    let read_name = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let reader_name = read_name.clone();
    let reader = std::thread::spawn(move || {
        with_clean_env(|_| {
            let cfg =
                TunConfig::from_str("gateways:\n  - server: x:1\n    token: t\n    name: office\n")
                    .expect("the configuration loads");
            *reader_name.lock().expect("the name is written") = cfg.gateways[0].name.clone();
            Ok(())
        })
    });

    std::thread::sleep(Duration::from_millis(250));
    assert!(
        !reader.is_finished(),
        "the configuration was read while another test held the environment"
    );

    release_tx.send(()).expect("the holder is released");
    reader.join().expect("the reader is done");
    assert_eq!(
        read_name.lock().expect("the name is read").as_str(),
        "office",
        "the reader must see the configuration it wrote"
    );
    holder.join().expect("the holder is done");
}

/// A configuration file with two gateways describes two nodes, and
/// the tun opens one session for each of them.
///
/// The second entry carries none of the optional keys, so it gets
/// the default transport and no paths of its own — the paths are
/// derived per entry, from the entry's identity.
#[test]
fn several_gateway_entries_are_parsed() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gw1.example.com:9001
                    token: "secret-one"
                    name: office
                    transport: quic
                  - server: gw2.example.com:9001
                    token: "secret-two"
                    name: office
            "#;
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.gateways.len(), 2);
        assert_eq!(c.gateways[0].server, "gw1.example.com:9001");
        assert_eq!(c.gateways[0].token, "secret-one");
        assert_eq!(c.gateways[0].name, "office");
        assert_eq!(c.gateways[0].transport, TransportSelector::Quic);
        assert_eq!(c.gateways[1].server, "gw2.example.com:9001");
        assert_eq!(c.gateways[1].transport, TransportSelector::Auto);
        assert_eq!(c.gateways[1].pin_path, None);
        assert_eq!(c.gateways[1].quic_failure_path, None);
        Ok(())
    });
}

/// A tun with nothing to connect to is a misconfiguration, not a
/// mode: the process refuses to start.
#[test]
fn an_empty_gateway_list_is_refused() {
    with_clean_env(|_jail| {
        let err = TunConfig::from_str("gateways: []").unwrap_err().to_string();
        assert!(err.contains("gateways"), "unexpected: {err}");
        Ok(())
    });
}

/// The same gateway twice with the same name is one node
/// configured twice — the second session would fight the first
/// one for the same row in the gateway's `tun` table.
#[test]
fn a_duplicate_server_and_name_pair_is_refused() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gw1.example.com:9001
                    token: t
                    name: office
                  - server: gw1.example.com:9001
                    token: t
                    name: office
            "#;
        let err = TunConfig::from_str(s).unwrap_err().to_string();
        assert!(err.contains("twice"), "unexpected: {err}");
        Ok(())
    });
}

/// The same name on two gateways is two nodes: the name is the
/// primary key of one gateway's `tun` table, not of the whole
/// fleet. This is the case the multi-gateway support exists for.
#[test]
fn the_same_name_on_two_gateways_is_accepted() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gw1.example.com:9001
                    token: t
                    name: office
                  - server: gw2.example.com:9001
                    token: t
                    name: office
            "#;
        let c = TunConfig::from_str(s).expect("the same name on two gateways is legal");
        assert_eq!(c.gateways.len(), 2);
        Ok(())
    });
}

/// The name rules travel with the entry: an entry with a name the
/// gateway would reject is refused at load time.
#[test]
fn an_entry_with_an_invalid_name_is_refused() {
    with_clean_env(|_jail| {
        for (name, expected) in [
            ("Office", "lowercase"),
            ("12345", "purely numeric"),
            ("a name", "lowercase"),
        ] {
            let s = format!("gateways:\n  - server: gw:9001\n    token: t\n    name: \"{name}\"\n");
            let err = TunConfig::from_str(&s).unwrap_err().to_string();
            assert!(
                err.contains(expected),
                "the name {name:?} must be refused: {err}"
            );
        }
        Ok(())
    });
}

/// A name longer than 32 characters is refused: the gateway
/// stores it in a column of that width.
#[test]
fn an_entry_with_an_over_long_name_is_refused() {
    with_clean_env(|_jail| {
        let name = "a".repeat(33);
        let s = format!("gateways:\n  - server: gw:9001\n    token: t\n    name: {name}\n");
        let err = TunConfig::from_str(&s).unwrap_err().to_string();
        assert!(err.contains("32"), "unexpected: {err}");
        Ok(())
    });
}

/// Two entries must not name the same pin file.
///
/// The pin file is a trust boundary: one file for two gateways
/// would accept a certificate one of them presented for the
/// other, and the tun would then hand that gateway's token to a
/// host it never meant to talk to. Copying the packaged entry —
/// which names its paths explicitly — is the natural way to run
/// into it.
#[test]
fn two_entries_may_not_share_one_pin_file() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gw1.example.com:9001
                    token: t
                    name: office
                    pin_path: /var/lib/pangolin-tun/tun.pins
                  - server: gw2.example.com:9001
                    token: t
                    name: office
                    pin_path: /var/lib/pangolin-tun/tun.pins
            "#;
        let err = TunConfig::from_str(s).unwrap_err().to_string();
        assert!(
            err.contains("trust boundary"),
            "the refusal must name the reason: {err}"
        );
        Ok(())
    });
}

/// The same goes for the QUIC-failure record: it belongs to one
/// gateway's UDP reachability, not to another's.
#[test]
fn two_entries_may_not_share_one_quic_failure_record() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gw1.example.com:9001
                    token: t
                    name: office
                    quic_failure_path: /var/lib/pangolin-tun/tun.quic-fail
                  - server: gw2.example.com:9001
                    token: t
                    name: office
                    quic_failure_path: /var/lib/pangolin-tun/tun.quic-fail
            "#;
        let err = TunConfig::from_str(s).unwrap_err().to_string();
        assert!(
            err.contains("QUIC-failure record"),
            "the refusal must name the file: {err}"
        );
        Ok(())
    });
}

/// Two spellings of one gateway are one node: a host name is
/// case-insensitive and a trailing dot names the same host.
///
/// The old lock was keyed by the tun's name alone and so caught
/// this; the composite key has to keep catching it, or two
/// processes can hold two locks for the same node.
#[test]
fn two_spellings_of_one_gateway_are_one_node() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: GW1.example.com:9001
                    token: t
                    name: office
                  - server: gw1.example.com:9001
                    token: t
                    name: office
            "#;
        let err = TunConfig::from_str(s).unwrap_err().to_string();
        assert!(
            err.contains("twice"),
            "the two spellings must be one node: {err}"
        );
        Ok(())
    });
}

/// The two spellings also have to end up with one lock and one
/// pin file — the identity is what the names are built from.
#[test]
fn two_spellings_of_one_gateway_share_one_lock_and_one_pin_file() {
    let first = GatewayEntry {
        server: "GW1.example.com:9001".to_string(),
        token: "t".to_string(),
        name: "office".to_string(),
        transport: TransportSelector::Auto,
        pin_path: None,
        quic_failure_path: None,
    };
    let mut second = first.clone();
    second.server = "gw1.example.com:9001".to_string();

    assert_eq!(first.lock_key(), second.lock_key());
    let config_path = Path::new("/etc/pangolin/tun.yml");
    assert_eq!(
        first.resolved_pin_path(config_path),
        second.resolved_pin_path(config_path)
    );
}

/// The retired environment variables are reported: the loader
/// drops them without a word, so an operator who upgrades with
/// `TUN_TOKEN` still set would otherwise authenticate with the
/// file's own token.
#[test]
fn the_retired_environment_variables_are_reported() {
    with_clean_env(|jail| {
        jail.set_env("TUN_TOKEN", "dev");
        jail.set_env("TUN_GATEWAYS", "[]");
        let stale = stale_env_keys();
        assert!(
            stale.iter().any(|key| key == "TUN_TOKEN"),
            "the retired variable must be reported: {stale:?}"
        );
        assert!(
            !stale.iter().any(|key| key == "TUN_GATEWAYS"),
            "a live variable must not be reported: {stale:?}"
        );
        Ok(())
    });
}

/// The old flat format is not supported: the file has to name its
/// gateways. The loader's own error is the whole diagnostic —
/// the migration is described in `docs/configuration.md`.
#[test]
fn the_old_flat_format_is_refused() {
    with_clean_env(|_jail| {
        let s = r#"
                server: gateway.local:8080
                token: "secret-abc"
                name: office
            "#;
        let err = TunConfig::from_str(s).unwrap_err().to_string();
        assert!(err.contains("gateways"), "unexpected: {err}");
        Ok(())
    });
}

/// Two entries that share a name but not a gateway do not share a
/// pin file.
///
/// The pin file is a trust boundary: a certificate one gateway
/// presented would be accepted for the other gateway if the two
/// shared it, and the tun would then send that gateway's token to
/// a host it never meant to talk to.
#[test]
fn two_entries_with_the_same_name_derive_different_state_paths() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gw1.example.com:9001
                    token: t
                    name: office
                  - server: gw2.example.com:9001
                    token: t
                    name: office
            "#;
        let c = TunConfig::from_str(s).unwrap();
        let config_path = Path::new("/etc/pangolin/tun.yml");
        let first = c.gateways[0].resolved_pin_path(config_path);
        let second = c.gateways[1].resolved_pin_path(config_path);
        assert_ne!(
            first, second,
            "two gateways must not share one pin file: {first:?} / {second:?}"
        );
        // The name still says which node the file belongs to, so
        // an operator can tell the files apart in a directory.
        assert!(
            first.to_string_lossy().contains("office"),
            "the pin file must carry the tun's name: {first:?}"
        );
        assert_eq!(first.parent(), Some(Path::new("/etc/pangolin")));
        Ok(())
    });
}

/// The QUIC-failure record is per gateway for the same reason the
/// pin file is: one gateway's blocked UDP must not keep the other
/// gateway's tun from probing QUIC.
#[test]
fn two_entries_with_the_same_name_derive_different_quic_failure_paths() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gw1.example.com:9001
                    token: t
                    name: office
                  - server: gw2.example.com:9001
                    token: t
                    name: office
            "#;
        let c = TunConfig::from_str(s).unwrap();
        let config_path = Path::new("/etc/pangolin/tun.yml");
        assert_ne!(
            c.gateways[0].resolved_quic_failure_path(config_path),
            c.gateways[1].resolved_quic_failure_path(config_path)
        );
        Ok(())
    });
}

/// A configuration that names the paths uses exactly those paths
/// — the derived ones are ignored.
#[test]
fn configured_state_paths_win_over_the_derived_ones() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gw1.example.com:9001
                    token: t
                    name: office
                    pin_path: /var/lib/pangolin-tun/gw1.pins
                    quic_failure_path: /var/lib/pangolin-tun/gw1.quic-fail
            "#;
        let c = TunConfig::from_str(s).unwrap();
        let config_path = Path::new("/etc/pangolin/tun.yml");
        assert_eq!(
            c.gateways[0].resolved_pin_path(config_path),
            PathBuf::from("/var/lib/pangolin-tun/gw1.pins")
        );
        assert_eq!(
            c.gateways[0].resolved_quic_failure_path(config_path),
            PathBuf::from("/var/lib/pangolin-tun/gw1.quic-fail")
        );
        Ok(())
    });
}

/// The lock key tells two nodes apart even when they share a
/// name — and it stays inside the charset the lock accepts, so
/// the lock file cannot escape its directory.
#[test]
fn the_lock_key_separates_two_gateways_with_the_same_name() {
    let first = GatewayEntry {
        server: "gw1.example.com:9001".to_string(),
        token: "t".to_string(),
        name: "office".to_string(),
        transport: TransportSelector::Auto,
        pin_path: None,
        quic_failure_path: None,
    };
    let mut second = first.clone();
    second.server = "gw2.example.com:9001".to_string();

    assert_ne!(first.lock_key(), second.lock_key());
    for key in [first.lock_key(), second.lock_key()] {
        assert!(
            key.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'),
            "the lock key must match the lock's charset: {key}"
        );
        assert!(
            key.len() <= instance_lock::MAX_LOCK_KEY,
            "the lock key is too long: {key}"
        );
    }
}

/// A long address does not make the file names longer than a path
/// component may be.
#[test]
fn a_long_address_stays_inside_the_file_name_budget() {
    let entry = GatewayEntry {
        server: format!("{}.example.com:9001", "a".repeat(253)),
        token: "t".to_string(),
        name: "office".to_string(),
        transport: TransportSelector::Auto,
        pin_path: None,
        quic_failure_path: None,
    };
    let config_path = Path::new("/etc/pangolin/tun.yml");
    let pins = entry.resolved_pin_path(config_path);
    let file_name = pins.file_name().expect("the pin file has a name");
    assert!(
        file_name.len() <= MAX_FILE_NAME,
        "the pin file name is too long: {}",
        file_name.len()
    );
    assert!(
        entry.lock_key().len() <= instance_lock::MAX_LOCK_KEY,
        "the lock key is too long"
    );
}

#[test]
fn default_config_uses_empty_required_fields() {
    // No "auto-fill" for required fields — empty defaults are
    // surface-level obvious to a misconfigured operator.
    let c = TunConfig::default();
    assert!(c.gateways.is_empty());
    assert_eq!(c.lock_dir, None);
    assert_eq!(c.log.level, "info");
    assert_eq!(c.log.file, "");
}

/// The transport selector defaults to `auto` — the tun prefers
/// QUIC and falls back to the WebSocket/TCP transport.
#[test]
fn transport_defaults_to_auto() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: "secret-abc"
                    name: office
            "#;
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.gateways[0].transport, TransportSelector::Auto);
        Ok(())
    });
}

/// The shipped `tun.yml` must parse with the real loader and name
/// a transport the loader accepts (issue #165).
///
/// The release archive carries this file, so an operator receives
/// it as the starting point: every key it carries has to survive
/// the same load path the binary uses, and the transport it names
/// has to be one of the three the selector accepts.
///
/// The transport is asserted on the *parsed document* as well: a
/// file that does not carry the key still parses — the selector
/// defaults to `auto` — so only the document can tell "the
/// operator was shown the knob" from "the operator was not". A
/// raw substring match would not do either: the header's
/// env-override example mentions `transport:` in a comment.
#[test]
fn the_shipped_example_config_parses() {
    let shipped = include_str!("../../../../tun.yml");
    let figment = Figment::new().merge(Yaml::string(shipped));
    let document = figment
        .find_value("gateways")
        .expect("tun.yml must carry a `gateways:` list");
    let entries = document
        .as_array()
        .expect("`gateways:` must be a list of the gateways to connect to");
    assert!(
        !entries.is_empty(),
        "tun.yml must name at least one gateway to connect to"
    );
    for entry in entries {
        assert!(
            entry.find_ref("transport").is_some(),
            "every entry of tun.yml must carry a `transport:` key — the tun implements it, \
                 so an operator who reads only the shipped file has to learn that it exists"
        );
    }

    with_clean_env(|_jail| {
        let c = TunConfig::from_str(shipped).expect("tun.yml must parse");
        assert_eq!(c.gateways.len(), 1);
        assert_eq!(c.gateways[0].transport, TransportSelector::Auto);
        // The three connection fields are required — `validate`
        // bails on an empty one, so the `expect` above is their
        // assertion.
        Ok(())
    });
}

/// The selector accepts the three documented values.
#[test]
fn transport_selector_accepts_the_three_values() {
    for (value, expected) in [
        ("auto", TransportSelector::Auto),
        ("quic", TransportSelector::Quic),
        ("tcp", TransportSelector::Tcp),
    ] {
        with_clean_env(|_jail| {
            let s = format!(
                "gateways:\n  - server: gateway.local:8080\n    token: t\n    name: office\n    transport: {value}\n"
            );
            let c = TunConfig::from_str(&s).unwrap();
            assert_eq!(c.gateways[0].transport, expected);
            Ok(())
        });
    }
}

/// The selector is reachable through the `TUN_*` environment
/// override — but only for the whole list, because an env var
/// cannot address one element of it.
#[test]
fn the_transport_is_reachable_through_the_env_override() {
    with_clean_env(|jail| {
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: t
                    name: office
            "#;
        jail.set_env(
            "TUN_GATEWAYS",
            r#"[{server="gateway.local:8080",token="t",name="office",transport="quic"}]"#,
        );
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.gateways[0].transport, TransportSelector::Quic);
        Ok(())
    });
}

/// The whole gateway list is reachable through the `TUN_*`
/// override, which is how a deployment injects its gateways
/// without touching the file.
#[test]
fn the_gateway_list_is_reachable_through_the_env_override() {
    with_clean_env(|jail| {
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: t
                    name: office
            "#;
        jail.set_env(
            "TUN_GATEWAYS",
            r#"[{server="gw1:9001",token="one",name="office"},{server="gw2:9001",token="two",name="office"}]"#,
        );
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.gateways.len(), 2);
        assert_eq!(c.gateways[0].server, "gw1:9001");
        assert_eq!(c.gateways[1].server, "gw2:9001");
        Ok(())
    });
}

/// An env var cannot address one element of the gateway list.
///
/// `TUN_GATEWAYS__0__TOKEN` nests into a *map* under `gateways`,
/// and the map replaces the list — the loader then finds a map
/// where it expects a list and refuses the file. This is why the
/// documented override is the whole list in one variable; the
/// test pins the reason the documentation gives.
#[test]
fn an_env_var_cannot_address_one_element_of_the_gateway_list() {
    with_clean_env(|jail| {
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: t
                    name: office
            "#;
        jail.set_env("TUN_GATEWAYS__0__TOKEN", "other");
        let err = TunConfig::from_str(s).expect_err("an indexed env override cannot be read");
        // The behaviour, not the loader's wording: the indexed
        // variable nests into a map, the map replaces the list, and
        // the loader refuses what it finds.
        assert!(
            err.to_string().to_lowercase().contains("gateways"),
            "the refusal must name the key it could not read: {err}"
        );
        Ok(())
    });
}

/// An unknown transport value is rejected at load time rather than
/// at the first connect.
#[test]
fn unknown_transport_value_is_rejected() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: t
                    name: office
                    transport: carrier-pigeon
            "#;
        assert!(TunConfig::from_str(s).is_err());
        Ok(())
    });
}

/// The lock lands in the platform's runtime directory when the
/// configuration does not name one.
///
/// The default is deliberately **per user**: the lock belongs to
/// the process, and two users on one machine may each run a tun
/// with the same name. A deployment that wants one tun per name
/// for the whole machine names a shared `lock_dir:`.
#[test]
fn an_absent_lock_directory_falls_back_to_the_platform_default() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: t
                    name: office
            "#;
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.lock_dir, None);
        let dir = c.resolved_lock_dir();
        if cfg!(windows) {
            // %LOCALAPPDATA%\Pangolin\lock — the jail cleared
            // LOCALAPPDATA, so the temporary directory stands in.
            // `ends_with` matches whole path components, so the
            // two are compared as one path.
            assert!(
                dir.ends_with(Path::new("Pangolin").join("lock")),
                "unexpected default lock directory: {}",
                dir.display()
            );
        } else {
            assert_eq!(dir, PathBuf::from("/tmp"));
        }
        Ok(())
    });
}

/// On Unix the runtime directory is the default — it is the one
/// directory the user is guaranteed to own.
#[test]
#[cfg(unix)]
fn the_runtime_directory_is_the_default_lock_directory() {
    with_clean_env(|jail| {
        jail.set_env("XDG_RUNTIME_DIR", "/run/user/1000");
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: t
                    name: office
            "#;
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.resolved_lock_dir(), PathBuf::from("/run/user/1000"));
        Ok(())
    });
}

/// A configuration that names the lock directory uses exactly that
/// directory — the default is ignored.
#[test]
fn a_configured_lock_directory_wins_over_the_default() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: t
                    name: office
                lock_dir: /var/lib/pangolin-tun/lock
            "#;
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(
            c.resolved_lock_dir(),
            PathBuf::from("/var/lib/pangolin-tun/lock")
        );
        Ok(())
    });
}

/// The lock directory is reachable through the `TUN_*` override,
/// like every other key of the file.
#[test]
fn the_lock_directory_is_reachable_through_the_env_override() {
    with_clean_env(|jail| {
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: t
                    name: office
            "#;
        jail.set_env("TUN_LOCK_DIR", "/var/run/pangolin");
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.resolved_lock_dir(), PathBuf::from("/var/run/pangolin"));
        Ok(())
    });
}

/// The configuration template the `pangolin-tun` package installs
/// has to parse with the real loader.
///
/// The package ships this file as a conffile, and the tunnel node
/// reads it at startup: a template the loader rejects is a package
/// that installs a configuration the service cannot read.
///
/// The template ships with an empty `token` — the operator has to
/// fill it in — and the loader refuses an empty token.  The
/// template is therefore parsed twice: once as it ships, to pin
/// that the empty token is the *only* thing that keeps it from
/// loading, and once with a token, to prove the rest of the file
/// is well formed.
#[test]
fn the_packaged_config_template_parses_with_the_real_loader() {
    let template = include_str!("../../../../packaging/config/tun.yml");

    with_clean_env(|_jail| {
        let empty = TunConfig::from_str(template).expect_err("an empty token must be refused");
        assert!(
            empty.to_string().contains("token"),
            "the empty token must be the reason the template does not load: {empty}"
        );

        let filled = template.replace("token: \"\"", "token: \"a-real-token\"");
        let c = TunConfig::from_str(&filled).expect("the packaged tun.yml must parse");

        assert_eq!(c.gateways.len(), 1);
        assert_eq!(c.gateways[0].server, "127.0.0.1:9001");
        assert_eq!(c.gateways[0].name, "local");
        assert_eq!(c.gateways[0].transport, TransportSelector::Auto);
        // The pin file and the QUIC-failure record have to live
        // under /var/lib: the derived path would put them next to
        // the configuration file in /etc/pangolin, which the
        // service user cannot write to.
        assert_eq!(
            c.gateways[0].resolved_pin_path(Path::new("/etc/pangolin/tun.yml")),
            PathBuf::from("/var/lib/pangolin-tun/tun.pins")
        );
        assert_eq!(
            c.gateways[0].resolved_quic_failure_path(Path::new("/etc/pangolin/tun.yml")),
            PathBuf::from("/var/lib/pangolin-tun/tun.quic-fail")
        );
        Ok(())
    });
}

#[test]
fn parse_minimal_yaml() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gateway.local:8080
                    token: "secret-abc"
                    name: office
            "#;
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.gateways.len(), 1);
        assert_eq!(c.gateways[0].server, "gateway.local:8080");
        assert_eq!(c.gateways[0].token, "secret-abc");
        assert_eq!(c.gateways[0].name, "office");
        assert_eq!(c.log.level, "info");
        Ok(())
    });
}

#[test]
fn parse_full_yaml() {
    with_clean_env(|jail| {
        let s = r#"
                gateways:
                  - server: gateway.example.com:8443
                    token: file-token
                    name: home

                log:
                  level: debug
                  file: "/var/log/pangolin-tun.log"
            "#;
        // Env override beats the file value: the whole gateway
        // list is overridden by TUN_GATEWAYS. `jail.set_env` is
        // scoped to the jail's lifetime — no manual cleanup
        // needed.
        jail.set_env(
            "TUN_GATEWAYS",
            r#"[{server="gateway.example.com:8443",token="injected-token",name="home"}]"#,
        );
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.gateways[0].server, "gateway.example.com:8443");
        assert_eq!(c.gateways[0].token, "injected-token");
        assert_eq!(c.gateways[0].name, "home");
        assert_eq!(c.log.level, "debug");
        assert_eq!(c.log.file, "/var/log/pangolin-tun.log");
        Ok(())
    });
}

/// A `tls:` section left over in an operator's `tun.yml` keeps
/// loading.
///
/// The `tls:` section was a schema extension that the client
/// never read (issue #39) and the field is gone with the
/// in-tree client (issue #159). The configuration does not use
/// `deny_unknown_fields`, so the key is ignored rather than
/// refused — an existing file must not stop working.
#[test]
fn a_leftover_tls_section_is_ignored() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: gateway.example.com:9443
                    token: t
                    name: home
                    tls:
                      verify: true
                      ca_file: /etc/pangolin/ca.pem
            "#;
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.gateways[0].server, "gateway.example.com:9443");
        assert_eq!(c.gateways[0].name, "home");
        Ok(())
    });
}

#[test]
fn env_overrides_nested_log_level() {
    // TUN_LOG__LEVEL splits on `__` → `log.level`.
    with_clean_env(|jail| {
        let s = r#"
                gateways:
                  - server: x:1
                    token: t
                    name: office
            "#;
        jail.set_env("TUN_LOG__LEVEL", "warn");
        let c = TunConfig::from_str(s).unwrap();
        assert_eq!(c.log.level, "warn");
        Ok(())
    });
}

#[test]
fn rejects_empty_token() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: x:1
                    token: ""
                    name: office
            "#;
        let err = TunConfig::from_str(s).unwrap_err().to_string();
        assert!(err.contains("token"), "unexpected: {}", err);
        Ok(())
    });
}

#[test]
fn rejects_empty_server() {
    with_clean_env(|_jail| {
        let s = r#"
                gateways:
                  - server: ""
                    token: t
                    name: office
            "#;
        let err = TunConfig::from_str(s).unwrap_err().to_string();
        assert!(err.contains("server"), "unexpected: {}", err);
        Ok(())
    });
}

#[test]
fn accepts_all_valid_name_chars() {
    with_clean_env(|_| {
        for name in ["office", "home-1", "site_2", "abc-123_xyz"] {
            let s = format!("gateways:\n  - server: x:1\n    token: t\n    name: {name}\n");
            assert!(
                TunConfig::from_str(&s).is_ok(),
                "name {} should be valid",
                name
            );
        }
        Ok(())
    });
}
