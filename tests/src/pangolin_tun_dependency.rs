//! Regression tests for the `pangolin-tun` dependency swap (issue #159).
//!
//! The tunnel's wire protocol and its client used to live in this
//! repository — the protocol at `crates/pangolin-core/src/tunnel.rs`
//! (plus `crates/pangolin-core/src/tunnel/`) and the client at
//! `crates/tun/src/client.rs`.  They are now the published crate
//! `pangolin-tun` on crates.io, consumed from the registry, and the
//! in-tree copies are gone.
//!
//! Two copies of one contract drift, and nothing in the compiler
//! notices the drift: the wire format still compiles, the tests still
//! pass, and a gateway and a tun that were not upgraded together
//! fail at runtime instead of at build time.  These tests are the
//! cheap, offline guard against that — they parse the manifests and
//! the lockfile and assert that *this* repository keeps no second
//! copy of the protocol.
//!
//! They deliberately duplicate none of the crate's own tests: the
//! crate's suite asserts the behaviour of the code, these assert the
//! shape of the repository that consumes it — the version it consumes
//! and the surface that version has to carry.
//!
//! Like the `knownbots` dependency tests (issue #146), they need
//! neither the `integration` feature nor a real binary, so they run
//! in the day-to-day `cargo test --workspace` / `make lint` cycle.

use std::path::{Path, PathBuf};

use crate::common::{lock_entry, lock_packages, parse_toml, repo_root, workspace_dependencies};

/// The dependency the gateway and the tun consume.
const CRATE: &str = "pangolin-tun";

/// The published artefact's checksum — the `sha256` of the `.crate`
/// file on crates.io.
///
/// A re-publish of 0.4.1 under different content would not resolve to
/// the same checksum, and cargo would refuse the lockfile.
const CHECKSUM: &str = "b76964c0ac24b3d19631737316c67288622a195cbbc6673fef02e422f7474ad7";

/// The version the lockfile must resolve.
const VERSION: &str = "0.4.1";

/// Every Rust file under `dir`, recursively.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(rust_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out
}

/// The in-tree copy is gone: the protocol module, the client, the
/// directory that would hold a vendored crate and the workspace
/// member that pointed at it.
///
/// This is the failure the whole change is about — a second copy of
/// the protocol creeping back into this repository, where it would
/// drift away from the published crate.
#[test]
fn the_in_tree_tunnel_protocol_is_gone() {
    let root = repo_root();

    assert!(
        !root.join("crates/pangolin-core/src/tunnel.rs").exists(),
        "crates/pangolin-core/src/tunnel.rs must be gone — the protocol is published"
    );
    assert!(
        !root.join("crates/pangolin-core/src/tunnel").exists(),
        "crates/pangolin-core/src/tunnel/ must be gone — the protocol is published"
    );
    assert!(
        !root.join("crates/tun/src/client.rs").exists(),
        "crates/tun/src/client.rs must be gone — the client is published"
    );
    assert!(
        !root.join("crates/pangolin-tun").exists(),
        "crates/pangolin-tun/ must be gone — the crate is published"
    );

    let manifest = parse_toml("Cargo.toml");
    let members = manifest
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
        .expect("Cargo.toml has a [workspace].members array");
    assert!(
        !members
            .iter()
            .filter_map(|m| m.as_str())
            .any(|m| { m.contains("pangolin-tun") || m.contains("pangolin_tun") }),
        "the workspace must not have a pangolin-tun member — the crate is consumed from the registry"
    );
}

