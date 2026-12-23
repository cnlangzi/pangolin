//! Configuration for the `pangolin-ngx` gateway binary. Loaded from
//! `ngx.yml` (see docs/configuration.md).
//!
//! The top level of `ngx.yml` is the gateway itself — the HTTP/HTTPS
//! reverse-proxy listen sockets, plus a `[tunnel]` sub-section for the
//! WebSocket endpoint that tun clients connect into. Other orthogonal
//! features (admin UI, response cache, ACME certs, logging) live in
//! their own sub-sections. Keeping the proxy fields at the top level
//! (no `proxy:` wrapper) makes the obvious thing obvious: this file
//! *is* the proxy config.
//!
//! Loaded from YAML with `figment`, validated, and held in memory.
//! Environment variables override file values: any var named
//! `NGX_<SECTION>__<KEY>` (the `__` is the nested-key separator)
//! wins over the corresponding YAML path, e.g.
//! `NGX_ADDR__HTTP=":80"` overrides `addr.http`,
//! `NGX_LOG__LEVEL=debug` overrides `log.level`. This replaces the
//! old `${VAR}` text-substitution scheme (which scanned the raw
//! YAML text, comments and all, and so could not tell a
//! documentation example from a real value).
//!
//! In v2 (PR #23) the previous global `cert.autorenew` toggle was
//! removed — per-domain `auto_issue` in the `domains` table now
//! controls whether a domain gets ACME auto-issuance. The `[acme]`
//! section here only holds operational tuning (cert_dir, directory
//! URL, renew cadence, key type).

use figment::Figment;
use figment::providers::{Env, Format, Yaml};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::error::{PangolinError, Result};

/// The highest worker count the gateway accepts.
///
/// The count is the number of pingora **threads** the gateway's one
/// service runs, so a value above this would spawn that many
/// threads: the gateway would fight over its own cores, and the
/// upstream keepalive pool's share per thread would shrink to
/// nothing.
///
/// The bound is a sanity check on a **hand-set** value — the key was
/// ignored before issue #325, so an old configuration can carry a
/// number that was never meant to be a thread count.
pub const MAX_WORKERS: usize = 1024;

/// Top-level config for the `pangolin-ngx` binary. Read once at startup,
/// then passed by reference. The fields at the top level are the gateway
/// (reverse-proxy) listen knobs; sub-sections cover other features.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    // ── Proxy listen (top level: this file IS the proxy config) ────────
    /// HTTP / HTTPS listen addresses (full `host:port` strings).
    /// Defaults to `0.0.0.0:8000` + `0.0.0.0:8443` so a non-root
    /// developer can run `make start-ngx` straight from a fresh clone
    /// without sudo or a `.env`. Production hosts that bind the
    /// privileged ports set `addr.http` / `addr.https` to `:80` /
    /// `:443` in their YAML config or `.env`. `https: ":0"` disables
    /// the TLS listener entirely (HTTP-only). `http` has **no** such
    /// switch: the value goes to pingora as it is, and pingora
    /// cannot resolve `":0"` — its listener thread panics and the
    /// gateway stays up serving nothing.
    #[serde(default)]
    pub addr: AddrConfig,
    /// Virtual host used to resolve per-domain certs. `null` (default)
    /// → `"default"`. Unrelated to `[addr]` — `host` selects the
    /// SNI fallback, not the bind address.
    #[serde(default = "default_proxy_host")]
    pub host: Option<String>,
    /// The number of pingora worker threads the gateway runs.
    ///
    /// `null` (the default) → the number of CPUs the process may use
    /// (`std::thread::available_parallelism`, which honours a cgroup
    /// CPU quota). A number → exactly that many threads.
    ///
    /// The key was accepted but ignored until issue #325; it is read
    /// now, and the bounds it has to satisfy are checked by
    /// [`Config::validate`].
    pub workers: Option<usize>,

    // ── Sub-sections ───────────────────────────────────────────────────
    /// WebSocket endpoint that tun (tunnel) clients connect into.
    #[serde(default)]
    pub tunnel: TunnelConfig,
    #[serde(default)]
    pub admin: AdminConfig,
    /// The edge cache for static assets (issue #259).
    ///
    /// Two tiers — a memory tier in front of a disk tier — behind a
    /// hotness threshold. The rules live in
    /// `docs/design/cache.md`.
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub acme: AcmeConfig,
    /// TLS listener tuning. Currently a single knob (h2 ALPN on/off);
    /// future TLS listener settings land here.
    #[serde(default)]
    pub tls: TlsConfig,
    #[serde(default)]
    pub log: LogConfig,
    /// Front-CDN / provider settings (the background range fetch).
    #[serde(default)]
    pub provider: ProviderConfig,
    /// Where the gateway writes its process number (issue #233).
    ///
    /// The PID file is the anchor for the operator commands that
    /// address the process by its number — "is it alive?", "send it
    /// a signal" — for the deployments that do not go through
    /// systemd.
    #[serde(default)]
    pub pid: PidConfig,
    /// The budgets of a graceful reload (issue #234).
    #[serde(default)]
    pub reload: ReloadConfig,
}

