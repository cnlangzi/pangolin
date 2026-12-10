//! Configuration for the `pangolin-tun` binary. Loaded from `tun.yml`
//! (see `docs/configuration.md#tunyml--tunnel-client-configuration`).
//! The top level of `tun.yml` is the list of **gateways** the tun
//! connects to — one entry per gateway, each with its own connection
//! target, auth token and node name — plus the `[log]` sub-section
//! for log routing and the `lock_dir` the instance locks live in. The
//! file is intentionally separate from `ngx.yml`: the two binaries
//! share a protocol, not a process, and mixing their configs would
//! hide which knob affects which surface.
//!
//! The protocol and the client the values are handed to live in the
//! published `pangolin-tun` crate (issue #159); the vocabulary of the
//! file stays here, so this module converts the strings into the
//! crate's typed values.
//!
//! Loaded with `figment`: YAML provides the base, `TUN_*` env vars
//! override. e.g. `TUN_LOG__LEVEL=debug` overrides `log.level` (the
//! `__` is the nested-key separator). This replaces the old `${VAR}`
//! text substitution scheme, which scanned the raw YAML text and
//! could not tell a documentation example from a real value.
//!
//! The gateway list is overridden **as a whole**:
//! `TUN_GATEWAYS=[{server="gw:9001",token="t",name="n"}]`. An env
//! var cannot address one element of a list — `TUN_GATEWAYS__0__TOKEN`
//! nests into a *map* under `gateways`, which replaces the list with
//! something the loader cannot read — see the test
//! `an_env_var_cannot_address_one_element_of_the_gateway_list`.

use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::{Env, Format, Yaml};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use pangolin_core::config::LogConfig;
use pangolin_core::parse::{TUN_NAME_MAX, is_valid_tun_name};
use pangolin_tun::{TransportSelector, TunSettings};

use crate::instance_lock;

/// The longest a derived state file's name may be.
///
/// 255 bytes is the longest a single path component may have on the
/// file systems the tun runs on (ext4, APFS, NTFS). The tun's name
/// and the address hash are fixed-size; the address is what gives way
/// to stay inside the budget.
const MAX_FILE_NAME: usize = 255;

/// The longest the configuration file's own stem may be inside a
/// derived file name.
///
/// The gateway's address gives way first — it is the variable part —
/// but a configuration file with a very long name must not push the
/// whole name past the 255 bytes a path component may have either.
const MAX_STEM: usize = 127;

/// The `TUN_*` environment variables the flat format used.
///
/// They addressed the tun's connection fields, which the `gateways`
/// list replaced. The loader drops an unknown key without a word, so
/// a stale `TUN_TOKEN` leaves the tun authenticating with the file's
/// own token — one the operator never configured, and one the
/// gateway refuses at the handshake. Naming the variable in the log
/// is the only way they learn about it.
const RETIRED_ENV_KEYS: &[&str] = &["TUN_TOKEN", "TUN_SERVER", "TUN_NAME", "TUN_TRANSPORT"];

/// The `TUN_*` environment variables that address nothing any more.
///
/// See [`RETIRED_ENV_KEYS`] for why they are worth naming.
pub fn stale_env_keys() -> Vec<String> {
    let mut stale: Vec<String> = std::env::vars()
        .map(|(key, _)| key)
        .filter(|key| {
            RETIRED_ENV_KEYS
                .iter()
                .any(|retired| key.eq_ignore_ascii_case(retired))
        })
        .collect();
    stale.sort();
    stale
}

/// Read the transport from the configuration file's own vocabulary.
///
/// The crate's [`TransportSelector`] is a typed enum and parses no
/// string of its own — the vocabulary belongs to the configuration
/// file, which lives in this repository, so the caller converts. An
/// unknown value is refused here, at load time, rather than at the
/// first connect.
fn deserialize_transport<'de, D>(deserializer: D) -> Result<TransportSelector, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    match raw.as_str() {
        "auto" => Ok(TransportSelector::Auto),
        "quic" => Ok(TransportSelector::Quic),
        "tcp" => Ok(TransportSelector::Tcp),
        other => Err(serde::de::Error::custom(format!(
            "unknown transport {other:?} — expected auto, quic or tcp"
        ))),
    }
}

