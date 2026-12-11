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
mod tests;