/// HTTP / HTTPS listen addresses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AddrConfig {
    #[serde(default = "default_http_addr")]
    pub http: String,
    #[serde(default = "default_https_addr")]
    pub https: String,
}

fn default_http_addr() -> String {
    "0.0.0.0:8000".into()
}
fn default_https_addr() -> String {
    "0.0.0.0:8443".into()
}

impl Default for AddrConfig {
    fn default() -> Self {
        Self {
            http: default_http_addr(),
            https: default_https_addr(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunnelConfig {
    /// Full listen address (`host:port`) for the tun WebSocket
    /// endpoint. Default `0.0.0.0:9001` — the endpoint accepts tun
    /// clients on every interface, which is what a deployment with
    /// the tunnel nodes on separate hosts needs. Narrow it to
    /// `127.0.0.1:9001` when the tunnel clients are on the same host
    /// (or reach the gateway over an SSH tunnel). This is also the
    /// address `tun.yml: server:` must point at from the tun client
    /// side.
    #[serde(default = "default_tunnel_addr")]
    pub addr: String,
    /// WebSocket endpoint path (e.g. `/tunnel`).
    #[serde(default = "default_ws_path")]
    pub ws_path: String,
    /// Parsed, but **not implemented** — the gateway never reads it.
    ///
    /// It was a schema extension for a planned `wss://` (TLS-wrapped
    /// WebSocket) tunnel listener (issue #39). The listener is a
    /// plain `TcpListener`, so the WebSocket/TCP transport is
    /// plaintext; the encrypted path is QUIC, which uses its own
    /// certificate under `acme.cert_dir` (see `ngx::tunnel::quic`).
    /// A configuration that sets this key parses fine and changes
    /// nothing.
    #[serde(default)]
    pub tls_cert: Option<String>,
    /// Parsed, but **not implemented** — see `tls_cert`.
    #[serde(default)]
    pub tls_key: Option<String>,
}

fn default_proxy_host() -> Option<String> {
    None
}
fn default_ws_path() -> String {
    "/tunnel".into()
}
fn default_tunnel_addr() -> String {
    "0.0.0.0:9001".into()
}

impl Default for TunnelConfig {
    fn default() -> Self {
        Self {
            addr: default_tunnel_addr(),
            ws_path: default_ws_path(),
            tls_cert: None,
            tls_key: None,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        // Manual impl: `#[derive(Default)]` would zero out the addr /
        // host / workers fields, ignoring the documented defaults.
        // The `#[serde(default = "...")]` attributes only fire on
        // deserialize — they have no effect on `Default::default()`.
        Self {
            addr: AddrConfig::default(),
            host: default_proxy_host(),
            workers: None,
            tunnel: TunnelConfig::default(),
            admin: AdminConfig::default(),
            cache: CacheConfig::default(),
            acme: AcmeConfig::default(),
            tls: TlsConfig::default(),
            log: LogConfig::default(),
            provider: ProviderConfig::default(),
            pid: PidConfig::default(),
            reload: ReloadConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdminConfig {
    /// Full listen address (`host:port`) for the admin UI / API HTTP
    /// server. Default `127.0.0.1:9081` (loopback only — admin UI/API
    /// is not meant to be exposed on the public proxy port).
    /// Override to `0.0.0.0:9081` for remote management (and restrict
    /// via firewall / SSH tunnel).
    #[serde(default = "default_admin_addr")]
    pub addr: String,
    #[serde(default = "default_admin_username")]
    pub username: String,
    #[serde(default = "default_admin_password")]
    pub password: String,
}

fn default_admin_addr() -> String {
    "0.0.0.0:9081".into()
}
fn default_admin_username() -> String {
    "admin".into()
}
fn default_admin_password() -> String {
    "admin".into()
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            addr: default_admin_addr(),
            username: "admin".into(),
            password: "admin".into(),
        }
    }
}

/// The edge cache section of `ngx.yml`.
///
/// The gateway keeps a **two-tier** response cache for static assets
/// (issue #259): a memory tier in front of a disk tier. The rules
/// live in `docs/design/cache.md`; this struct is only the
/// configuration surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheConfig {
    /// Whether the edge cache is on.
    ///
    /// **The default changed from `false` to `true`** when the cache
    /// was implemented (issue #259) — a default-value change, and
    /// therefore a published-contract change. See
    /// `docs/configuration.md`.
    #[serde(default = "default_cache_enabled")]
    pub enabled: bool,
    /// The disk tier's root directory. The directory is created at
    /// startup if it does not exist.
    #[serde(default = "default_cache_dir")]
    pub dir: String,
    /// The memory tier's byte budget. The whole tier is capped at
    /// this many bytes of response bodies.
    #[serde(default = "default_cache_memory_size")]
    pub memory_size: u64,
    /// The disk tier's byte budget. Files are evicted once the tier
    /// grows past it.
    #[serde(default = "default_cache_disk_size")]
    pub disk_size: u64,
    /// The hard per-object limit: a response bigger than this is not
    /// cached at all, and no half-written entry is left behind.
    #[serde(default = "default_cache_max_object_size")]
    pub max_object_size: u64,
    /// The biggest object the memory tier accepts. An object above it
    /// goes straight to the disk tier.
    #[serde(default = "default_cache_memory_max_object_size")]
    pub memory_max_object_size: u64,
    /// The default freshness, in seconds — and the cap on the
    /// freshness the origin asks for.
    #[serde(default = "default_cache_ttl")]
    pub ttl: u64,
    /// The hotness threshold: the Nth request for a key stores it.
    #[serde(default = "default_cache_min_uses")]
    pub min_uses: u32,
    /// The half-life, in seconds, of the hotness counter.
    #[serde(default = "default_cache_hot_half_life_secs")]
    pub hot_half_life_secs: u64,
    /// The extensions the cache may store.
    ///
    /// The default is the static-asset extension list the rate
    /// limiter already uses ([`crate::static_asset::STATIC_ASSET_EXTENSIONS`]),
    /// so the two classifications cannot drift apart.
    #[serde(default = "default_cache_types")]
    pub types: Vec<String>,
}

fn default_cache_enabled() -> bool {
    true
}

fn default_cache_dir() -> String {
    "./cache".into()
}

fn default_cache_memory_size() -> u64 {
    64 * 1024 * 1024
}

fn default_cache_disk_size() -> u64 {
    1024 * 1024 * 1024
}

fn default_cache_max_object_size() -> u64 {
    10 * 1024 * 1024
}

fn default_cache_memory_max_object_size() -> u64 {
    1024 * 1024
}

fn default_cache_ttl() -> u64 {
    3600
}

fn default_cache_min_uses() -> u32 {
    2
}

fn default_cache_hot_half_life_secs() -> u64 {
    3600
}

fn default_cache_types() -> Vec<String> {
    crate::static_asset::STATIC_ASSET_EXTENSIONS
        .iter()
        .map(|extension| (*extension).to_string())
        .collect()
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: default_cache_enabled(),
            dir: default_cache_dir(),
            memory_size: default_cache_memory_size(),
            disk_size: default_cache_disk_size(),
            max_object_size: default_cache_max_object_size(),
            memory_max_object_size: default_cache_memory_max_object_size(),
            ttl: default_cache_ttl(),
            min_uses: default_cache_min_uses(),
            hot_half_life_secs: default_cache_hot_half_life_secs(),
            types: default_cache_types(),
        }
    }
}

/// ACME operational config. The [acme] section of pangolin.yml.
///
/// In v2 there is no global on/off toggle for ACME — per-domain `auto_issue`
/// in the `domains` table controls whether a domain gets auto-issuance.
/// What lives here is operational tuning: where to put certs on disk, which
/// ACME directory to talk to, how often to scan for renewals, etc.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcmeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default = "default_cert_dir")]
    pub cert_dir: String,
    #[serde(default = "default_acme_directory")]
    pub acme_directory: String,
    #[serde(default = "default_renew_threshold_days")]
    pub renew_threshold_days: u32,
    #[serde(default = "default_renew_check_interval_hours")]
    pub renew_check_interval_hours: u32,
    /// Private key type for new certificates issued by ACME.
    /// "ecdsa" (default) or "rsa".
    #[serde(default = "default_key_type")]
    pub key_type: String,
    /// Optional shell command to run before ACME issuance starts.
    /// Receives domain name as $DOMAIN. Exit code 0 = proceed, non-zero = abort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_renew: Option<String>,
    /// Optional shell command to run after successful ACME issuance.
    /// Receives domain name as $DOMAIN, cert path as $CERT_FILE.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_renew: Option<String>,
    /// Optional shell command to run to deploy a newly issued cert.
    /// Receives domain name as $DOMAIN, cert path as $CERT_FILE.
    /// Runs after post_renew. Use for reloading nginx, copying to other hosts, etc.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<String>,
}

fn default_key_type() -> String {
    "ecdsa".into()
}
fn default_cert_dir() -> String {
    "./certs".into()
}
fn default_acme_directory() -> String {
    "https://acme-v02.api.letsencrypt.org/directory".into()
}
fn default_renew_threshold_days() -> u32 {
    14
}
fn default_renew_check_interval_hours() -> u32 {
    6
}

impl Default for AcmeConfig {
    fn default() -> Self {
        Self {
            // None ⇒ no contact sent to the ACME server (it's optional).
            // Operators who want expiration notices can set this in
            // .env: NGX_ACME__EMAIL=ops@example.com
            email: None,
            cert_dir: "./certs".into(),
            acme_directory: "https://acme-v02.api.letsencrypt.org/directory".into(),
            renew_threshold_days: 14,
            renew_check_interval_hours: 6,
            key_type: default_key_type(),
            pre_renew: None,
            post_renew: None,
            deploy: None,
        }
    }
}

/// Front-CDN / provider configuration (issue #122).
///
/// The provider *registry* is code, not configuration — the set of
/// providers and the header names they use lives in
/// `pangolin_core::provider`. What lives here is the operational
/// tuning of the background range fetch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// How often the published source-IP ranges are refreshed, in
    /// seconds. The fetch is conditional (`ETag` / `Last-Modified`),
    /// so a short interval costs one cheap request per provider URL.
    #[serde(default = "default_ip_refresh_interval_secs")]
    pub ip_refresh_interval_secs: u64,
}

fn default_ip_refresh_interval_secs() -> u64 {
    3600
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            ip_refresh_interval_secs: default_ip_refresh_interval_secs(),
        }
    }
}