/// No file under `crates/` may still reach for the in-tree protocol.
///
/// The module is deleted, so the import would not compile — but the
/// point of this assertion is the *message*: it names the mistake
/// (a leftover import of the deleted module) instead of leaving the
/// reader to work it out from a compiler error somewhere else.
///
/// The match is on the **import form**, not on the bare path: this
/// repository's convention is to name retired paths in prose (a
/// comment explaining what the tunnel's client used to do), and a
/// guard that fired on any occurrence would turn such a sentence into
/// a red build.
#[test]
fn no_crate_imports_the_in_tree_tunnel_module() {
    let root = repo_root();
    let crates_dir = root.join("crates");

    for file in rust_files(&crates_dir) {
        let source = std::fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        for (number, line) in source.lines().enumerate() {
            let trimmed = line.trim_start();
            let import = trimmed
                .strip_prefix("pub use ")
                .or_else(|| trimmed.strip_prefix("use "));
            let names_the_module = import.is_some_and(|rest| {
                rest.contains("pangolin_core::tunnel") || rest.contains("pangolin_core::{tunnel")
            });
            assert!(
                !names_the_module,
                "{}:{} still imports pangolin_core::tunnel — the protocol is published as pangolin-tun",
                file.strip_prefix(&root).unwrap_or(&file).display(),
                number + 1
            );
        }
    }
}

/// The workspace's version requirement for `CRATE`.
///
/// The manifest writes the dependency as a table (`{ version = … }`),
/// but a plain string carries the same requirement — and a test that
/// guards the requirement must not fail because the manifest spells
/// it the other way.
fn requirement() -> String {
    let dependencies = workspace_dependencies();
    let dependency = dependencies
        .get(CRATE)
        .unwrap_or_else(|| panic!("the workspace must manage the {CRATE} dependency"));
    match dependency {
        toml::Value::String(version) => version.clone(),
        table => table
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("the {CRATE} dependency must carry a version requirement"))
            .to_string(),
    }
}

/// The workspace depends on the **published** crate: a version
/// requirement, not a path.
///
/// The requirement is a caret on the 0.4 line (issue #291).  0.4.0 is
/// the release that carries **protocol version 3** — the tun reports
/// its pid and its host name alongside the token, and the gateway
/// records them as the session's diagnostics.  A `path` key would mean
/// the in-tree copy crept back.
#[test]
fn the_workspace_depends_on_the_published_crate() {
    let manifest = parse_toml("Cargo.toml");
    let dependency = manifest
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(|d| d.get(CRATE))
        .unwrap_or_else(|| panic!("the workspace must manage the {CRATE} dependency"));

    assert!(
        dependency.get("path").is_none(),
        "{CRATE} must not be a path dependency — it is published"
    );
    let version = requirement();
    assert!(
        version.starts_with("0.4"),
        "the {CRATE} dependency must ask for the 0.4 line, got {version:?}"
    );
}

/// The requirement must not admit a release that carries the
/// high-concurrency defects of issue #339.
///
/// 0.4.0 dropped streams on the yamux fallback channel, deadlocked
/// `relay_bidirectional` under full duplex and carried quinn's
/// default limit of 100 concurrent QUIC streams.  A requirement of
/// `"0.4"` admits 0.4.0, so a re-resolution that fell back to it
/// would put the defects back; the manifest names 0.4.1 as the
/// floor instead.
///
/// The check is `semver`'s: a hand-rolled comparator would have to
/// reimplement the caret rules, and the requirement is a caret.
#[test]
fn the_requirement_does_not_admit_the_buggy_release() {
    let version = requirement();
    let requirement = semver::VersionReq::parse(&version)
        .unwrap_or_else(|e| panic!("{version} is not a semver requirement: {e}"));
    assert!(
        !requirement.matches(&semver::Version::new(0, 4, 0)),
        "the {CRATE} requirement {version} admits 0.4.0 — that release carries the \
         stream-limit and relay defects of issue #339"
    );
}

/// Every consumer inherits the dependency — none of them declares a
/// version of its own.
///
/// One place names the version, so a second consumer cannot pick a
/// different one and silently fork the protocol.
#[test]
fn the_consumers_inherit_the_dependency() {
    for consumer in [
        "crates/pangolin-core/Cargo.toml",
        "crates/ngx/Cargo.toml",
        "crates/tun/Cargo.toml",
        "tests/Cargo.toml",
    ] {
        let manifest = parse_toml(consumer);
        let declared = manifest
            .get("dependencies")
            .and_then(|d| d.get(CRATE))
            .and_then(|d| d.as_table())
            .unwrap_or_else(|| panic!("{consumer} must depend on {CRATE}"));

        assert_eq!(
            declared.get("workspace").and_then(|w| w.as_bool()),
            Some(true),
            "{consumer} must inherit the workspace dependency: {declared:?}"
        );
        assert!(
            !declared.contains_key("path"),
            "{consumer} must not point at a path — the crate is published"
        );
        assert!(
            !declared.contains_key("version"),
            "{consumer} must not declare a version of its own — the workspace names it"
        );
    }
}