/// Write the transport back in the configuration file's vocabulary.
fn serialize_transport<S>(transport: &TransportSelector, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(transport.as_str())
}

/// One gateway the tun connects to.
///
/// The entry is the unit of everything the tun derives per gateway:
/// the session it opens, the instance lock it takes and the state
/// files it writes. A node is identified by the pair
/// `(server, name)` — the same name on two gateways is two different
/// nodes, one in each gateway's `tun` table, and the two are
/// independent down to their pin files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayEntry {
    /// Address of the gateway this entry connects to
    /// (e.g. `gateway.example.com:8080`).
    pub server: String,

    /// Authentication token (whitelisted in the gateway's `tun` table).
    pub token: String,

    /// Tunnel node name; must match `^[a-z0-9_-]+$`, max 32 chars,
    /// non-purely-numeric. The gateway uses this to attribute
    /// proxied domains to a specific tun.
    pub name: String,

    /// Which transport to use for the tunnel. `auto` (the default)
    /// prefers QUIC and falls back to the WebSocket/TCP transport.
    ///
    /// The transport is per entry because a gateway's UDP
    /// reachability is a fact about that gateway: one of them may be
    /// reachable over UDP while the next one is not.
    #[serde(
        default,
        deserialize_with = "deserialize_transport",
        serialize_with = "serialize_transport"
    )]
    pub transport: TransportSelector,

    /// Where the trust-on-first-use pin file lives.
    ///
    /// Optional. When it is absent the path is derived from the
    /// configuration file's own path and this entry's identity — see
    /// [`GatewayEntry::resolved_pin_path`].
    ///
    /// The packaged deployment needs the explicit form: its
    /// configuration lives in `/etc/pangolin/tun.yml`, and the
    /// derived path would put the pin file in `/etc/pangolin/`,
    /// which the service user cannot write to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_path: Option<PathBuf>,

    /// Where the record of the last failed QUIC attempt lives.
    ///
    /// Optional, with the same two shapes as [`pin_path`]: absent
    /// means "derive it from the configuration file's path", present
    /// means "use exactly this path".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_failure_path: Option<PathBuf>,
}

impl GatewayEntry {
    /// The path of the trust-on-first-use pin file of this entry.
    ///
    /// The configured `pin_path:` wins; without it the path is
    /// derived from the configuration file's own path and this
    /// entry's identity — the file lives next to the configuration,
    /// and its name says which gateway it belongs to.
    pub fn resolved_pin_path(&self, config_path: &Path) -> PathBuf {
        self.pin_path
            .clone()
            .unwrap_or_else(|| state_file_path(config_path, self, "pins"))
    }

    /// The path of the file that records when the last QUIC attempt
    /// of this entry failed.
    ///
    /// Same two shapes as [`resolved_pin_path`].
    pub fn resolved_quic_failure_path(&self, config_path: &Path) -> PathBuf {
        self.quic_failure_path
            .clone()
            .unwrap_or_else(|| state_file_path(config_path, self, "quic-fail"))
    }

    /// The gateway's address in the shape a node's identity takes.
    ///
    /// A host name is case-insensitive and a trailing dot names the
    /// same host, so `GW.example.com:9001` and `gw.example.com.:9001`
    /// are one gateway. The canonical form is what the identity is
    /// built from — the duplicate check, the lock key and the state
    /// file names — so one node cannot be listed twice under two
    /// spellings, and two spellings cannot end up with two locks and
    /// two pin files for the same gateway.
    ///
    /// The address the tun *dials* is the one the operator wrote; the
    /// canonical form only names the node.
    pub fn canonical_server(&self) -> String {
        match self.server.rsplit_once(':') {
            Some((host, port)) => {
                let host = host.strip_suffix('.').unwrap_or(host).to_lowercase();
                format!("{host}:{port}")
            }
            None => self
                .server
                .strip_suffix('.')
                .unwrap_or(&self.server)
                .to_lowercase(),
        }
    }