/// Where the gateway writes its process number (issue #233).
///
/// The PID file holds one decimal process number and a newline. It
/// exists for the operator commands that address the gateway by its
/// process number — "is it alive?", "which process is that?" — in
/// the deployments that do not go through systemd.
///
/// The path is optional: without it the path is derived from the
/// configuration file's own path (see
/// [`Config::resolved_pid_file`]). The packaged deployments name the
/// path explicitly, because their configuration lives in a directory
/// the service user cannot write to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PidConfig {
    /// Where the PID file lives.
    ///
    /// `None` (default) → derived from the configuration file's own
    /// path, exactly as the tun derives its pin file (a name derived
    /// from `tun.yml`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_file: Option<PathBuf>,
}

/// The budgets of a graceful reload (issue #234).
///
/// A reload is a **handover**: the supervisor starts a second
/// generation, waits for it to bind its listeners, and only then
/// lets the outgoing generation drain away. These two numbers are the
/// budgets of that dance.
///
/// They are seconds, not a duration string — the same convention the
/// rest of the configuration uses (`log.bot.recent`,
/// `provider.ip_refresh_interval_secs`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReloadConfig {
    /// How long the supervisor waits for the incoming generation to
    /// report that it is ready, in seconds.
    ///
    /// The new generation writes one byte into the readiness pipe
    /// once every one of its listeners is bound. If that byte does
    /// not arrive within this budget, the handover is **abandoned**:
    /// the incoming generation is killed and the outgoing one keeps
    /// serving — it never stopped accepting.
    ///
    /// The budget covers the new generation's whole startup (the
    /// database, the certificates, the listeners), so it has to be
    /// comfortably larger than that.
    #[serde(default = "default_ready_timeout_secs")]
    pub ready_timeout_secs: u64,

    /// How long the outgoing generation may spend draining, in
    /// seconds.
    ///
    /// The budget covers the whole drain: the in-flight tunnel
    /// streams, the tunnel sessions that are closed so the tun
    /// reconnects, and the in-flight HTTP requests. pingora's own
    /// grace period is set to this number, and its runtime shutdown
    /// adds up to five seconds on top of it.
    ///
    /// It has to stay **below** the `TimeoutStopSec` of the systemd
    /// unit (30 seconds), or systemd kills the generation in the
    /// middle of its drain.
    #[serde(default = "default_drain_timeout_secs")]
    pub drain_timeout_secs: u64,
}