/// The lockfile resolves the crate from the registry, at the
/// published version.
#[test]
fn the_lockfile_resolves_pangolin_tun_from_the_registry() {
    let packages = lock_packages();
    let entry = lock_entry(&packages, CRATE);

    let source = entry
        .get("source")
        .and_then(|s| s.as_str())
        .unwrap_or_else(|| panic!("{CRATE} must come from a registry, not from a path"));
    assert!(
        source.contains("crates.io-index"),
        "{CRATE} must resolve from crates.io, got {source:?}"
    );
    assert_eq!(
        entry.get("version").and_then(|v| v.as_str()),
        Some(VERSION),
        "the locked {CRATE} must be the published {VERSION}"
    );
}

/// The locked checksum is the published artefact's checksum.
#[test]
fn the_locked_checksum_is_the_published_artefact() {
    let packages = lock_packages();
    let entry = lock_entry(&packages, CRATE);
    let checksum = entry
        .get("checksum")
        .and_then(|c| c.as_str())
        .unwrap_or_else(|| panic!("the registry entry of {CRATE} must carry a checksum"));
    assert_eq!(
        checksum, CHECKSUM,
        "the locked {CRATE} must be the published {VERSION} artefact"
    );
}

/// The gateway and the tun both speak the **same** protocol version.
///
/// The wire format changed with issue #291: the tun reports its pid
/// and its host name alongside the token, so the handshake carries
/// diagnostics the gateway did not have before.  A tun and a gateway
/// that were not upgraded together refuse each other with a version
/// mismatch — the constant now lives in the crate, and asserting it
/// here pins the value the two ends agree on.
#[test]
fn the_protocol_version_is_three() {
    assert_eq!(
        pangolin_tun::TUNNEL_PROTOCOL_VERSION,
        3,
        "the tunnel's protocol version must be 3 — the handshake carries the \
         tun's pid and host name"
    );
}

/// The crate carries the diagnostics the gateway records.
///
/// The tun reports its process id and its host name in the handshake,
/// and the gateway shows them on the `/tun` page.  The guard is on the
/// **signature**: the dependency has to carry the decoder and the
/// cleaner, and a dependency that does not — or that changes them —
/// fails to compile this line.
#[test]
fn the_crate_carries_the_client_reported_diagnostics() {
    let line: pangolin_tun::AuthLine = pangolin_tun::decode_auth(
        b"AUTH the-token office 3 pid=4242 hostname=office.example.com\r\n",
    )
    .expect("the AUTH line decodes");
    assert_eq!(line.pid, Some(4242));
    assert_eq!(line.hostname.as_deref(), Some("office.example.com"));
    assert_eq!(
        pangolin_tun::sanitize_hostname("bad/host name"),
        Some("badhostname".to_string()),
        "the gateway cleans the hostname the tun reported"
    );
}

/// The crate carries the constructor the gateway's handover rests on.
///
/// `bind_endpoint` binds the socket itself, so a caller cannot hand
/// it a socket that already carries `SO_REUSEPORT` — and the option
/// has to be set **before** the bind, which is the whole point of the
/// handover between two generations of the gateway.  0.3.0 added
/// `bind_endpoint_with_socket`, which takes the socket the caller
/// bound.
///
/// The handover is a later pull request, so nothing in this
/// repository calls the constructor yet.  The guard is therefore on
/// the **signature**: the dependency has to carry the constructor the
/// handover will call, and a dependency that does not — or that
/// changes the constructor — fails to compile this line.
#[test]
fn the_crate_carries_the_caller_bindable_quic_endpoint() {
    let _: fn(
        std::net::SocketAddr,
        std::net::UdpSocket,
        &pangolin_tun::QuicCert,
    ) -> pangolin_tun::Result<quinn::Endpoint> = pangolin_tun::bind_endpoint_with_socket;
}