    /// The key of this entry's instance lock.
    ///
    /// The lock is per *node*, and a node is the pair
    /// `(server, name)`: the same name on two gateways is two
    /// different nodes. The key is the name, the sanitized address
    /// and a short hash of the address — lowercased, because the lock
    /// accepts lowercase letters, digits, dashes and underscores only
    /// and an address may carry capitals.
    pub fn lock_key(&self) -> String {
        let name = name_text(&self.name);
        let server = self.canonical_server();
        let hash = address_hash(&server);
        let budget = instance_lock::MAX_LOCK_KEY.saturating_sub(name.len() + 1 + 1 + hash.len());
        let address = address_text(&server, budget);
        format!("{name}-{address}-{hash}")
    }

    /// The settings the tunnel client of this entry runs with.
    ///
    /// The paths are resolved here, because building the settings
    /// moves the entry's own fields out.
    pub fn settings(&self, config_path: &Path) -> TunSettings {
        TunSettings {
            server: self.server.clone(),
            token: self.token.clone(),
            name: self.name.clone(),
            transport: self.transport,
            pin_path: self.resolved_pin_path(config_path),
            quic_failure_path: self.resolved_quic_failure_path(config_path),
        }
    }
}

/// Top-level config for the `pangolin-tun` binary. Read once at startup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TunConfig {
    /// The gateways the tun connects to.
    ///
    /// Every entry is one tunnel session: the tun opens a session per
    /// entry, and a session that drops reconnects on its own without
    /// touching the other entries. The list must not be empty — a tun
    /// with nothing to connect to is a misconfiguration, not a mode.
    pub gateways: Vec<GatewayEntry>,

    /// Where the single-instance lock files live.
    ///
    /// Optional. Absent, the locks land in the platform's runtime
    /// directory — `$XDG_RUNTIME_DIR` on Unix, `%LOCALAPPDATA%` on
    /// Windows; see [`TunConfig::resolved_lock_dir`].
    ///
    /// The runtime directory belongs to the user session, so two
    /// users on one machine may each run a tun with the same name.
    /// Point this at a machine-wide directory to make the constraint
    /// machine-wide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_dir: Option<PathBuf>,

    #[serde(default)]
    pub log: LogConfig,
}

impl TunConfig {
    /// Load from a YAML file, with `TUN_*` env vars layered on top.
    pub fn from_file(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let s = std::fs::read_to_string(path)?;
        Self::from_str(&s)
    }

    /// Parse from a YAML string (used in tests) with the same env
    /// override as [`from_file`].
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> anyhow::Result<Self> {
        let cfg: Self = Figment::new()
            .merge(Yaml::string(s))
            .merge(Env::prefixed("TUN_").split("__"))
            .extract()
            .map_err(|e| anyhow::anyhow!("tun.yml parse: {}", e))?;
        validate(&cfg)?;
        Ok(cfg)
    }

    /// The directory the single-instance lock files live in.
    ///
    /// The configured `lock_dir:` wins; without it the platform's
    /// runtime directory is used — see [`TunConfig::default_lock_dir`].
    ///
    /// Unlike the state files, this one does not depend on the
    /// configuration file's own path: the lock belongs to the
    /// *process*, not to the configuration, and a lock file next to
    /// the configuration would be shared by every tun that reads the
    /// same file.
    pub fn resolved_lock_dir(&self) -> PathBuf {
        self.lock_dir.clone().unwrap_or_else(Self::default_lock_dir)
    }

    /// The default lock directory for this platform.
    ///
    /// Unix: `$XDG_RUNTIME_DIR`, and `/tmp` when that variable is not
    /// set — the runtime directory belongs to the user session, so
    /// the lock is per user, while the `/tmp` fallback is shared by
    /// everybody on the machine. Windows: `%LOCALAPPDATA%\Pangolin\lock`,
    /// and the temporary directory when `LOCALAPPDATA` is not set.
    ///
    /// The directory is created by the lock itself when it does not
    /// exist, so the default needs no preparation.
    pub fn default_lock_dir() -> PathBuf {
        if cfg!(windows) {
            return match std::env::var("LOCALAPPDATA") {
                Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("Pangolin").join("lock"),
                _ => std::env::temp_dir().join("Pangolin").join("lock"),
            };
        }
        match std::env::var("XDG_RUNTIME_DIR") {
            Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => PathBuf::from("/tmp"),
        }
    }
}