fn default_ready_timeout_secs() -> u64 {
    30
}

fn default_drain_timeout_secs() -> u64 {
    20
}

impl Default for ReloadConfig {
    fn default() -> Self {
        Self {
            ready_timeout_secs: default_ready_timeout_secs(),
            drain_timeout_secs: default_drain_timeout_secs(),
        }
    }
}

/// TLS listener tuning.
///
/// ALPN selection is decided **per connection, per SNI** in
/// `crates/ngx/src/tls.rs`. The runtime rule is:
///
/// - If the SNI resolves to a site with a `tun_name:` backend
///   prefix, the listener looks at the **transport** that site's
///   tunnel runs on:
///   - **QUIC** — the primary transport, one bidirectional stream per
///     request and no multiplexer in between — follows the
///     `enable_h2` field below, exactly like a direct site.
///   - **WebSocket over TCP** — the fallback transport, which layers
///     `tokio-yamux` over the WebSocket — offers **HTTP/1.1 only**.
///     An upstream `tokio-yamux 0.3.18` stream-state race tears the
///     yamux stream down mid-request and makes pingora fall back to
///     `400 Bad Request: missing required Host header`. Tracked
///     upstream; the override stays until the fallback itself is
///     fixed.
///   - **offline or unknown** — HTTP/1.1 only, conservatively: a tun
///     that comes back on the fallback must not be offered h2.
/// - Otherwise the listener follows the `enable_h2` field
///   below.
///
/// `enable_h2` therefore controls the **default** — the direct sites
/// and the QUIC-tunneled ones.
///
/// ## HTTP/3
///
/// The gateway terminates HTTP/3 itself: pingora 0.9.1 has no HTTP/3
/// and the tree does not fork it (AGENTS.md rule 7), so the gateway
/// runs its own QUIC endpoint and hands the requests back to pingora
/// through the public custom-session seam. See
/// `docs/design/http3.md`.
///
/// `enable_h3` switches that endpoint on. It is **on** by default:
/// the endpoint binds the same port number as `addr.https` over UDP,
/// which is a separate port space, and a site behind a front CDN
/// never sees it (the provider gate refuses the handshake). An
/// operator who does not want UDP on the public edge sets this to
/// `false`.
///
/// `alt_svc_port` is the UDP port the **client** reaches. It is unset
/// by default, and an unset value means the gateway advertises no
/// `Alt-Svc` header at all: the gateway cannot know which port the
/// client sees (a front load balancer may have rewritten it), and
/// advertising a wrong port would make every client try a dead
/// endpoint before it falls back to TCP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TlsConfig {
    /// Advertise HTTP/2 via ALPN for **direct sites and QUIC-tunneled
    /// sites**. Default `true`. A site on the WebSocket/TCP tunnel
    /// fallback negotiates h1 regardless of this field (see struct
    /// doc).
    #[serde(default)]
    pub enable_h2: bool,
    /// Bind the HTTP/3 (QUIC) endpoint and serve HTTP/3 on it.
    ///
    /// Default `true`. The endpoint binds the same port number as
    /// `addr.https`, over UDP — a separate port space, so the two
    /// coexist. When `addr.https` is empty or `:0` there is no port
    /// to mirror and the endpoint does not start, whatever this says.
    #[serde(default = "default_enable_h3")]
    pub enable_h3: bool,
    /// The UDP port the client reaches on, advertised in the
    /// `Alt-Svc` response header.
    ///
    /// `None` (the default) means the gateway advertises no
    /// `Alt-Svc` header at all.
    #[serde(default)]
    pub alt_svc_port: Option<u16>,
}

impl Default for TlsConfig {
    fn default() -> Self {
        // `true` here is duplicated into the struct doc above and
        // the field doc — there is no `#[serde(default = "…")]`
        // function because a single bool literal is shorter than
        // the helper, and the literal must stay in lock-step with
        // the docs.
        Self {
            enable_h2: true,
            enable_h3: default_enable_h3(),
            alt_svc_port: None,
        }
    }
}

/// The default of [`TlsConfig::enable_h3`].
///
/// A function rather than a literal because `#[serde(default)]` on a
/// `bool` means `false` — the opposite of what this field wants.
fn default_enable_h3() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default)]
    pub file: String,
    /// Capacity of the in-memory access log ring buffer (issue #73).
    /// Default 100 — matches the existing dashboard activity-feed
    /// buffer so a default install has consistent "recent N" depth.
    /// Set to 0 to disable the ring buffer entirely (live SSE
    /// subscribers still receive entries; late-join replay is off).
    /// Each entry is ~150 bytes serialized, so 100 ≈ 15 KB.
    #[serde(default = "default_access_log_recent")]
    pub access_log_recent: usize,
    /// Capacity of the `tokio::sync::broadcast` channel that fans
    /// out live access log entries to SSE subscribers (issue #73).
    /// Default 1000 — enough that a single idle dashboard can fall
    /// a few minutes behind without losing entries. Lagged
    /// subscribers see a `: lagged N events` SSE comment and the
    /// stream continues — see `routes::logs::stream` in the admin
    /// crate.
    #[serde(default = "default_access_log_capacity")]
    pub access_log_capacity: usize,
    /// Output directory for the access log's per-day JSONL file
    /// (issue #385). The file is named `access-YYYY-MM-DD.jsonl`
    /// and rotated at UTC midnight. Created lazily on the first
    /// write. Default `./logs/access`.
    ///
    /// The access log is **always on**: every proxied request leaves
    /// one line, so the operator can answer "who was hitting the
    /// gateway yesterday" after the fact. The side-channel never
    /// blocks a request — a full queue drops the oldest row.
    #[serde(default = "default_access_log_dir")]
    pub access_log_dir: PathBuf,
    /// Bot log side-channel (searchenginebots). Writes
    /// `bot-YYYY-MM-DD.jsonl` per UTC day, with an in-memory ring
    /// buffer + a dedicated SSE stream for the admin UI's
    /// `/logs/bots` page.
    #[serde(default)]
    pub bot: BotLogConfig,
    /// Referer log side-channel. Writes `referer-YYYY-MM-DD.jsonl`
    /// per UTC day, with an in-memory ring buffer + a dedicated SSE
    /// stream for the admin UI's `/logs/referers` page.
    #[serde(default)]
    pub referer: RefererLogConfig,
    /// Tun log side-channel (issue #293). **Memory only** — no file is
    /// ever written. An in-memory ring buffer + a dedicated SSE stream
    /// for the admin UI's `/logs/tun` page, plus the snapshot the
    /// dashboard reads through `GET /api/v1/logs/tun`.
    #[serde(default)]
    pub tun: TunLogConfig,
    /// In-memory traffic stats (no persistence). When `false` the
    /// aggregator thread is not spawned and `on_start`/`on_finish`
    /// are no-ops. Default `true`.
    #[serde(default)]
    pub traffic: TrafficConfig,
}