/// The path of one entry's state file next to the configuration file.
///
/// The name carries the tun's name, the gateway's address and a short
/// hash of the address: two entries that share a name but not a
/// gateway must not share a state file. The pin file is a trust
/// boundary — a certificate one gateway presented would otherwise be
/// accepted for the other — and the QUIC-failure record belongs to
/// one gateway's UDP reachability, not to another's.
///
/// The hash also keeps two addresses apart when the sanitizing
/// collapsed them onto the same text (`a:b` and `a-b`), and the
/// address is truncated to whatever is left of the 255 bytes a path
/// component may have.
fn state_file_path(config_path: &Path, entry: &GatewayEntry, extension: &str) -> PathBuf {
    let dir = config_path.parent().unwrap_or_else(|| Path::new(""));
    let stem = config_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = truncate(&stem, MAX_STEM);
    let name = name_text(&entry.name);
    let server = entry.canonical_server();
    let hash = address_hash(&server);
    // `<stem>.<name>.<address>-<hash>.<extension>`
    let fixed = stem.len() + 1 + name.len() + 1 + 1 + hash.len() + 1 + extension.len();
    let address = address_text(&server, MAX_FILE_NAME.saturating_sub(fixed));
    dir.join(format!("{stem}.{name}.{address}-{hash}.{extension}"))
}

/// The address of a gateway, in the shape a file name may carry.
///
/// Every character outside `[A-Za-z0-9]` becomes a dash: the colon of
/// `host:port` is illegal in a Windows file name, and a dot would
/// blur the parts of the name apart. The result is truncated to
/// `budget` characters — the hash that follows it is what keeps two
/// addresses apart, so the truncation cannot make two of them share
/// a file.
fn address_text(server: &str, budget: usize) -> String {
    let text: String = server
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    if text.len() <= budget {
        text
    } else {
        text[..budget].to_string()
    }
}