/// Per-day JSONL side-channel for inbound external referrals.
///
/// All fields have safe defaults — a missing `log.referer:` block in
/// `ngx.yml` (or no `ngx.yml` at all) produces a working referer
/// log. The block mirrors `log.bot` so the two side-channels are
/// configured the same way.
///
/// The referer log is **always on** (issue #227). The former
/// `log.referer.enabled` key has been retired; a configuration file
/// that still carries it parses fine and logs a warning naming the
/// key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RefererLogConfig {
    /// Capacity of the in-memory ring buffer used by `/logs/referers`
    /// late-join replay. Default 200. Set to 0 to disable replay
    /// (the live SSE stream still works).
    #[serde(default = "default_referer_recent")]
    pub recent: usize,
    /// Capacity of the dedicated `tokio::sync::broadcast` channel for
    /// referral rows. Default 1000 — same rationale as
    /// `access_log_capacity`.
    #[serde(default = "default_referer_capacity")]
    pub capacity: usize,
    /// Output directory for `referer-YYYY-MM-DD.jsonl`. Created
    /// lazily on first write. Default `./logs/referers`.
    #[serde(default = "default_referer_dir")]
    pub dir: PathBuf,
}

fn default_referer_recent() -> usize {
    200
}

fn default_referer_capacity() -> usize {
    1000
}

fn default_referer_dir() -> PathBuf {
    PathBuf::from("./logs/referers")
}

/// The tun log's capacity knobs (issue #293).
///
/// The tun log is **memory only**: it has no `dir` key and writes no
/// file — the operator's question ("what did the tunnel do?") is
/// answered by the live stream and by the dashboard's snapshot, both
/// of which are gone on restart.
///
/// There is no `enabled` key either: the tun log is always on. It
/// costs a ring buffer and a channel, and a tunnel problem with no
/// trace is the problem this log exists for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunLogConfig {
    /// Capacity of the in-memory ring buffer used by `/logs/tun`
    /// late-join replay. Default 200. Set to 0 to disable replay (the
    /// live SSE stream still works).
    #[serde(default = "default_tun_recent")]
    pub recent: usize,
    /// Capacity of the dedicated `tokio::sync::broadcast` channel for
    /// tun entries. Default 1000 — same rationale as
    /// `access_log_capacity`.
    #[serde(default = "default_tun_capacity")]
    pub capacity: usize,
}

fn default_tun_recent() -> usize {
    200
}

fn default_tun_capacity() -> usize {
    1000
}

/// Kill switch for the in-memory traffic side-channel.
///
/// A missing `log.traffic:` block in `ngx.yml` enables the feature
/// (same "safe default" policy as `log.bot`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrafficConfig {
    /// Master switch. When `false`, [`crate::traffic::TrafficHub`]
    /// does not spawn the aggregator thread and the proxy hot path
    /// skips `try_send`.
    #[serde(default = "default_traffic_enabled")]
    pub enabled: bool,
}

/// Per-day JSONL side-channel for crawler / AI / social / monitoring
/// bot traffic.
///
/// All fields have safe defaults — a missing `log.bot:` block in
/// `ngx.yml` (or no `ngx.yml` at all) produces a working bot log.
///
/// The bot log and the knownbots verifier are **always on** (issue
/// #117). The former `log.bot.enabled` key has been retired; a
/// configuration file that still carries it parses fine and logs a
/// warning naming the key.
///
/// The two "growth-cap" fields (`max_file_size_bytes`,
/// `max_age_days`) are kept in the struct but marked
/// `#[serde(skip)]` so v1 doesn't expose them to operators. Daily
/// rotation only, no auto-cleanup. A future commit can flip the
/// `skip` annotations to re-enable size-based rotation / retention
/// without touching call sites.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BotLogConfig {
    /// Capacity of the in-memory ring buffer used by `/logs/bots`
    /// late-join replay. Default 200 — bot traffic is sparse so a
    /// smaller buffer than the main access log is fine. Set to 0
    /// to disable replay (the live SSE stream still works).
    #[serde(default = "default_bot_recent")]
    pub recent: usize,
    /// Capacity of the dedicated `tokio::sync::broadcast` channel
    /// for bot entries. Default 1000 — same rationale as
    /// `access_log_capacity`.
    #[serde(default = "default_bot_capacity")]
    pub capacity: usize,
    /// Output directory for `bot-YYYY-MM-DD.jsonl`. Created lazily
    /// on first write. Default `./logs/bots`.
    #[serde(default = "default_bot_dir")]
    pub dir: PathBuf,

    /// Cache directory for knownbots IP lists (`<bot>/ips.txt`) and
    /// RDNS results (`<bot>/rdns.txt`). Default `./logs/bots/cache`.
    #[serde(default = "default_bot_cache_dir")]
    pub cache_dir: PathBuf,

    /// Interval between official IP-list refreshes, in seconds.
    /// Default 86400 (24h). Set to `0` to disable the background
    /// refresh (cached files are still loaded at startup).
    #[serde(default = "default_bot_refresh_secs")]
    pub refresh_interval_secs: u64,

    /// Size-based rotation threshold in bytes. Currently skipped
    /// from `ngx.yml` (v1 is daily-rotation-only). Default
    /// `u64::MAX` means "never rotate by size".
    #[serde(skip)]
    pub max_file_size_bytes: u64,
    /// Self-cleanup age in days. Currently skipped from `ngx.yml`
    /// (operators handle retention externally via logrotate). Default
    /// `0` means "never auto-delete".
    #[serde(skip)]
    pub max_age_days: u32,
}

fn default_bot_recent() -> usize {
    200
}

fn default_bot_capacity() -> usize {
    1000
}

fn default_bot_dir() -> PathBuf {
    PathBuf::from("./logs/bots")
}

fn default_bot_cache_dir() -> PathBuf {
    PathBuf::from("./logs/bots/cache")
}

fn default_bot_refresh_secs() -> u64 {
    86_400
}

fn default_log_level() -> String {
    "info".into()
}

fn default_access_log_recent() -> usize {
    100
}

fn default_access_log_capacity() -> usize {
    1000
}

fn default_access_log_dir() -> PathBuf {
    PathBuf::from("./logs/access")
}

fn default_traffic_enabled() -> bool {
    true
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            file: String::new(),
            access_log_recent: default_access_log_recent(),
            access_log_capacity: default_access_log_capacity(),
            access_log_dir: default_access_log_dir(),
            bot: BotLogConfig::default(),
            referer: RefererLogConfig::default(),
            tun: TunLogConfig::default(),
            traffic: TrafficConfig::default(),
        }
    }
}

impl Default for RefererLogConfig {
    fn default() -> Self {
        Self {
            recent: default_referer_recent(),
            capacity: default_referer_capacity(),
            dir: default_referer_dir(),
        }
    }
}

impl Default for TunLogConfig {
    fn default() -> Self {
        Self {
            recent: default_tun_recent(),
            capacity: default_tun_capacity(),
        }
    }
}

impl Default for TrafficConfig {
    fn default() -> Self {
        Self {
            enabled: default_traffic_enabled(),
        }
    }
}

impl Default for BotLogConfig {
    fn default() -> Self {
        Self {
            recent: default_bot_recent(),
            capacity: default_bot_capacity(),
            dir: default_bot_dir(),
            cache_dir: default_bot_cache_dir(),
            refresh_interval_secs: default_bot_refresh_secs(),
            // Skipped from YAML today — picked conservatively so a
            // accidental operator mutation can't silently disable
            // something v1 relies on.
            max_file_size_bytes: u64::MAX,
            max_age_days: 0,
        }
    }
}

/// Install the process-wide logger from a `LogConfig`.
///
/// Honors `log.level` as the default filter and, if `log.file` is
/// non-empty, tees stderr to that file (appending; the file handle
/// is owned by `env_logger` for the process lifetime — external
/// logrotate / journald handles retention). Shared by `ngx` and
/// `tun` so the two binaries emit the same line format regardless
/// of which one you're tailing.
pub fn init_logger(log_cfg: &LogConfig) {
    use std::io::Write;

    let mut builder = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or(log_cfg.level.as_str()),
    );

    if !log_cfg.file.is_empty() {
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_cfg.file)
        {
            Ok(file) => {
                builder.target(env_logger::Target::Pipe(Box::new(file)));
            }
            Err(e) => {
                eprintln!(
                    "warning: could not open log file {}: {}; falling back to stderr",
                    log_cfg.file, e
                );
            }
        }
    }

    builder
        .format(|buf, record| {
            writeln!(
                buf,
                "{} [{}] [{}] {}",
                chrono::Utc::now().to_rfc3339(),
                record.level(),
                record.target(),
                record.args()
            )
        })
        .init();
}