/// The tun's name in the shape a file name may carry.
///
/// The name is validated at load time (`^[a-z0-9_-]+$`), so for every
/// configuration the loader accepts this is the name itself. The
/// filter is the belt-and-braces the lock applies to its key:
/// `GatewayEntry` has public fields, so an entry built by hand could
/// carry a name that walks out of the configuration directory.
fn name_text(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

/// Cut `text` to `budget` bytes without splitting a character.
fn truncate(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_string();
    }
    let mut end = budget;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// The short hash of a gateway's address.
///
/// Eight hex characters of SHA-256: enough to keep two addresses
/// apart after the sanitizing collapsed them onto the same text
/// (`a:b` and `a-b`), short enough to sit in a file name.
fn address_hash(server: &str) -> String {
    let digest = Sha256::digest(server.as_bytes());
    let mut out = String::with_capacity(8);
    for byte in &digest[..4] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Field-level validation.
///
/// The rules are the ones the configuration has always had — they
/// moved from the top level of the file to each entry of the gateway
/// list, because a file now describes several nodes at once. A file
/// that breaks them is refused at load time (a clearer error)
/// instead of at the first connect.
pub fn validate(c: &TunConfig) -> anyhow::Result<()> {
    if c.gateways.is_empty() {
        anyhow::bail!(
            "gateways must not be empty — the tun has to connect to at least one gateway"
        );
    }
    let mut seen = HashSet::new();
    for entry in &c.gateways {
        validate_entry(entry)?;
        // The identity is the *canonical* address: a host name is
        // case-insensitive and a trailing dot names the same host, so
        // two spellings of one gateway must not pass as two nodes.
        if !seen.insert((entry.canonical_server(), entry.name.clone())) {
            anyhow::bail!(
                "the gateway '{}' with the tun name '{}' is configured twice — every (server, name) pair must be unique",
                entry.server,
                entry.name
            );
        }
    }
    // Two entries must not name the same state file. The pin file is
    // a trust boundary: one file for two gateways would accept a
    // certificate one of them presented for the other, and the tun
    // would then hand that gateway's token to a host it never meant
    // to talk to. The derived names cannot collide — they carry the
    // name and the address's hash — so only the explicit paths can.
    let mut pins: HashSet<&PathBuf> = HashSet::new();
    let mut quic_failures: HashSet<&PathBuf> = HashSet::new();
    for entry in &c.gateways {
        if let Some(pin) = &entry.pin_path
            && !pins.insert(pin)
        {
            anyhow::bail!(
                "two gateway entries name the same pin file '{}' — the pin file is a trust boundary, so every gateway needs its own",
                pin.display()
            );
        }
        if let Some(failure) = &entry.quic_failure_path
            && !quic_failures.insert(failure)
        {
            anyhow::bail!(
                "two gateway entries name the same QUIC-failure record '{}' — every gateway needs its own",
                failure.display()
            );
        }
    }
    Ok(())
}

/// The rules one gateway entry has to satisfy.
///
/// The name rule is the gateway's own rule: `pangolin_core::parse`
/// holds it, because the gateway stores the name as the primary key
/// of its `tun` table and parses it out of a `backend:` prefix. The
/// client refuses the same names the gateway would, from the same
/// source — two copies of the rule would drift apart.
fn validate_entry(entry: &GatewayEntry) -> anyhow::Result<()> {
    if entry.server.is_empty() {
        anyhow::bail!("a gateway entry has an empty server");
    }
    if entry.token.is_empty() {
        anyhow::bail!("the gateway '{}' has an empty token", entry.server);
    }
    if entry.name.is_empty() {
        anyhow::bail!("the gateway '{}' has an empty name", entry.server);
    }
    if !is_valid_tun_name(&entry.name) {
        anyhow::bail!(
            "the gateway '{}' has a name '{}' that is not a valid tun name — it must match ^[a-z0-9_-]+$ (lowercase letters, digits, dash, underscore only), be 1..={} characters long, and not be purely numeric",
            entry.server,
            entry.name,
            TUN_NAME_MAX
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // `figment::Jail` returns `Result<(), figment::Error>` from its
    // closure; the Err variant is large, but it's test-only code so we
    // silence the lint.
    #![allow(clippy::result_large_err)]
    use super::*;

    // Tests that exercise `TunConfig::from_str` are wrapped in
    // `figment::Jail::expect_with`. The jail (a) clears the ambient
    // env so a leaked `TUN_*` from the developer's shell or the
    // Makefile's `.env`-export can't pollute the YAML expectations,
    // and (b) holds a process-wide lock so parallel tests don't race
    // on env state. This replaces the hand-rolled `ENV_LOCK` mutex
    // the file used to keep and the `std::env::set_var` /
    // `std::env::remove_var` dance that ignored ambient state.

    /// A configuration file with two gateways describes two nodes, and
    /// the tun opens one session for each of them.
    ///
    /// The second entry carries none of the optional keys, so it gets
    /// the default transport and no paths of its own — the paths are
    /// derived per entry, from the entry's identity.
    #[test]
    fn several_gateway_entries_are_parsed() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            for (name, expected) in [
                ("Office", "lowercase"),
                ("12345", "purely numeric"),
                ("a name", "lowercase"),
            ] {
                let s =
                    format!("gateways:\n  - server: gw:9001\n    token: t\n    name: \"{name}\"\n");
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        let shipped = include_str!("../../../tun.yml");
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

        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
            figment::Jail::expect_with(|jail| {
                jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        let template = include_str!("../../../packaging/config/tun.yml");

        figment::Jail::expect_with(|jail| {
            jail.clear_env();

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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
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
        for name in ["office", "home-1", "site_2", "abc-123_xyz"] {
            let s = format!("gateways:\n  - server: x:1\n    token: t\n    name: {name}\n");
            assert!(
                TunConfig::from_str(&s).is_ok(),
                "name {} should be valid",
                name
            );
        }
    }
}