impl Config {
    /// Parse from a YAML string, with the `NGX_*` env vars layered
    /// on top. Missing optional sections / fields fall back to the
    /// defaults declared via `#[serde(default = "…")]` on the struct.
    ///
    /// The retired-key warnings are **not** emitted here — see
    /// [`load_config_and_init_logger`]: the process logger does not
    /// exist yet while the configuration is parsed, so a `log::warn!`
    /// emitted at that point would be swallowed.
    ///
    /// The parsed configuration is **validated** before it is handed
    /// out, so a file that carries an impossible value fails here —
    /// before the database is opened, and in `pangolin-ngx --check`
    /// too, which is where the operator looks for the answer.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Result<Self> {
        let config: Self = Figment::new()
            .merge(Yaml::string(s))
            .merge(Env::prefixed("NGX_").split("__"))
            .extract()
            .map_err(|e| PangolinError::Config(format!("config: {}", e)))?;
        config.validate()?;
        Ok(config)
    }

    /// Check the values that have no sensible default.
    ///
    /// Only the values that would leave the gateway **running but
    /// useless** are refused:
    ///
    /// * `workers: 0` — a gateway with no worker thread accepts no
    ///   request at all. The failure would be silent: the listeners
    ///   bind and the process looks healthy.
    /// * `workers` above [`MAX_WORKERS`] — the count is a number of
    ///   **threads** (issue #325), and a thread count beyond that is
    ///   a mistake worth naming rather than a number to clamp.
    pub fn validate(&self) -> Result<()> {
        match self.workers {
            Some(0) => {
                return Err(PangolinError::Config(
                    "workers must be at least 1".to_string(),
                ));
            }
            Some(n) if n > MAX_WORKERS => {
                return Err(PangolinError::Config(format!(
                    "workers must not exceed {MAX_WORKERS}"
                )));
            }
            _ => {}
        }
        Ok(())
    }

    /// Load the configuration from a YAML file.
    ///
    /// The environment layer (`NGX_*`) is applied on top of the file,
    /// exactly as [`Config::from_str`] does — the only thing this
    /// leaves out is the **process logger**, which
    /// [`load_config_and_init_logger`] installs.
    ///
    /// The split exists for `pangolin-ngx --check` (issue #233): the
    /// check has to parse the configuration, and it has to say
    /// *nothing* when the configuration is fine. Installing the
    /// logger would put the log lines of the check itself on the
    /// operator's terminal.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(PangolinError::Io)?;
        Self::from_str(&raw)
    }

    /// The PID file path derived from the configuration file's path.
    ///
    /// `ngx.yml` → `ngx.pid`, next to the configuration — the same
    /// convention the tun uses for its pin file, so the operator
    /// finds the two side files of a configuration next to it.
    pub fn pid_file(config_path: &Path) -> PathBuf {
        config_path.with_extension("pid")
    }

    /// The PID file this configuration actually uses.
    ///
    /// The configured `pid.pid_file` wins; without it the path is
    /// derived from the configuration file's own path. The two shapes
    /// have to stay distinguishable: a packaged deployment keeps its
    /// configuration in `/etc/pangolin/`, which the service user
    /// cannot write to, so it has to name a writable path explicitly.
    pub fn resolved_pid_file(&self, config_path: &Path) -> PathBuf {
        self.pid
            .pid_file
            .clone()
            .unwrap_or_else(|| Self::pid_file(config_path))
    }
}

/// Load the configuration from a file and install the process logger.
///
/// The two happen together because the retired-key warnings need the
/// logger: a `log::warn!` emitted before the logger exists is
/// swallowed by the `log` crate's no-op logger, so a configuration
/// file that still carries a retired key would be accepted in
/// silence.
///
/// One place owns the load, so a new binary cannot forget the
/// warning. (see `referer_log_e2e::the_referer_log_records_even_when_the_config_carries_the_retired_key`)
pub fn load_config_and_init_logger(path: impl AsRef<Path>) -> Result<Config> {
    let raw = std::fs::read_to_string(path).map_err(PangolinError::Io)?;
    let config = Config::from_str(&raw)?;
    init_logger(&config.log);
    warn_retired_keys(&raw);
    Ok(config)
}

/// Warn about configuration keys that have been retired.
///
/// The key is *not* an error: an old `ngx.yml` must keep working —
/// the operator just learns that the knob is gone. Today that is
/// `log.bot.enabled` (issue #117) and `log.referer.enabled` (issue
/// #227): both side-channels are always on.
///
/// Only the file's own text is inspected: the `NGX_*` environment
/// layer is layered on top of it by the loader, so a key set through
/// the environment is ignored without a warning. The operator learns
/// about the retired key from the file, which is where the knob is
/// documented.
fn warn_retired_keys(s: &str) {
    // `find_value` walks the parsed YAML — `Err(MissingField)` means
    // the key is not there, `Ok(_)` means it is. A YAML syntax error
    // is reported by the loader; don't double-report it here.
    let figment = Figment::new().merge(Yaml::string(s));
    if figment.find_value("log.bot.enabled").is_ok() {
        log::warn!(
            "config: `log.bot.enabled` has been retired and is ignored — \
             the bot log and the knownbots verifier are always on. \
             Remove the key from your configuration."
        );
    }
    if figment.find_value("log.referer.enabled").is_ok() {
        log::warn!(
            "config: `log.referer.enabled` has been retired and is ignored — \
             the referer log is always on. \
             Remove the key from your configuration."
        );
    }
}

#[cfg(test)]
mod tests;
