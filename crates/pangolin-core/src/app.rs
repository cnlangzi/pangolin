//! Application state — shared between gateway (ngx) and admin UI.
//!
//! Both `ngx` (the gateway binary) and `admin` (the UI library) use the same
//! `App` type from this shared crate.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::{ArcSwap, ArcSwapOption};
use pangolin_tun::{TransportKind, TunnelTransport};
use rusqlite::Connection;
use tokio::sync::{Mutex, Notify, RwLock};
use tokio::task::JoinHandle;

use crate::access_log::AccessLogWriter;
use crate::bot::{BotIdentity, verify_bot};
use crate::bot_log::{BotLogBuffer, BotLogEntry, BotLogWriter};
use crate::bot_stats::BotStats;
use crate::cache::CacheAdmin;
use crate::cert_provider::CertProvider;
use crate::dashboard::DashboardStatus;
use crate::index::TunnelClassification;
use crate::log_broadcast::LogBroadcast;
use crate::log_retention::{
    DEFAULT_LOG_ACCESS_RETENTION_DAYS, DEFAULT_LOG_BOT_RETENTION_DAYS,
    DEFAULT_LOG_CLEANUP_INTERVAL_SECS, DEFAULT_LOG_REFERER_RETENTION_DAYS,
};
use crate::provider::{GlobalProviderConfig, GuardRejectionCounter, ProviderKey, ProviderRanges};
use crate::ratelimit::RateLimiter;
use crate::referer::RefererHit;
use crate::referer_log::{RefererLogBuffer, RefererLogEntry, RefererLogWriter};
use crate::referer_stats::RefererStats;
use crate::reputation::build_library;
use crate::supervisor::{SupervisedTask, SupervisorConfig, WriterHealth};
use crate::traffic::TrafficHub;
use crate::tun_log::{TunLogBuffer, TunLogEntry};
use crate::tunnel_session::SessionRegistry;
use crate::warnings::WarnOnce;
use crate::{
    AccessLogBuffer, AccessLogEntry, CertLinkCache, EventBuffer, EventType, Indexes,
    config::Config,
    db,
    types::{ChallengeKind, ChallengeType, DnsProviderKind, SystemConfig},
};
use knownbots::{Validator, ValidatorOptions};

/// In-memory index of DNS-related state, rebuilt from DB on startup and
/// after every admin write. The hot path (TLS handshake) does not read SQLite.
#[derive(Debug, Default, Clone)]
pub struct DnsIndex {
    /// DNS provider registry: name → kind. The actual `Arc<dyn DnsProvider>`
    /// instances are owned by the `ngx` crate's `AcmeState`; this index is
    /// the per-domain lookup table that the issuance pipeline consults.
    pub providers: HashMap<String, DnsProviderKind>,
    /// Per-domain DNS association: domain (FQDN or `*.` form) → provider name.
    /// Wildcard domains store under their `*.example.com` literal; sub-domains
    /// store under their FQDN.
    pub domain_dns: HashMap<String, String>,
}

impl DnsIndex {
    pub fn build(
        providers: &[crate::types::DnsProvider],
        domains: &[crate::types::Domain],
    ) -> Self {
        let providers: HashMap<String, DnsProviderKind> = providers
            .iter()
            .filter(|p| p.enabled)
            .map(|p| (p.name.clone(), p.kind))
            .collect();
        let domain_dns: HashMap<String, String> = domains
            .iter()
            .filter_map(|d| {
                d.dns_provider
                    .as_ref()
                    .map(|p| (d.domain.clone(), p.clone()))
            })
            .collect();
        Self {
            providers,
            domain_dns,
        }
    }

    /// Look up the DNS provider name for a given SAN identifier, FQDN-first
    /// then base (strip the leading label). Returns None if neither lookup
    /// has an association.
    pub fn lookup_dns(&self, lookup: &str) -> Option<String> {
        if let Some(p) = self.domain_dns.get(lookup) {
            return Some(p.clone());
        }
        // For a wildcard lookup like `*.example.com`, the "base" is
        // `example.com` (i.e. strip the `*.` prefix only). For a regular
        // FQDN like `foo.bar.example.com`, the base is `bar.example.com`
        // (strip the leading label).
        let base: &str = if let Some(rest) = lookup.strip_prefix("*.") {
            rest
        } else if let Some((_, rest)) = lookup.split_once('.') {
            rest
        } else {
            // No dot in lookup — can't form a base. (Single-label names
            // are not valid for ACME anyway.)
            return None;
        };
        if base == lookup {
            return None;
        }
        self.domain_dns.get(base).cloned()
    }
}

/// Plan for issuing/renewing a cert. Each SAN identifier gets its own
/// challenge type (DNS-01 for wildcards, DNS-01 for FQDN with a DNS
/// association, HTTP-01 otherwise). An empty `challenges` vec means
/// "do nothing" (the domain has `auto_issue = false`).
///
/// `effective_kind` (issue #55) is the concrete challenge kind the
/// order will use — `http-01` / `dns-01` / `dns-persist-01`. The
/// per-SAN `challenges` list carries the legacy
/// `pangolin_core::ChallengeType` (a 2-variant enum) for
/// compatibility with the existing match arms in `ngx::acme`, and
/// the `effective_kind` field is the source of truth for the
/// wire-level choice. `effective_kind` is always equal for every
/// SAN in the order — splitting the kind per SAN is not supported
/// (the IETF draft puts the wildcard and the bare base in the
/// same order and uses one TXT for both).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuancePlan {
    pub challenges: Vec<(String, ChallengeType)>,
    pub dns_provider_name: Option<String>,
    pub effective_kind: ChallengeKind,
}

/// Decide how to issue/renew a cert for a domain.
///
/// Pure function: no I/O, no async, no DB. The caller supplies the
/// current `DnsIndex` and the `Domain` row to make the decision.
///
/// Rules (issue #55 — supersedes the pre-#55 behaviour):
///   * `domain.auto_issue == false` → empty plan, no-op.
///   * The effective challenge kind is `domain.effective_challenge_kind(...)`:
///     explicit `challenge_kind` wins, otherwise the auto default is
///     `dns-01` if a DNS provider is linked, else `http-01`.
///   * All SANs in the order share the same kind (no per-SAN switching).
///   * Wildcard × http-01 → error containing "RFC 8555 §8.3".
///   * DNS-01 / dns-persist-01 with no DNS provider linked → error
///     pointing at the /dns admin page (scenario C).
///   * Wildcard × no-DNS-provider → error (no per-SAN workaround).
///   * FQDN with an unknown provider → error.
pub fn plan_issuance(
    sans: &[String],
    domain: &crate::types::Domain,
    idx: &DnsIndex,
) -> crate::Result<IssuancePlan> {
    use crate::PangolinError;

    if !domain.auto_issue {
        return Ok(IssuancePlan {
            challenges: vec![],
            dns_provider_name: None,
            effective_kind: ChallengeKind::Http01, // unused when challenges is empty
        });
    }
    if sans.is_empty() {
        return Err(PangolinError::Config(
            "plan_issuance called with empty SAN list".into(),
        ));
    }

    let any_wildcard = sans.iter().any(|s| s.starts_with("*."));

    // First pass: pick the DNS provider the WHOLE order will use
    // (whichever one any of the SANs is associated with, since
    // DNS-01 SANs in a single order all live on the same DNS
    // provider account). The match is done before per-SAN logic
    // so a wildcard can force every SAN in the same order onto
    // Dns01 — the per-domain lookup below would otherwise pick
    // Http01 for the base `yaitoo.cn` (which has no provider
    // attached in the DB) while the wildcard `*.yaitoo.cn` uses
    // Dns01, leaving the base unable to find a matching
    // http-01 challenge.
    let order_provider: Option<String> = sans.iter().find_map(|san| idx.lookup_dns(san).clone());
    if let Some(p) = &order_provider
        && !idx.providers.contains_key(p)
    {
        return Err(PangolinError::Config(format!(
            "order references unknown or disabled dns_provider '{p}'"
        )));
    }
    if any_wildcard && order_provider.is_none() {
        return Err(PangolinError::Config(
            "wildcard SAN in order requires a DNS provider (set dns_provider \
             on the wildcard domain or its base)"
                .into(),
        ));
    }

    // Resolve the effective kind once for the whole order. The
    // domain row's `challenge_kind` (or its auto default) is the
    // single source of truth — there is no per-SAN kind switching.
    //
    // Auto-default: the order-level `order_provider` is consulted
    // (which falls back to a base-domain association). A deeper
    // subdomain that never had a provider set on its own row
    // inherits the base's provider for the auto-default — this is
    // the pre-#55 behaviour and is locked in by the
    // `plan_base_uses_dns01_when_associated` and
    // `plan_mixed_san_list_per_identifier` tests in this file.
    // The wildcard × http-01 case is still rejected below when
    // the wildcard forces Http01.
    let effective = domain.effective_challenge_kind(order_provider.is_some());

    // Wildcard × http-01 — rejected here (plan time) so the operator
    // sees a clear error before the ACME server refuses. The error
    // message MUST contain the literal string "RFC 8555 §8.3" — the
    // admin UI tests grep for it and operators can search the docs
    // for it.
    if any_wildcard && effective == ChallengeKind::Http01 {
        let wildcard = sans
            .iter()
            .find(|s| s.starts_with("*."))
            .cloned()
            .unwrap_or_default();
        return Err(PangolinError::Config(format!(
            "wildcard SAN '{wildcard}' in order cannot be validated with http-01 \
             (RFC 8555 §8.3 — ACME servers do not offer an http-01 \
             challenge for wildcard identifiers). \
             Set this domain's challenge_kind to 'dns-01' or \
             'dns-persist-01', or link a DNS provider to the base \
             domain so the auto-default resolves to dns-01."
        )));
    }

    // DNS-based challenge with no provider — scenario C. The error
    // tells the operator exactly where to go to fix it.
    let needs_dns_provider = matches!(
        effective,
        ChallengeKind::Dns01 | ChallengeKind::DnsPersist01
    );
    if needs_dns_provider && order_provider.is_none() {
        return Err(PangolinError::Config(format!(
            "domain '{domain}' is configured for {effective} but no DNS provider is linked \
             (neither this domain nor its base has a dns_provider set). \
             Add a DNS provider under the /dns admin page and link it to \
             this domain, or switch the domain to challenge_kind = 'http-01' \
             (http-01 is only valid for non-wildcard SANs per RFC 8555 §8.3).",
            domain = domain.domain,
            effective = effective,
        )));
    }

    let required_provider = if needs_dns_provider {
        // Unwrap is safe: we just checked `order_provider.is_none()`
        // and returned the error above.
        order_provider.clone()
    } else {
        None
    };

    // Build the per-SAN plan. All SANs use the same `effective` kind
    // — wildcard × http-01 was rejected above, and the IETF draft
    // uses one TXT for both the wildcard and the bare base in the
    // same order, so splitting the kind per SAN is not supported.
    //
    // The plan still uses `ChallengeType::Dns01` for both `Dns01`
    // and `DnsPersist01` — the wire-level distinction is made
    // later in `pick_and_setup_challenge`, which decides which
    // `instant_acme::ChallengeType` to request and which TXT
    // helper to invoke. The plan carries the kind through
    // `plan.dns_provider_name` + a separate `effective_kind` field
    // would be cleaner, but keeping it on the domain row is the
    // existing convention (issue #55 says: configuration lives on
    // the domain row).
    let ct = match effective {
        ChallengeKind::Http01 => ChallengeType::Http01,
        ChallengeKind::Dns01 | ChallengeKind::DnsPersist01 => ChallengeType::Dns01,
    };
    let challenges: Vec<(String, ChallengeType)> =
        sans.iter().map(|san| (san.clone(), ct)).collect();

    Ok(IssuancePlan {
        challenges,
        dns_provider_name: required_provider,
        effective_kind: effective,
    })
}

/// Cross-crate bridge from the admin UI to the ACME issuance pipeline
/// (issue #45). The retry route lives in `admin`, but the only code
/// that knows how to drive an issuance is `ngx::acme::AcmeState`, and
/// `admin` cannot depend on `ngx` (it would pull pingora + TLS into
/// the admin lib's compile tree). This trait is the seam: ngx
/// implements it on `AcmeState`, registers an `Arc<dyn CertRetrier>`
/// on the `App`, and admin's `POST /certs/retry` dispatches through it.
///
/// `retry` is fire-and-forget from the HTTP caller's perspective — it
/// returns once the issuance has finished (or errored). The HTTP
/// handler can choose to await it for sync UX or spawn it for async.
#[async_trait::async_trait]
pub trait CertRetrier: Send + Sync {
    /// Run a one-shot ACME attempt for `domain`. The implementor is
    /// expected to drive the status row (`Pending`/`Issuing`/…) via
    /// `db::set_cert_status_atomic` so the admin UI converges without
    /// the caller having to do its own bookkeeping.
    async fn retry(&self, domain: &str) -> anyhow::Result<()>;
}

/// The `system_config` row's documented defaults.
///
/// Used when the singleton row is missing (a manual `DELETE FROM
/// system_config` slipped through) — the same fallback `App::new`
/// applies.
fn default_system_config() -> SystemConfig {
    SystemConfig {
        provider: ProviderKey::Direct,
        pgl_headers_enabled: true,
        client_ip_header: None,
        client_country_header: None,
        client_region_header: None,
        origin_guard_enabled: false,
        // The log retention defaults (issue #406): the access log
        // keeps a week, the bot and the referer log a month, and the
        // cleanup worker sweeps the three directories every hour.
        log_access_retention_days: DEFAULT_LOG_ACCESS_RETENTION_DAYS,
        log_bot_retention_days: DEFAULT_LOG_BOT_RETENTION_DAYS,
        log_referer_retention_days: DEFAULT_LOG_REFERER_RETENTION_DAYS,
        log_cleanup_interval_secs: DEFAULT_LOG_CLEANUP_INTERVAL_SECS,
        // The fallback is not a row the dashboard ever pushed, so it
        // is never "synchronised" (issue #273).
        revision: 1,
        synced_revision: 0,
        updated_at: chrono::Utc::now(),
    }
}

/// Shared application state. Owned by `ngx` at runtime; `admin` receives it
/// via `Arc<App>` when handling HTTP requests.
pub struct App {
    /// SQLite connection (sync, protected by mutex for write ops; reads use own conn)
    pub db: Arc<Mutex<Connection>>,
    /// The published routing revision: the routing table and every
    /// view derived from it (the tunnel classification, the rate
    /// limits, the provider configuration).
    ///
    /// Rebuilt from the DB on startup and after each admin write. A
    /// reload publishes a **new** revision with a single swap, so
    /// the routing table and the tunnel classification are never
    /// visible in different states: a reader that holds a revision
    /// sees a self-consistent one (issue #212).
    ///
    /// An `ArcSwap` rather than a lock (issue #331): a reader takes
    /// the revision with `load_full()` — one atomic load plus the
    /// `Arc` clone the old `read().clone()` also paid — and a
    /// publication swaps the whole revision in one write. The ALPN
    /// callback runs in a sync C context inside the handshake and
    /// cannot await, which an `ArcSwap` satisfies without a lock; a
    /// request future holds an owned `Arc`, never a guard.
    pub indexes: ArcSwap<Indexes>,
    /// DNS provider + per-domain association index, rebuilt alongside `indexes`
    pub dns_index: Arc<RwLock<DnsIndex>>,
    /// System-level configuration (V7; fix-client-ip). Loaded once
    /// at startup from the `system_config` singleton row and
    /// refreshed by [`App::reload_indexes`] whenever an admin POST
    /// to `/api/system/config` triggers it. The proxy hot path
    /// reads this on every request (in `AppProxy::request_filter`)
    /// and resolves the client IP through
    /// [`pangolin_core::pgl::resolve_headers`] — see that module's
    /// doc comment for the per-mode semantics.
    ///
    /// Published as an `Arc` **snapshot**, like [`App::indexes`]:
    /// the request path takes the handle with `load_full()`, so a
    /// request future never holds a guard across an `.await` and
    /// never deep-copies the configuration (issue #253). The
    /// publication is an `ArcSwap` for the reason given on
    /// [`App::indexes`] (issue #331).
    ///
    /// The handle is an `Arc` so the cleanup worker can hold on to it
    /// (issue #406): the worker reads the retention from here and
    /// never reads the row again.
    pub system_config: Arc<ArcSwap<SystemConfig>>,
    /// The notification that wakes the log-retention worker when the
    /// retention values are written (issue #406).
    ///
    /// The worker waits on it instead of polling, so a saved
    /// retention applies at once instead of after up to one interval.
    log_retention_signal: Arc<Notify>,
    /// The notification that stops the log-retention cleanup worker
    /// when the process shuts down (issue #406).
    log_retention_shutdown: Arc<Notify>,
    /// The handle of the log-retention cleanup worker, consumed by
    /// the shutdown path. Populated by
    /// [`App::start_log_retention_worker`].
    log_retention_task: parking_lot::Mutex<Option<JoinHandle<()>>>,
    /// Global configuration
    pub config: Config,
    /// The state of the outbound dashboard channel (issue #262).
    ///
    /// The node dials **out** to the dashboard, so the connection is
    /// not visible from the socket table — the node publishes it here
    /// and the settings page reads it.
    ///
    /// In-memory on purpose: it describes a moment, not a fact about
    /// the node's configuration. A restart empties it and the channel
    /// re-establishes itself.
    pub dashboard_status: Arc<parking_lot::RwLock<DashboardStatus>>,
    /// Wakes the outbound dashboard channel when its settings change
    /// (issue #368).
    ///
    /// The channel polls the settings, but a poll is a wait: the
    /// operator who saves the settings would watch the channel sit
    /// out a 60-second backoff before the new address was tried.
    /// The admin UI calls [`App::notify_dashboard_changed`] after it
    /// writes the row, and the channel reads the settings again at
    /// once.
    ///
    /// The signal carries **no payload**: the channel re-reads the
    /// settings and compares them with the ones it is running on. A
    /// stale permit — a signal that arrives after the channel already
    /// picked the change up — is harmless that way.
    pub dashboard_signal: Arc<tokio::sync::Notify>,
    /// The operator asked the channel to reconnect (issue #368).
    ///
    /// A flag and not a setting: the operator asks for a reconnect
    /// **without** changing anything, so the channel cannot tell the
    /// request from a settings change by reading the row.
    pub dashboard_reconnect: Arc<std::sync::atomic::AtomicBool>,
    /// WebSocket path for tunnel registration (e.g. "/tunnel")
    pub ws_path: String,
    /// The live tunnel sessions, by node (issue #291).
    ///
    /// A **node** is the logical tunnel (the `tun` row) and a
    /// **session** is one live connection to it. A node can hold
    /// several sessions at once; exactly one of them is the **Active**
    /// session and carries the traffic, the others are **Standby**.
    ///
    /// The registry lives here rather than in the gateway crate
    /// because the admin UI and the gateway are the same process and
    /// share one `Arc<App>` — the `/tun` page has to show the
    /// sessions, and the operator has to be able to pick the Active
    /// one and disconnect a session.
    ///
    /// The state is in memory only: a session is a runtime fact, not
    /// a configuration.
    pub tun_sessions: Arc<SessionRegistry>,
    /// Per-tun last-seen timestamp (Unix seconds), used by the
    /// admin UI's tun list. Updated by the tunnel accept loop
    /// on each new request.
    pub tun_last_seen: Arc<RwLock<std::collections::HashMap<String, i64>>>,
    /// TLS cert manager (ACME + manual upload)
    pub cert_manager: CertManager,
    /// In-memory event buffer for dashboard activity feed
    pub events: Arc<EventBuffer>,
    /// Wake-up channel: admin writes (DNS provider add/edit/delete, domain
    /// upsert that changes auto_issue or dns_provider) notify here. The
    /// `AcmeState` background loop subscribes and reloads on each tick.
    /// Cheap (just a permit); no shared state.
    pub dns_change_notify: Arc<tokio::sync::Notify>,
    /// Bridge from admin's `POST /certs/retry` to the ACME pipeline
    /// (issue #45). Wired by `ngx::main` after `AcmeState` is built.
    /// `None` in process modes that don't run the ACME service (e.g.
    /// admin-only unit tests), in which case the retry endpoint returns
    /// a 503 with a clear message.
    pub cert_retrier: RwLock<Option<Arc<dyn CertRetrier>>>,
    /// The certificate provider of this node (issue #371).
    ///
    /// One implementation per runtime mode: the standalone node issues
    /// its certificates itself, the cluster node asks the dashboard
    /// for a permit first. The renewal loop, the proxy's challenge
    /// answering and the API's certificate endpoints all go through
    /// this slot, so they do not have to know which mode the node runs
    /// in.
    ///
    /// Wired by `ngx::main` once the ACME state is built; `None` in
    /// process modes that do not run the ACME service (e.g. the
    /// admin-only unit tests).
    pub cert_provider: RwLock<Option<Arc<dyn CertProvider>>>,
    /// Bridge from the admin UI to the edge cache (issue #260).
    ///
    /// Wired by `ngx::main` once the cache runtime exists; `None` when
    /// the operator turned the cache off (or in the admin-only unit
    /// tests), in which case the statistics card reads zeros and the
    /// "clear the cache" button does nothing.
    ///
    /// The lock is a **sync** `parking_lot::RwLock`: the cache is
    /// built on pingora's own thread, which has no tokio runtime to
    /// await on. The handle is read on the admin path only, so the
    /// lock is never on a request's hot path.
    pub cache_admin: parking_lot::RwLock<Option<Arc<dyn CacheAdmin>>>,
    /// Live access log broadcast channel (issue #73). `ngx`'s
    /// `response_filter` calls [`App::push_access_log`] on every
    /// proxied request, which sends through this channel. Admin's
    /// `/api/logs/stream` SSE endpoint subscribes and forwards to
    /// the browser. Capacity is `config.log.access_log_capacity`
    /// (default 1000). A lagged subscriber sees an SSE comment
    /// `: lagged N events` and the stream keeps flowing — we do
    /// **not** crash the channel on LagError.
    ///
    /// The channel carries an `Arc<AccessLogEntry>`: the entry is
    /// built once per request and shared with the ring buffer and
    /// with every subscriber, instead of being copied once per
    /// delivery (issue #224).
    ///
    /// It is a [`LogBroadcast`] rather than a bare
    /// `broadcast::Sender` (issue #335): while nobody listens, the
    /// request path does not take the channel's lock at all.
    pub access_log_tx: LogBroadcast<Arc<AccessLogEntry>>,
    /// Bounded ring buffer of recent access log entries (issue #73).
    /// Late-joining SSE subscribers get a snapshot of this buffer
    /// replayed as the first N `data:` frames before any live
    /// broadcasts. Sized by `config.log.access_log_recent`
    /// (default 100).
    pub access_log_recent: Arc<AccessLogBuffer>,
    /// Background JSONL writer for the access log (issue #385).
    ///
    /// The access log is **always on** — every proxied request leaves
    /// one line in `access-YYYY-MM-DD.jsonl` under
    /// `config.log.access_log_dir`, and the file is rotated at UTC
    /// midnight.
    ///
    /// The writer *exists* in this struct from `App::new` time, but
    /// the task that drains its queue is **not** spawned by `App::new`
    /// itself — `App::new` is called from synchronous `main()` before
    /// any tokio runtime exists, so `Handle::try_current()` would
    /// always fail there. Callers must invoke
    /// [`App::start_access_writer`] exactly once after entering a tokio
    /// runtime (production: inside `block_on_host` in `main.rs`).
    pub access_writer: Option<Arc<AccessLogWriter>>,
    /// `JoinHandle` for the background access-writer task. Populated
    /// by [`App::start_access_writer`], consumed by
    /// [`App::shutdown_access_writer`].
    ///
    /// The handle is the **supervisor**'s, not the writer's: the
    /// supervisor owns the writer task and restarts it when it
    /// panics. See [`Self::access_writer_state`].
    access_writer_task: parking_lot::Mutex<Option<JoinHandle<()>>>,
    /// The supervisor state of the access-log writer.
    ///
    /// Always present, like the bot writer's: the access log is
    /// always on, so there is always a writer to supervise.
    access_writer_state: Arc<SupervisedTask>,
    /// Bot log side-channel (searchenginebots).
    ///
    /// [`App::push_access_log`] runs knownbots verification on the
    /// request's `User-Agent` + client IP and, **only when verified**,
    /// fans the entry out to:
    ///
    ///   - [`Self::bot_log_recent`] — in-memory ring buffer for the
    ///     admin UI's `/logs/bots` late-join replay.
    ///   - [`Self::bot_log_tx`] — dedicated SSE channel
    ///     (`/api/logs/bots/stream`).
    ///   - [`Self::bot_stats`] — per-(bot, host) hit counters for
    ///     the admin dashboard.
    ///   - [`Self::bot_writer`] — async JSONL writer that
    ///     appends one line per entry to
    ///     `bot-YYYY-MM-DD.jsonl` under `config.log.bot.dir`.
    ///
    /// Pending / failed / unknown claims are fail-closed: they never
    /// enter these sinks. Cold RDNS only warms the cache for the
    /// next request.
    ///
    /// All four writes are synchronous on the request hot path
    /// (no `await`); the actual disk write happens in the
    /// background `BotLogWriter::run` task.
    ///
    /// The channel carries an `Arc<BotLogEntry>` (issue #335): the
    /// ring buffer, the statistics, the writer queue and every
    /// subscriber share one allocation instead of one copy each.
    /// It is a [`LogBroadcast`], so the request path does not take
    /// the channel's lock while nobody listens.
    pub bot_log_tx: LogBroadcast<Arc<BotLogEntry>>,
    /// In-memory ring buffer for bot entries (default 200).
    pub bot_log_recent: Arc<BotLogBuffer>,
    /// Per-(bot, host) hit counters.
    pub bot_stats: Arc<BotStats>,
    /// Background JSONL writer. Always populated — the bot log is
    /// always on (issue #117).
    ///
    /// The writer *exists* in this struct from `App::new` time, but
    /// the task that drains its queue is **not** spawned by `App::new`
    /// itself — `App::new` is called from synchronous `main()` before
    /// any tokio runtime exists, so `Handle::try_current()` would
    /// always fail there. Callers must invoke
    /// [`App::start_bot_writer`] exactly once after entering a tokio
    /// runtime (production: inside `block_on_host` in `main.rs`).
    pub bot_writer: Option<Arc<BotLogWriter>>,
    /// knownbots verifier. Always populated — the bot log is always
    /// on (issue #117).
    ///
    /// Built in [`App::new`] (sync, loads disk caches); background
    /// RDNS / IP-refresh workers start in [`App::start_bot_writer`].
    pub bot_verifier: Option<Arc<Validator>>,
    /// The IP reputation library (issue #141).
    ///
    /// `None` when the operator turned the check off, or when the
    /// library failed to build — a failure is logged and the gateway
    /// starts without the check, because refusing to start would turn
    /// a misconfiguration into an outage.
    ///
    /// The handle is published through an `ArcSwapOption` because the
    /// operator can change the provider credentials from the admin
    /// dashboard, and a new credential needs a new library instance:
    /// the key is baked into the instance when it is built, so it
    /// cannot be changed in place. [`App::rebuild_badbots`] publishes
    /// the new instance; the throttle path reads it with `load()`
    /// inside a synchronous scope (issue #331).
    ///
    /// The read happens only on the throttle path, never on a request
    /// that passed the rate limiter.
    pub badbots: ArcSwapOption<badbots::BadBots>,
    /// `JoinHandle` for the background writer task. Populated by
    /// [`App::start_bot_writer`], consumed by
    /// [`App::shutdown_bot_writer`] so the await on shutdown can
    /// observe the task's actual exit (vs. a fixed 5 s sleep).
    /// `parking_lot::Mutex` is fine here — the critical section is
    /// always a single `Option::take` and we never hold the guard
    /// across an await.
    ///
    /// The handle is the **supervisor**'s, not the writer's: the
    /// supervisor owns the writer task and restarts it when it
    /// panics. See [`Self::bot_writer_state`].
    bot_writer_task: parking_lot::Mutex<Option<JoinHandle<()>>>,
    /// The supervisor state of the bot-log writer.
    ///
    /// The writer task is what turns a panic into a dead side
    /// channel, and the panic itself says nothing about which
    /// channel died — so the supervisor restarts the writer and the
    /// admin panel reads the state here to tell "no traffic today"
    /// apart from "the writer is dead".
    bot_writer_state: Arc<SupervisedTask>,

    /// Referer log side-channel (inbound external referrals).
    ///
    /// [`App::push_referer_log`] fans an entry out to:
    ///
    ///   - [`Self::referer_log_recent`] — in-memory ring buffer for
    ///     the admin UI's `/logs/referers` late-join replay.
    ///   - [`Self::referer_log_tx`] — dedicated SSE channel
    ///     (`/api/logs/referers/stream`).
    ///   - [`Self::referer_stats`] — per-(referer_host, host) hit
    ///     counters for the admin dashboard.
    ///   - [`Self::referer_writer`] — async JSONL writer that
    ///     appends one line per entry to
    ///     `referer-YYYY-MM-DD.jsonl` under `config.log.referer.dir`.
    ///
    /// Independent of the bot channel: a bot's referral is a
    /// separate question from "where did this visitor come from",
    /// and the bot channel's fail-closed verification must not leak
    /// into this one.
    ///
    /// All four writes are synchronous on the request hot path
    /// (no `await`); the actual disk write happens in the
    /// background `RefererLogWriter::run` task.
    ///
    /// The channel carries an `Arc<RefererLogEntry>` (issue #335):
    /// the ring buffer, the statistics, the writer queue and every
    /// subscriber share one allocation instead of one copy each.
    /// It is a [`LogBroadcast`], so the request path does not take
    /// the channel's lock while nobody listens.
    pub referer_log_tx: LogBroadcast<Arc<RefererLogEntry>>,
    /// In-memory ring buffer for referral rows (default 200).
    pub referer_log_recent: Arc<RefererLogBuffer>,
    /// Per-(referer_host, host) hit counters.
    pub referer_stats: Arc<RefererStats>,
    /// Background JSONL writer.
    ///
    /// The referer log is always on (issue #227), so the writer
    /// always exists. The field stays an `Option` to mirror the bot
    /// writer's shape; the `None` branch is a safety net, not a
    /// configuration state.
    ///
    /// Like the bot writer, the writer *object* is built in
    /// [`App::new`] but the task that drains its queue is **not**
    /// spawned there — `App::new` runs from synchronous `main()`
    /// before any tokio runtime exists. Callers must invoke
    /// [`App::start_referer_writer`] exactly once after entering a
    /// tokio runtime.
    pub referer_writer: Option<Arc<RefererLogWriter>>,
    /// `JoinHandle` for the background referer-writer task.
    /// Populated by [`App::start_referer_writer`], consumed by
    /// [`App::shutdown_referer_writer`].
    ///
    /// The handle is the **supervisor**'s, not the writer's — the
    /// same arrangement as the bot writer.
    referer_writer_task: parking_lot::Mutex<Option<JoinHandle<()>>>,
    /// The supervisor state of the referer-log writer.
    ///
    /// Always present, like the bot writer's: the referer log is
    /// always on, so there is always a writer to supervise.
    referer_writer_state: Arc<SupervisedTask>,
    /// Tun log side-channel (issue #293).
    ///
    /// The tun log answers "what did the tunnel do?" — the requests
    /// that went through a tun, the tunnel-layer failures with their
    /// machine-readable classification, and the tunnel nodes coming
    /// and going.
    ///
    /// [`Self::push_tun_log`] fans a row out to:
    ///
    ///   - [`Self::tun_log_recent`] — in-memory ring buffer for the
    ///     admin UI's `/logs/tun` late-join replay and for the
    ///     dashboard's `GET /api/v1/logs/tun` snapshot.
    ///   - [`Self::tun_log_tx`] — the dedicated SSE channel
    ///     (`/api/logs/tun/stream`).
    ///
    /// Memory only: no file is written, and the rows are gone on
    /// restart. The write is synchronous (no `await`) and can never
    /// fail a request — a side channel does not take part in the
    /// forwarding decision (AGENTS.md invariant 5).
    ///
    /// The channel carries an `Arc<TunLogEntry>` — one allocation,
    /// shared by the ring buffer and every subscriber — and it is a
    /// [`LogBroadcast`], so the request path does not take the
    /// channel's lock while nobody listens (issue #335).
    pub tun_log_tx: LogBroadcast<Arc<TunLogEntry>>,
    /// In-memory ring buffer for tun entries (default 200).
    pub tun_log_recent: Arc<TunLogBuffer>,
    /// In-memory traffic stats (no persistence). Hot path is
    /// `on_start` / `on_finish` (`try_send` only); aggregation
    /// lives on a dedicated OS thread. See `docs/design/traffic.md`.
    pub traffic: Arc<TrafficHub>,
    /// Domain → cert pre-computed link (fix/cert_www). Built once
    /// at startup from the `domains` × `certs` tables, then
    /// maintained by the domain/cert CRUD hooks. Read on every
    /// TLS handshake by the SNI callback in `crates/ngx/src/tls.rs`. See
    /// `docs/design/cert-link.md` for the full design.
    pub cert_links: CertLinkCache,
    /// Per-site rate limiting (issue #117). Owns the in-memory
    /// runtime state (the request ring, the page ring and the
    /// penalty box of every site) plus the snapshot publisher the
    /// admin UI reads. The *configuration* lives in
    /// [`Indexes::limits`] so it is swapped atomically with the
    /// routing table; the counters here are in-memory only and reset
    /// when the process restarts.
    pub rate_limiter: Arc<RateLimiter>,
    /// The published source-IP ranges of every provider, in memory.
    ///
    /// Keyed by provider; the value is the union of the ranges
    /// fetched from each of the provider's range URLs. The whole
    /// table is published as one snapshot by the fetch service
    /// (`ngx::provider_ip`), so the request path never takes a
    /// database lock to answer the origin guard, and a reader sees
    /// either every provider's previous set or every provider's new
    /// one — never a half-refreshed table (issue #331).
    pub provider_ranges: ArcSwap<ProviderRanges>,
    /// The origin-guard rejection counters (issue #122).
    ///
    /// Guard rejections are answered inside the request filter and
    /// never reach the access log, so this counter is the only place
    /// the operator sees them.
    pub guard_rejections: Arc<GuardRejectionCounter>,
    /// The warnings this process has already written (issue #327).
    ///
    /// The request path warns about **static** configuration errors —
    /// an empty allowlist, a `file://` backend behind a tunnel — and
    /// one such error is worth one line. A warning per request is a
    /// `write(2)` under a global lock on every request that reaches
    /// the site.
    ///
    /// The registry is cleared when a new routing revision is
    /// published, so a warning re-arms when the configuration it
    /// describes changed. See `warnings.rs`.
    pub warn_once: Arc<WarnOnce>,
}

/// Build the IP reputation library from the operator's settings
/// (issue #141).
///
/// `None` when the check is off, and `None` when the library fails to
/// build — the failure is logged and the gateway starts without the
/// reputation check. Refusing to start would turn a misconfiguration
/// into an outage, and the gateway serves traffic whether or not an
/// optional reputation check is available.
fn build_badbots(conn: &Connection) -> Option<Arc<badbots::BadBots>> {
    let settings = match crate::db::get_badbots_config(conn) {
        Ok(s) => s,
        Err(e) => {
            log::error!("badbots: reading the configuration failed: {e}");
            return None;
        }
    };
    if !settings.enabled {
        return None;
    }
    match build_library(&settings) {
        Ok(lib) => Some(lib),
        Err(e) => {
            log::error!("badbots: the reputation library could not be built: {e}");
            None
        }
    }
}

impl App {
    /// Open (or create) the SQLite database, run migrations, build indexes.
    pub fn new(
        db_path: impl AsRef<Path>,
        config: Config,
        cert_manager: CertManager,
    ) -> crate::Result<Self> {
        let mut conn = db::open(db_path.as_ref())?;
        db::migrate(&mut conn)?;

        // Issue #45 follow-up: sweep any cert row left in `Issuing` by a
        // prior process that died mid-ACME-call (panic / OOM / SIGKILL).
        // The row would otherwise spin in `Issuing` until the next
        // renewal scan (default 6 hours), giving operators no
        // self-recovery path. 10 minutes is a safe ceiling on the
        // legitimate ACME wall clock: DNS-01 propagation (≤120s) +
        // order-ready poll (10×5s) + cert poll (30×5s) ≈ 5 minutes
        // worst case, doubled for slack.
        match db::recover_stuck_issuing_rows(&conn, chrono::Duration::minutes(10)) {
            Ok(swept) if !swept.is_empty() => {
                log::warn!(
                    "ACME startup watchdog: reset {} stuck Issuing row(s) to Failed: {}",
                    swept.len(),
                    swept.join(", ")
                );
            }
            Ok(_) => {}
            Err(e) => {
                log::warn!("ACME startup watchdog failed: {}", e);
            }
        }

        let sites = db::list_sites(&conn)?;
        let domains = db::list_domains(&conn)?;
        let providers = db::list_dns_providers(&conn)?;
        // Issue #117: the per-site rate limits and the IP rules are
        // built into the index so a reload swaps the routing table and
        // the limits together.
        let policies = db::list_site_rate_limits(&conn).unwrap_or_default();
        let rules = db::list_ip_rules(&conn).unwrap_or_default();
        // Issue #131: the per-site list of known bots that are **not**
        // exempt on that site. It travels with the routing table, so a
        // site's list is always resolved against the same revision as
        // its routing entry.
        let bot_limits = db::list_site_rate_limit_bots(&conn).unwrap_or_default();
        // Issue #122: the per-site provider overrides and the manual
        // allow ranges, read before the index build so a site's
        // effective provider can be resolved against the global
        // defaults.
        let site_providers = db::list_site_providers(&conn).unwrap_or_default();
        let site_ranges = db::list_site_origin_allow(&conn).unwrap_or_default();

        // fix-client-ip: load the singleton system config. V7
        // seeds the row in the migration, so this normally just
        // succeeds. `QueryReturnedNoRows` is the documented
        // recovery path (a manual SQL DELETE slipped through);
        // any other rusqlite error bubbles up so the binary
        // refuses to launch on a real DB problem.
        let system_config = match db::get_system_config(&conn) {
            Ok(c) => c,
            Err(rusqlite::Error::QueryReturnedNoRows) => default_system_config(),
            Err(e) => return Err(e.into()),
        };
        let global_provider = GlobalProviderConfig::from_system_config(&system_config);
        let system_config = Arc::new(ArcSwap::from_pointee(system_config));
        let indexes = Indexes::build_with_providers(
            sites,
            domains.clone(),
            &policies,
            &rules,
            &bot_limits,
            &site_providers,
            &site_ranges,
            &global_provider,
        );
        let dns_index = DnsIndex::build(&providers, &domains);

        // The runtime state of the rate limiter (the rings and the
        // penalty box) is in-memory only — it starts empty on every
        // boot.
        let rate_limiter = RateLimiter::new();
        rate_limiter.reconfigure(&indexes.limits);

        // fix/cert_www: build the domain → cert pre-computed link
        // cache. Pure derived view over `domains` and `certs`; the
        // SNI callback reads it on every TLS handshake. Built once
        // here and maintained by the CRUD hooks (`relink_for_*`).
        let cert_links = CertLinkCache::load_from_db(&conn)?;

        // Access log live channel (issue #73). The channel needs a
        // real capacity so it has somewhere to queue messages — the
        // `Sender::new(0)` form panics if `recv()` is ever called.
        // `LogBroadcast::new` raises a capacity of 0 to 1, so a
        // misconfigured `access_log_capacity: 0` doesn't crash the
        // binary at startup.
        //
        // The channel is a [`LogBroadcast`] (issue #335): it keeps a
        // count of its own, so the request path does not take the
        // channel's lock while nobody is listening.
        let access_log_recent_capacity = config.log.access_log_recent;
        let access_log_tx = LogBroadcast::new(config.log.access_log_capacity);

        // Access log JSONL writer (issue #385).
        //
        // The access log is **always on**: every proxied request
        // leaves one line in `access-YYYY-MM-DD.jsonl`, so the
        // operator can answer "who was hitting the gateway
        // yesterday" after the fact.
        //
        // The writer *object* is built here, but the task that
        // drains its queue is NOT spawned here — `App::new` runs
        // from synchronous `main()` before any tokio runtime
        // exists. Callers must invoke [`App::start_access_writer`]
        // exactly once after entering a tokio runtime (production:
        // inside `block_on_host` in `main.rs`).
        let access_writer = Some(AccessLogWriter::new(config.log.access_log_dir.clone()));
        // The supervisor state is built next to the writer it
        // supervises: the writer task is spawned later, from inside
        // a tokio runtime, but the state the admin panel reads is
        // available from the start.
        let access_writer_state = SupervisedTask::new();

        // Bot log side-channel (searchenginebots stage-1).
        //
        // The bot log and the knownbots verifier are **always on**
        // (issue #117): the rate limiter's known-bot exemption must
        // be unconditional, and a disabled bot log silently turned
        // the gateway's `P-Known-Bot` header into an empty value.
        // The retired `log.bot.enabled` key is ignored —
        // `warn_retired_keys` names it in the log.
        //
        // The writer *object* is built here, but the task that
        // drains its queue is NOT spawned here. `App::new` runs
        // from synchronous `main()` before any tokio runtime
        // exists, so `Handle::try_current()` would always fail
        // there — silently dropping the writer task and breaking
        // the JSONL side-channel in production (the only test that
        // would have caught this is `#[tokio::test]`-gated, where
        // the runtime does exist). Callers must invoke
        // [`App::start_bot_writer`] exactly once after entering a
        // tokio runtime (production: inside `block_on_host` in
        // `main.rs`).
        let bot_cfg = &config.log.bot;
        let bot_log_tx = LogBroadcast::new(bot_cfg.capacity);
        let bot_log_recent = Arc::new(BotLogBuffer::new(bot_cfg.recent));
        let bot_stats = BotStats::new();
        let refresh = if bot_cfg.refresh_interval_secs == 0 {
            // Effectively disable periodic refresh; workers still
            // handle cold RDNS. A very large interval is fine.
            std::time::Duration::from_secs(u64::MAX / 4)
        } else {
            std::time::Duration::from_secs(bot_cfg.refresh_interval_secs)
        };
        let verifier = Validator::new(ValidatorOptions {
            root: bot_cfg.cache_dir.clone(),
            refresh_interval: refresh,
            ..ValidatorOptions::default()
        })
        .map_err(|e| crate::PangolinError::Config(format!("knownbots init failed: {e}")))?;
        // A bot config the verifier skipped is a crawler the gateway
        // will never verify: its traffic is not recognised as a bot's,
        // it keeps no rate-limit exemption, and it is missing from
        // the admin UI's bot list. The panel reports the same list
        // under "Verification status", but a config the operator
        // wrote is worth a line in the log — the file is skipped
        // silently otherwise, and the operator has to go looking for
        // it.
        for error in verifier.config_errors() {
            log::warn!("bot config skipped: {} — {}", error.path, error.message);
        }
        let bot_writer = Some(BotLogWriter::new(bot_cfg.dir.clone()));
        let bot_verifier = Some(verifier);
        // The supervisor state is built next to the writer it
        // supervises: the writer task is spawned later, from inside
        // a tokio runtime, but the state the admin panel reads is
        // available from the start.
        let bot_writer_state = SupervisedTask::new();

        // IP reputation (issue #141). The configuration lives in the
        // database, not in `ngx.yml` — see `badbots_config` (V12).
        // A library that fails to build is logged and dropped: the
        // gateway serves traffic whether or not an optional reputation
        // check is available.
        let badbots = build_badbots(&conn);

        // Referer log side-channel (inbound external referrals).
        //
        // The side-channel is always on (issue #227) — the channel,
        // the ring buffer, the counters and the writer all exist
        // whatever the configuration says.
        let referer_cfg = &config.log.referer;
        let referer_log_tx = LogBroadcast::new(referer_cfg.capacity);
        let referer_log_recent = Arc::new(RefererLogBuffer::new(referer_cfg.recent));
        let referer_stats = RefererStats::new();
        let referer_writer = Some(RefererLogWriter::new(referer_cfg.dir.clone()));
        let referer_writer_state = SupervisedTask::new();

        // Tun log side-channel (issue #293). Memory only — there is no
        // writer and no directory: the rows live in the ring buffer
        // and on the channel, and they are gone on restart.
        //
        // A `capacity: 0` would make `broadcast::channel` panic at
        // startup, and a typo in the configuration must not take the
        // gateway down — `LogBroadcast::new` raises it to 1.
        let tun_cfg = &config.log.tun;
        let tun_log_tx = LogBroadcast::new(tun_cfg.capacity);
        let tun_log_recent = Arc::new(TunLogBuffer::new(tun_cfg.recent));

        let traffic_enabled = config.log.traffic.enabled;
        Ok(Self {
            db: Arc::new(Mutex::new(conn)),
            indexes: ArcSwap::from_pointee(indexes),
            ws_path: config.tunnel.ws_path.clone(),
            dns_index: Arc::new(RwLock::new(dns_index)),
            system_config,
            log_retention_signal: Arc::new(Notify::new()),
            log_retention_shutdown: Arc::new(Notify::new()),
            log_retention_task: parking_lot::Mutex::new(None),
            config,
            dashboard_status: Arc::new(parking_lot::RwLock::new(DashboardStatus::default())),
            dashboard_signal: Arc::new(tokio::sync::Notify::new()),
            dashboard_reconnect: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tun_sessions: Arc::new(crate::SessionRegistry::new()),
            tun_last_seen: Arc::new(RwLock::new(std::collections::HashMap::new())),
            cert_manager,
            events: Arc::new(EventBuffer::new()),
            dns_change_notify: Arc::new(tokio::sync::Notify::new()),
            cert_retrier: RwLock::new(None),
            cert_provider: RwLock::new(None),
            cache_admin: parking_lot::RwLock::new(None),
            access_log_tx,
            access_log_recent: Arc::new(AccessLogBuffer::new(access_log_recent_capacity)),
            access_writer,
            access_writer_task: parking_lot::Mutex::new(None),
            access_writer_state,
            bot_log_tx,
            bot_log_recent,
            bot_stats,
            bot_writer,
            bot_verifier,
            badbots: ArcSwapOption::new(badbots),
            bot_writer_task: parking_lot::Mutex::new(None),
            bot_writer_state,
            referer_log_tx,
            referer_log_recent,
            referer_stats,
            referer_writer,
            referer_writer_task: parking_lot::Mutex::new(None),
            referer_writer_state,
            tun_log_tx,
            tun_log_recent,
            cert_links,
            traffic: TrafficHub::new(traffic_enabled),
            rate_limiter,
            provider_ranges: ArcSwap::from_pointee(ProviderRanges::new()),
            guard_rejections: Arc::new(GuardRejectionCounter::new()),
            warn_once: Arc::new(WarnOnce::new()),
        })
    }

    /// The state of the outbound dashboard channel (issue #262).
    ///
    /// A snapshot: the caller gets a copy and releases the lock
    /// immediately, so a request future never holds a lock guard
    /// across an `.await`.
    pub fn dashboard_status(&self) -> DashboardStatus {
        self.dashboard_status.read().clone()
    }

    /// Publish the state of the outbound dashboard channel.
    ///
    /// The lock is **sync** (`parking_lot`): the outbound client
    /// writes the state from an async task, but the write is a single
    /// assignment and must not await.
    pub fn set_dashboard_status(&self, status: DashboardStatus) {
        *self.dashboard_status.write() = status;
    }

    /// Tell the outbound dashboard channel that its settings changed
    /// (issue #368).
    ///
    /// The channel re-reads the settings and compares them with the
    /// ones it is running on, so a signal that arrives when nothing
    /// changed does nothing — the channel keeps waiting out its
    /// backoff instead of dialling again.
    ///
    /// `notify_one` stores a permit when nobody is waiting for it: a
    /// signal that arrives while the channel is dialling is not lost.
    pub fn notify_dashboard_changed(&self) {
        self.dashboard_signal.notify_one();
    }

    /// Ask the outbound dashboard channel to reconnect at once
    /// (issue #368).
    ///
    /// The operator's "reconnect now" button: the channel may be
    /// sitting out a backoff, and the operator wants the dial to
    /// happen without waiting for it.
    ///
    /// The request is a **flag** and not a payload on the signal: a
    /// signal that arrives when nothing changed is harmless, but a
    /// request to reconnect has to survive until the channel reads it.
    pub fn request_dashboard_reconnect(&self) {
        self.dashboard_reconnect
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.dashboard_signal.notify_one();
    }

    /// Whether a reconnect was asked for — and consumes the request.
    ///
    /// A request that nobody acts on is dropped: the channel dials
    /// again on its own schedule anyway.
    pub fn take_dashboard_reconnect(&self) -> bool {
        self.dashboard_reconnect
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    /// Run a synchronous SQLite query **off** the async worker
    /// threads (issue #253).
    ///
    /// The connection is a synchronous `rusqlite` connection behind a
    /// `tokio::sync::Mutex`, so a query that takes a while blocks
    /// whichever worker thread ran it — and the worker threads are
    /// the ones that proxy requests. `with_db` moves the work onto
    /// the runtime's blocking pool: the closure gets the connection
    /// and returns whatever it computed, and the caller awaits the
    /// result.
    ///
    /// The closure must be `Send + 'static` because it moves to
    /// another thread, and it runs with the connection's lock held —
    /// take the lock once, for the whole query, not once per
    /// statement.
    ///
    /// The `Err` is the join error: the closure panicked. A panic in
    /// the closure does not take the process down (the blocking pool
    /// catches it), but the query's result is lost, so the caller
    /// has to decide what to answer.
    ///
    /// `block_in_place` would be the obvious alternative, but it
    /// **panics** on a current-thread runtime — and this repository's
    /// tests use `#[tokio::test]`, which is exactly that. The
    /// blocking pool has no such restriction.
    pub async fn with_db<F, R>(&self, f: F) -> Result<R, tokio::task::JoinError>
    where
        F: FnOnce(&Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let conn = db.blocking_lock();
            f(&conn)
        })
        .await
    }

    /// Like [`App::with_db`], but the query cannot fail: a panic in
    /// the closure is logged and the caller gets the **default**
    /// value instead.
    ///
    /// For the read paths whose pre-migration behaviour was
    /// `unwrap_or_default()` — the caller never saw a database error,
    /// so it must not start seeing one now. The panic is still
    /// reported, because a query that panics is a bug and not a
    /// missing row.
    pub async fn with_db_or<R, F>(&self, f: F) -> R
    where
        F: FnOnce(&Connection) -> R + Send + 'static,
        R: Send + 'static + Default,
    {
        match self.with_db(f).await {
            Ok(value) => value,
            Err(e) => {
                log::warn!("database: the query panicked: {e}");
                R::default()
            }
        }
    }

    /// Like [`App::with_db`], but the query reports its own failure:
    /// the closure returns a [`rusqlite::Result`] and a panic in the
    /// closure is reported as a database error too.
    ///
    /// For the write paths, where "the row was not written" has to
    /// reach the operator instead of being swallowed. The query's own
    /// error keeps its text — see [`crate::DbError`].
    pub async fn with_db_res<R, F>(&self, f: F) -> Result<R, crate::DbError>
    where
        F: FnOnce(&Connection) -> rusqlite::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        match self.with_db(f).await {
            Ok(result) => result.map_err(Into::into),
            Err(e) => Err(e.into()),
        }
    }

    /// Install the [`CertRetrier`] bridge once the ACME pipeline is built.
    /// Called from `ngx::main` after `AcmeState::empty()` produces the
    /// concrete retrier. Idempotent — re-installing replaces the prior
    /// retrier (useful for tests that swap a real `AcmeState` for a
    /// fake during one process lifetime).
    pub async fn set_cert_retrier(&self, retrier: Arc<dyn CertRetrier>) {
        *self.cert_retrier.write().await = Some(retrier);
    }

    /// Install the [`CertProvider`] of this node (issue #371).
    ///
    /// Called from `ngx::main` once the ACME state is built: the
    /// provider is the mode-specific face of the certificate pipeline,
    /// and the renewal loop, the proxy and the API all go through it.
    /// Idempotent — re-installing replaces the prior provider.
    pub async fn set_cert_provider(&self, provider: Arc<dyn CertProvider>) {
        *self.cert_provider.write().await = Some(provider);
    }

    /// The certificate provider of this node, if one is installed.
    ///
    /// The read is a **clone** of the handle, so the caller never holds
    /// the lock across an `.await`.
    pub async fn cert_provider(&self) -> Option<Arc<dyn CertProvider>> {
        self.cert_provider.read().await.clone()
    }

    /// Install the [`CacheAdmin`] bridge once the edge cache is built.
    ///
    /// Called from `ngx::main` after the cache runtime exists. The
    /// handle is what the admin UI's statistics card and its "clear
    /// the cache" button talk to (issue #260).
    pub fn set_cache_admin(&self, admin: Arc<dyn CacheAdmin>) {
        *self.cache_admin.write() = Some(admin);
    }

    /// The edge cache's counters.
    ///
    /// A gateway that runs without a cache answers with zeros rather
    /// than an error: the statistics card has to render either way,
    /// and a missing cache is not a failure (issue #260).
    pub fn cache_stats(&self) -> crate::CacheStats {
        let admin = self.cache_admin.read().clone();
        admin.map(|admin| admin.stats()).unwrap_or_default()
    }

    /// Drop every entry the edge cache holds.
    ///
    /// A gateway that runs without a cache does nothing.
    ///
    /// The disk tier's deletion is **blocking I/O**, so it runs on the
    /// blocking pool: emptying a cache with a thousand files must not
    /// stall the admin listener (issue #260).
    pub async fn clear_cache(&self) {
        let admin = self.cache_admin.read().clone();
        let Some(admin) = admin else {
            return;
        };
        if let Err(e) = tokio::task::spawn_blocking(move || admin.clear_all()).await {
            log::warn!("cache: the cache cleaner died: {e}");
        }
    }

    /// The catalog of the cached objects (issue #418).
    ///
    /// A gateway that runs without a cache answers with an empty page:
    /// there is nothing to list, and that is not a failure.
    ///
    /// The scan does no disk I/O, so it runs on the caller's thread.
    pub fn cache_entries(
        &self,
        query: &crate::cache::CacheEntryQuery,
    ) -> crate::cache::CacheEntryPage {
        let admin = self.cache_admin.read().clone();
        admin.map(|admin| admin.entries(query)).unwrap_or_default()
    }

    /// Drop the cached objects the scope names (issue #418).
    ///
    /// A gateway that runs without a cache removes nothing.
    ///
    /// The disk tier's deletion is **blocking I/O**, so it runs on the
    /// blocking pool, the way the clear does.
    pub async fn purge_cache(
        &self,
        scope: &crate::cache::CachePurgeScope,
    ) -> crate::cache::CachePurgeResult {
        let admin = self.cache_admin.read().clone();
        let Some(admin) = admin else {
            return crate::cache::CachePurgeResult::default();
        };
        let scope = scope.clone();
        match tokio::task::spawn_blocking(move || admin.purge(&scope)).await {
            Ok(result) => result,
            Err(e) => {
                log::warn!("cache: the cache purge died: {e}");
                crate::cache::CachePurgeResult::default()
            }
        }
    }

    /// Rebuild the IP reputation library from the operator's settings
    /// (issue #141).
    ///
    /// Called after the dashboard wrote new settings. A provider key is
    /// baked into the library instance when it is built, so a new key
    /// needs a new instance — there is no way to change one in place.
    ///
    /// The old instance is replaced atomically: the request path reads
    /// the published handle, so a request that is in flight keeps the
    /// instance it started with.
    pub async fn rebuild_badbots(&self) {
        // The query runs on the blocking pool: a worker thread that
        // runs it is a worker thread that is not proxying requests
        // (issue #254).
        let library = self.with_db_or(build_badbots).await;
        self.badbots.store(library);
    }

    /// The operator's IP reputation settings (issue #141).
    ///
    /// Read from the `badbots_config` singleton row — the settings
    /// live in the database, not in `ngx.yml`.
    pub async fn badbots_settings(&self) -> crate::Result<crate::BadbotsSettings> {
        self.with_db_res(crate::db::get_badbots_config)
            .await
            .map_err(Into::into)
    }

    /// Reload indexes from DB. Called after every admin write operation.
    /// Also fires `dns_change_notify` so the `AcmeState` background loop
    /// picks up new DNS providers / domain associations.
    ///
    /// fix/cert_www: also rebuilds the `cert_links` cache so an
    /// out-of-band `INSERT INTO certs` (e.g. SQL console, a test
    /// writing a cert blob post-startup) becomes visible to the
    /// SNI callback without requiring a process restart. CRUD hooks
    /// keep the cache warm in the normal case; this method is the
    /// recovery path.
    pub async fn reload_indexes(&self) {
        // The current in-memory value, kept as the fallback when the
        // database read fails. Taken before the DB lock is taken so
        // the two are never held at the same time.
        let previous_system_config = self.system_config.load_full();
        let fallback_system_config = (*previous_system_config).clone();
        // The cache clone shares its backing table with
        // `self.cert_links`, so the rebuild below publishes into the
        // table the SNI callback reads.
        let cert_links = self.cert_links.clone();
        // Every read runs on the blocking pool, under one lock, so
        // the revision is built from a single view of the database
        // (issue #254).
        let loaded = self
            .with_db(move |conn| {
                let sites = db::list_sites(conn).unwrap_or_default();
                let domains = db::list_domains(conn).unwrap_or_default();
                let providers = db::list_dns_providers(conn).unwrap_or_default();
                // Issue #117: reload the per-site rate limits + IP rules with
                // the routing table.
                let policies = db::list_site_rate_limits(conn).unwrap_or_default();
                let rules = db::list_ip_rules(conn).unwrap_or_default();
                // Issue #131: the per-site bot lists travel with the routing
                // table, so a site's list is always resolved against the same
                // revision as its routing entry.
                let bot_limits = db::list_site_rate_limit_bots(conn).unwrap_or_default();
                // Issue #122: the per-site provider overrides and the manual
                // allow ranges travel with the routing table, so a site's
                // effective provider is always resolved against the same
                // revision as its routing entry.
                let site_providers = db::list_site_providers(conn).unwrap_or_default();
                let site_ranges = db::list_site_origin_allow(conn).unwrap_or_default();
                // The global defaults come from `system_config`; they are
                // read **before** the index build so the effective provider of
                // every site is resolved against the current global value.
                let system_config = match db::get_system_config(conn) {
                    Ok(c) => c,
                    Err(rusqlite::Error::QueryReturnedNoRows) => default_system_config(),
                    Err(e) => {
                        // A transient DB error: the in-memory value is left
                        // untouched — same policy as before the provider
                        // change. The operator can recover by POSTing
                        // /api/system/config (which calls
                        // update_system_config + this reload again).
                        log::warn!("system_config: reload from DB failed: {e}");
                        fallback_system_config
                    }
                };
                let global_provider = GlobalProviderConfig::from_system_config(&system_config);
                let indexes = Indexes::build_with_providers(
                    sites,
                    domains.clone(),
                    &policies,
                    &rules,
                    &bot_limits,
                    &site_providers,
                    &site_ranges,
                    &global_provider,
                );
                let dns_index = DnsIndex::build(&providers, &domains);
                // Rebuild cert_links (fix/cert_www). The rebuild builds a new
                // table and publishes it under one write lock, so a handshake
                // sees either the whole old table or the whole new one —
                // never an empty or half-filled one (issue #213).
                //
                // Best-effort: if the rebuild fails (e.g. a transient DB
                // error), it returns before the swap, so the live table keeps
                // every link it already had. We log the error and carry on;
                // the cache is a derived view and catches up on the next
                // reload.
                if let Err(e) = cert_links.reload_from_db(conn) {
                    log::warn!("cert_links: reload from DB failed: {}", e);
                }
                // Issue #141: rebuild the reputation library. The admin POST
                // rebuilds it right after it writes the row; this is the
                // out-of-band recovery path — an operator who edited the
                // `badbots_config` row with `sqlite3` gets the change with a
                // `POST /api/reload`, like every other index-derived state.
                let badbots = build_badbots(conn);
                (indexes, dns_index, system_config, badbots)
            })
            .await;
        let (indexes, dns_index, system_config, badbots) = match loaded {
            Ok(loaded) => loaded,
            Err(e) => {
                // The query panicked: the previous revision stays in
                // force. A panic in a read is a bug, and the gateway
                // keeps serving with the revision it already has
                // (invariant 6: failures stay local).
                log::warn!("reload_indexes: the database read panicked: {e}");
                return;
            }
        };
        // Reconfigure the rate limiter *before* the new index becomes
        // visible: the runtime state (rings, penalty box) must exist
        // by the time a request sees the new policy.
        self.rate_limiter.reconfigure(&indexes.limits);
        // Publish the new routing revision. One swap, one revision:
        // the routing table and the tunnel classification the ALPN
        // callback reads are never visible in different states
        // (issue #212).
        //
        // `swap` hands the outgoing revision back, so this thread drops
        // its handle to it at once — a request that took the revision
        // with `load_full()` keeps it alive until it answers, so the
        // teardown happens wherever the last handle goes. `swap` waits
        // for the short-lived `load()` guards on the old revision
        // first, so none of them borrows a map that is being freed
        // (issue #331).
        let previous = self.indexes.swap(Arc::new(indexes));
        drop(previous);
        // The warnings re-arm with the revision (issue #327): they
        // describe a **configuration**, and a new configuration may
        // have fixed the condition they named. A failed reload — the
        // early return above — keeps the old revision in force, and
        // the old warnings with it.
        self.warn_once.clear();
        *self.dns_index.write().await = dns_index;
        // fix-client-ip: publish the singleton. It was read above
        // (before the index build) so the effective provider of every
        // site could be resolved against it.
        self.system_config.store(Arc::new(system_config));
        self.badbots.store(badbots);
        // Wake the AcmeState loop (if any) so it re-reads dns_providers.
        self.dns_change_notify.notify_one();
    }

    /// The tunnel classification of the currently published routing
    /// revision: the domains whose owning site has a `tun_name:`
    /// backend prefix, and the tunnel node that serves each of them.
    ///
    /// Both views are returned by handle — the caller gets the very
    /// allocations the revision holds, so the TLS ALPN callback can
    /// let go of the revision before it looks at them. They come from
    /// the same publication as the routing table, so a reload can
    /// never expose a routing table from one revision next to a
    /// classification from another (issue #212). They also come from
    /// the same **read**, so the classification and the tun map can
    /// never be a revision apart (issue #210).
    ///
    /// Note what this does **not** cover: a connection that already
    /// negotiated `h2` keeps that protocol after its host is
    /// re-pointed at a tunnel. That window belongs to the
    /// connection's lifetime, not to the publication.
    ///
    /// Sync on purpose: the ALPN callback runs inside the OpenSSL
    /// handshake and cannot await. The read is a short-lived `load()`
    /// guard (issue #331) — both handles are cloned out of it before
    /// it is released, so nothing is borrowed past this function.
    pub fn tunnel_classification(&self) -> TunnelClassification {
        let indexes = self.indexes.load();
        TunnelClassification {
            domains: indexes.tunnel_domains.clone(),
            hosts: indexes.tunnel_hosts.clone(),
        }
    }

    /// The effective provider of the site that serves `host`.
    ///
    /// The provider is **effective**: the site's own override wins,
    /// the global default comes next, and `direct` is the last
    /// resort — the same chain `docs/design/provider.md` describes.
    /// The index build already applied it, so this is one lookup in
    /// the published revision.
    ///
    /// `None` when no site owns the host: the request never had a
    /// site to begin with. The HTTP/3 endpoint reads this during the
    /// QUIC handshake, where the only thing the client has sent is
    /// the SNI, and refuses the handshake for a site behind a front
    /// CDN or load balancer — those terminate the client's connection
    /// themselves, so offering h3 to them would be a false offer.
    ///
    /// Sync on purpose: the QUIC certificate resolver runs inside the
    /// TLS handshake and cannot await. The read is a short-lived
    /// `load_full()` (issue #331) — the revision is owned by the
    /// caller, not borrowed past this function.
    pub fn provider_for_host(&self, host: &str) -> Option<ProviderKey> {
        let indexes = self.indexes.load_full();
        let site = crate::index::site_of_host(&indexes.domain, host)?;
        // The index carries **one** provider entry per site — the
        // effective provider, the site's own override with the
        // global defaults filled in (see `docs/design/provider.md`).
        // A site without an entry is a revision the index build does
        // not produce, so the answer is "no provider": the HTTP/3
        // gate refuses it rather than guessing `direct` and letting
        // a front CDN's site through.
        Some(indexes.providers.get(&site.name)?.provider)
    }

    /// The transport a tun's Active session runs on.
    ///
    /// `None` when the tun has no session — it is offline, or it never
    /// connected. The ALPN callback treats that as "unknown transport"
    /// and keeps the vhost on HTTP/1.1, because a tun that comes back
    /// on the WebSocket fallback must not be offered h2 (issue #210).
    ///
    /// The answer follows the **Active** session: a node may hold
    /// several sessions, and the transport the vhost may negotiate
    /// with is the one that carries the traffic (issue #291, R11).
    ///
    /// Sync on purpose: the ALPN callback runs inside the OpenSSL
    /// handshake and cannot await.
    pub fn tun_kind(&self, name: &str) -> Option<TransportKind> {
        self.tun_sessions.active_kind(name)
    }

    /// Register a live tunnel session. Called when a tun node connects
    /// — over QUIC or over the WebSocket/TCP fallback.
    ///
    /// The transport is recorded here, next to the session itself, so
    /// the two can never disagree: the ALPN callback asks
    /// [`App::tun_kind`] which transport the Active session runs on,
    /// and this is the only place a session enters the registry
    /// (issue #210).
    ///
    /// The **first** session of a node becomes its Active one; every
    /// later one is a Standby (issue #291, R4).
    pub fn register_tun_session(
        &self,
        session: crate::TunSession,
        closer: Option<crate::SessionCloser>,
    ) -> crate::Registration {
        self.tun_sessions.register(session, closer)
    }

    /// Publish the parts of a session that the handshake produced
    /// after the registration (issue #291, R8).
    ///
    /// The WebSocket/TCP transport can only be built once the upgrade
    /// response was written, and the session is registered **before**
    /// that response goes out — so the transport and the closer are
    /// published here, right after they exist.
    pub fn attach_tun_session(
        &self,
        id: u64,
        transport: Option<Arc<dyn TunnelTransport>>,
        closer: Option<crate::SessionCloser>,
    ) -> bool {
        self.tun_sessions.attach(id, transport, closer)
    }

    /// Remove a tunnel session **by its id**.
    ///
    /// The removal is by id because a tun can reconnect — on the same
    /// transport or on the other one — while the previous session's
    /// cleanup is still running. Removing the *new* session would
    /// leave the proxy with no route to a tun that is online, and it
    /// would undo a takeover that already happened
    /// (issue #291, R6).
    pub fn remove_tun_session(&self, id: u64) -> Option<crate::Removal> {
        self.tun_sessions.remove(id)
    }

    /// Add an event to the dashboard activity feed.
    pub fn add_event(&self, event: EventType) {
        self.events.push(crate::Event::new(event));
    }

    /// Get all events (newest first).
    pub fn get_events(&self) -> Vec<crate::Event> {
        self.events.get_all()
    }

    /// Get the most recent N events.
    pub fn get_recent_events(&self, n: usize) -> Vec<crate::Event> {
        self.events.get_recent(n)
    }

    /// Push an access log entry into the live broadcast channel and
    /// the bounded ring buffer (issue #73).
    ///
    /// The two writes are decoupled on purpose:
    ///   - The ring buffer is sync (`parking_lot::Mutex`); we hold it
    ///     for a `push_back` + bound check, no I/O.
    ///   - The broadcast is async-aware but `send` itself does not
    ///     `.await`. `tokio::sync::broadcast::Sender::send` is
    ///     documented as non-blocking.
    ///
    /// On `SendError` (no active subscribers) the entry is *still*
    /// appended to the ring buffer — late joiners can replay it. On
    /// `LagError(skipped)` (a subscriber fell behind by `skipped`
    /// messages) we drop the entry from the broadcast but keep it
    /// in the ring buffer; the SSE endpoint emits `: lagged N events`
    /// and continues. We never panic and never block.
    ///
    /// ## Bot side-channel
    ///
    /// When the bot log is enabled AND the entry carries a
    /// `User-Agent` AND knownbots **verifies** the UA + client IP,
    /// the entry is fanned out to the bot ring buffer, stats
    /// counters, JSONL writer queue, and bot SSE broadcast. The
    /// whole fan-out is synchronous (no `.await`).
    ///
    /// Unverified claims (forged UA, cold RDNS, unknown UA) are
    /// fail-closed: they never touch the bot sinks.
    ///
    /// ## One entry, many holders
    ///
    /// The entry is wrapped in an `Arc` **once**, here, and the same
    /// allocation is handed to the ring buffer, to the broadcast and
    /// (through it) to every subscriber (issue #224). The fan-out
    /// copies a reference count, not the entry.
    pub fn push_access_log(&self, entry: AccessLogEntry) {
        // The caller had no verdict, so this method verifies the
        // crawler itself. The proxy does **not** come through here:
        // it verifies once per request and hands the verdict in (see
        // [`App::push_access_log_verified`]).
        //
        // The bot side-channel's presence is checked **first**: with
        // no writer there is nothing to verify for, and the
        // verification is the expensive part.
        let bot = if self.bot_writer.is_some() {
            self.verify_entry_bot(&entry)
        } else {
            None
        };
        self.push_access_log_verified(Arc::new(entry), bot);
    }

    /// Push an access-log entry whose bot identity is **already
    /// known** (issue #253).
    ///
    /// The verification is the expensive part of the bot side-channel
    /// — a user-agent match plus an address-range scan — and the
    /// proxy needs the verdict anyway (for the `P-Known-Bot` header
    /// and for the rate limiter). Running it again here bought
    /// nothing, so the caller hands the verdict in and this method
    /// only fans the entry out.
    ///
    /// `bot` is `None` when the request did not come from a verified
    /// crawler — the bot sinks stay untouched then, exactly as they
    /// did when the verification failed here.
    ///
    /// ## Three sinks, one entry
    ///
    /// The entry is fanned out to the ring buffer, the live channel
    /// and the JSONL writer (issue #385) **before** the bot branch
    /// runs: the bot branch returns early for every request that is
    /// not a verified crawler, and most traffic is not a crawler.
    pub fn push_access_log_verified(&self, entry: Arc<AccessLogEntry>, bot: Option<BotIdentity>) {
        // 1) ring buffer (sync, fast path). Even if the broadcast
        //    later drops the entry, the ring buffer always keeps
        //    the most-recent N entries for late-join replay.
        self.access_log_recent.push(entry.clone());

        // 2) live broadcast. Errors are *expected* (zero subscribers)
        //    so we discard the Result. A Lagged subscriber is the
        //    SSE endpoint's responsibility to surface.
        //
        //    With nobody listening the channel is not touched at all
        //    (issue #335) — the wrapper knows the subscriber count
        //    without taking the channel's lock.
        let _ = self.access_log_tx.send(entry.clone());

        // 3) The JSONL writer (issue #385). Every entry that enters
        //    the access log leaves one line in
        //    `access-YYYY-MM-DD.jsonl`.
        //
        //    The enqueue has to happen **before** the bot branch
        //    below: that branch returns early for every request
        //    that is not a verified crawler, and the overwhelming
        //    majority of the traffic is not a crawler. Placing the
        //    enqueue after it would leave the file empty for
        //    everything but the bots.
        //
        //    The call is synchronous and never awaits — a mutex push
        //    and a `Notify` poke. The disk write happens in the
        //    background writer task, so a slow disk costs the log a
        //    few rows and never a request its latency.
        if let Some(writer) = self.access_writer.as_ref() {
            writer.enqueue(entry.clone());
        }

        // 4) Bot side-channel. The writer is always present (the bot
        //    log is always on — issue #117), but the `Option` stays
        //    so a caller that wants to run without the side-channel
        //    can build an `App` without one.
        let Some(writer) = self.bot_writer.as_ref() else {
            return;
        };
        let Some(bot) = bot else {
            return;
        };
        let Some(bot_entry) = BotLogEntry::from_access_log(&entry, bot) else {
            return;
        };

        // One allocation for the whole fan-out (issue #335): the ring
        // buffer, the statistics, the writer queue and the channel
        // share the same entry instead of one copy each.
        let bot_entry = Arc::new(bot_entry);
        self.bot_log_recent.push(bot_entry.clone());
        self.bot_stats.record(&bot_entry);
        writer.enqueue(bot_entry.clone());
        let _ = self.bot_log_tx.send(bot_entry);
    }

    /// The verified bot identity of an access-log entry.
    ///
    /// `None` when there is nothing to verify: no verifier, no user
    /// agent, or a client IP that is not an address. The
    /// non-IP sentinels ("unknown" and friends) fail closed — a
    /// `debug` line, so a misconfigured frontend is visible under
    /// `RUST_LOG=pangolin_core=debug` without a warn on every
    /// request.
    fn verify_entry_bot(&self, entry: &AccessLogEntry) -> Option<BotIdentity> {
        let verifier = self.bot_verifier.as_ref()?;
        let ua = entry.user_agent.as_deref()?;
        let Ok(ip) = entry.client_ip.parse::<std::net::IpAddr>() else {
            log::debug!(
                "bot verify skipped: client_ip {:?} is not an IP",
                entry.client_ip
            );
            return None;
        };
        verify_bot(verifier, ua, ip)
    }

    /// Snapshot the access log ring buffer in chronological order
    /// (oldest first). Used by the SSE endpoint to replay entries
    /// on connect. Returns an empty Vec if the buffer is disabled
    /// (`access_log_recent: 0`).
    ///
    /// The entries are `Arc`s: the caller shares the very same
    /// allocation the ring buffer holds (issue #224).
    pub fn recent_access_log(&self) -> Vec<Arc<AccessLogEntry>> {
        self.access_log_recent.snapshot()
    }

    /// Fan one external-referral row out to the referer channel.
    ///
    /// Called by the proxy once it has decided that a request is an
    /// *external* referral (a top-level document navigation whose
    /// `Referer` host belongs to another site — see
    /// [`crate::referer::is_external_referer`]).
    ///
    /// It is a **separate** method rather than a branch inside
    /// [`App::push_access_log`]: the bot branch of that method
    /// returns early in three places, so a referer branch placed
    /// after it would never fire. It also keeps the *classification*
    /// out of [`AccessLogEntry`]: the entry carries the raw
    /// `Referer` header (issue #228), this method carries the parsed
    /// [`RefererHit`]. The general `/logs` SSE stream and the bot
    /// JSONL are otherwise unaffected.
    ///
    /// The whole fan-out is synchronous (no `.await`); the actual
    /// disk write happens in the background `RefererLogWriter::run`
    /// task.
    ///
    /// No-op when the writer is absent. The side-channel is always on
    /// (issue #227), so the writer always exists — the `None` branch
    /// is a safety net.
    pub fn push_referer_log(&self, entry: &AccessLogEntry, hit: &RefererHit) {
        let Some(writer) = self.referer_writer.as_ref() else {
            return;
        };
        let referer_entry = RefererLogEntry::from_access_log(entry, hit);

        // One allocation for the whole fan-out (issue #335): the ring
        // buffer, the statistics, the writer queue and the channel
        // share the same entry instead of one copy each.
        let referer_entry = Arc::new(referer_entry);
        self.referer_log_recent.push(referer_entry.clone());
        self.referer_stats.record(&referer_entry);
        writer.enqueue(referer_entry.clone());
        let _ = self.referer_log_tx.send(referer_entry);
    }

    /// Snapshot the referer log ring buffer in chronological order
    /// (oldest first). Used by `/api/logs/referers/stream` to replay
    /// entries on connect. Empty Vec when `referer.recent: 0`.
    ///
    /// The entries are shared (`Arc`), so the snapshot is a set of
    /// reference-count bumps, not copies (issue #335).
    pub fn recent_referer_log(&self) -> Vec<Arc<RefererLogEntry>> {
        self.referer_log_recent.snapshot()
    }

    /// Fan one row out to the tun log (issue #293).
    ///
    /// The row goes into the ring buffer (the replay source and the
    /// dashboard's snapshot) and onto the live channel (the admin
    /// page's SSE tail).
    ///
    /// The whole fan-out is synchronous — no `await` on the request
    /// hot path — and it cannot fail: the broadcast's `Err` only
    /// means "nobody is listening", which is the normal case for a
    /// gateway whose operator has no page open. With nobody
    /// listening the channel is not touched at all (issue #335).
    pub fn push_tun_log(&self, entry: TunLogEntry) {
        let entry = Arc::new(entry);
        self.tun_log_recent.push(entry.clone());
        let _ = self.tun_log_tx.send(entry);
    }

    /// Snapshot the tun log ring buffer in chronological order (oldest
    /// first). Used by `/api/logs/tun/stream` to replay rows on
    /// connect, and by `GET /api/v1/logs/tun` for the dashboard.
    /// Empty Vec when `tun.recent: 0`.
    ///
    /// The rows are `Arc`s: the caller shares the very same
    /// allocation the ring buffer holds.
    pub fn recent_tun_log(&self) -> Vec<Arc<TunLogEntry>> {
        self.tun_log_recent.snapshot()
    }

    /// The best `n` per-(referer_host, host) rows by hit count, plus
    /// a summary of the rows in scope.
    ///
    /// `in_scope` decides which rows count — the caller owns the
    /// notion of scope (the selected site's domains), the counter only
    /// counts what it is handed. Used by the `/logs/referers`
    /// dashboard card.
    pub fn referer_stats_top_n(
        &self,
        n: usize,
        in_scope: impl Fn(&str) -> bool,
    ) -> (
        Vec<crate::referer_stats::RefererStatsRow>,
        crate::referer_stats::RefererStatsSummary,
    ) {
        self.referer_stats.top_n(n, in_scope)
    }

    /// Spawn the background referer-log writer task. Must be called
    /// **once**, from inside a tokio runtime context, after
    /// [`App::new`].
    ///
    /// Returns `true` if the task was spawned, `false` if any of:
    ///   - no tokio runtime is in scope (e.g. unit tests without
    ///     `#[tokio::test]`)
    ///   - `start_referer_writer` was already called once (idempotent
    ///     guard — second call is a no-op)
    ///   - the `App` was built without a referer writer
    pub fn start_referer_writer(&self) -> bool {
        let Some(writer) = self.referer_writer.as_ref() else {
            return false;
        };
        let state = self.referer_writer_state.clone();
        let mut guard = self.referer_writer_task.lock();
        if guard.is_some() {
            // Already started — second call is a silent no-op so a
            // careless caller doesn't double-spawn and leak a task.
            return false;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            log::warn!(
                "referer_log: writer task not spawned — no tokio runtime in scope. \
                 JSONL disk writes are disabled. Call App::start_referer_writer() \
                 from inside a runtime context (main.rs does this automatically)."
            );
            return false;
        };
        let writer_for_task = writer.clone();
        // The writer runs under a supervisor: a panic in the writer
        // task would otherwise stop the JSONL file from growing for
        // the rest of the process lifetime, with nothing on the
        // panel to say so. See `supervisor::supervise`.
        let join = handle.spawn(async move {
            crate::supervisor::supervise(
                state,
                "referer_log",
                SupervisorConfig::default(),
                move || writer_for_task.clone().run(),
            )
            .await
        });
        *guard = Some(join);
        true
    }

    /// Trigger a graceful shutdown of the referer log writer task and
    /// wait for it to exit, so the last rows are flushed before the
    /// process exits.
    ///
    /// Called from `main` after pingora's drain, next to
    /// [`App::shutdown_bot_writer`].
    pub async fn shutdown_referer_writer(&self) {
        let Some(writer) = self.referer_writer.as_ref() else {
            return;
        };
        // The supervisor must stop restarting *before* the writer is
        // told to stop: a panic that lands in between would otherwise
        // resurrect the writer after the shutdown began.
        self.referer_writer_state.begin_shutdown();
        let handle = self.referer_writer_task.lock().take();
        writer.shutdown();
        let Some(handle) = handle else {
            // Task was never spawned (`start_referer_writer` returned
            // false because there was no runtime). Nothing to wait
            // for; silent return.
            return;
        };
        match tokio::time::timeout(Self::writer_shutdown_timeout(), handle).await {
            Ok(Ok(())) => {
                // The supervisor saw the writer exit cleanly.
            }
            Ok(Err(join_err)) => {
                // The *supervisor* task panicked. The writer's own
                // panics are handled inside the supervisor and never
                // reach this branch.
                log::error!("referer_log: supervisor task panicked: {join_err}");
            }
            Err(_elapsed) => {
                // Wedged disk / stuck fsync. Log loudly but don't
                // block process exit.
                log::warn!(
                    "referer_log: writer shutdown deadline ({:?}) reached; \
                     disk may be wedged.",
                    Self::writer_shutdown_timeout()
                );
            }
        }
    }

    /// Snapshot the bot log ring buffer in chronological order
    /// (oldest first). Used by `/api/logs/bots/stream` (stage-2)
    /// to replay entries on connect. Empty Vec when the bot log
    /// is disabled or `bot.recent: 0`.
    ///
    /// The entries are shared (`Arc`), so the snapshot is a set of
    /// reference-count bumps, not copies (issue #335).
    pub fn recent_bot_log(&self) -> Vec<Arc<BotLogEntry>> {
        self.bot_log_recent.snapshot()
    }

    /// The best `n` per-(bot, host) rows by hit count, plus a summary
    /// of the whole table. Used by the `/logs/bots` dashboard card
    /// (stage-2). Cheap — a single `RwLock` acquisition and a walk
    /// over the row map; only the `n` rows that are rendered are
    /// materialised.
    pub fn bot_stats_top_n(
        &self,
        n: usize,
    ) -> (
        Vec<crate::bot_stats::BotStatsRow>,
        crate::bot_stats::BotStatsSummary,
    ) {
        self.bot_stats.top_n(n)
    }

    /// Latest traffic snapshot (cloned `Arc`). Cheap — no wait on
    /// the aggregator thread.
    pub fn traffic_snapshot(&self) -> Arc<crate::traffic::TrafficSnapshot> {
        self.traffic.snapshot()
    }

    /// Latest rate-limit snapshot (cloned `Arc`). Cheap — no wait on
    /// the publisher thread.
    pub fn ratelimit_snapshot(&self) -> Arc<crate::ratelimit::RateLimitSnapshot> {
        self.rate_limiter.snapshot()
    }

    // traffic fan-out is tested in `traffic::tests` via TrafficHub
    // directly — App just holds the Arc.

    /// Spawn the background bot-log writer task **and** the knownbots
    /// background workers. Must be called **once**, from inside a
    /// tokio runtime context, after [`App::new`].
    ///
    /// The return value answers one question: **was the writer task
    /// spawned by this call?** It is `true` the first time and `false`
    /// afterwards, and `false` when no tokio runtime is in scope (e.g.
    /// unit tests without `#[tokio::test]`).
    ///
    /// The knownbots workers are started whenever a runtime is in
    /// scope, *including* on a call that answers `false` — they are
    /// idempotent on their own, and a caller that started the writer
    /// task alone still needs them. `false` therefore means "the
    /// writer task was not spawned by this call", not "nothing
    /// happened".
    ///
    /// Production callers: see `main.rs`, which calls this inside
    /// `block_on_host` immediately after `App::new` returns.
    pub fn start_bot_writer(&self) -> bool {
        self.start_bot_writer_inner(true)
    }

    /// The body of both start methods.
    ///
    /// `start_verifier_workers` decides whether the knownbots workers
    /// go with the writer task. They are started *before* the
    /// idempotency guard returns, because they are idempotent on their
    /// own: a caller that already started the writer task alone still
    /// gets the workers.
    fn start_bot_writer_inner(&self, start_verifier_workers: bool) -> bool {
        let Some(writer) = self.bot_writer.as_ref() else {
            return false;
        };
        let mut guard = self.bot_writer_task.lock();
        let already_started = guard.is_some();
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            // No runtime in scope. `bot_writer` stays Some(...) so
            // the in-memory ring buffer / stats / SSE fan-out keep
            // working, but JSONL disk writes are disabled until
            // someone calls this again from inside a runtime.
            log::warn!(
                "bot_log: writer task not spawned — no tokio runtime in scope. \
                 JSONL disk writes are disabled. Call App::start_bot_writer() \
                 from inside a runtime context (main.rs does this automatically)."
            );
            return false;
        };
        if start_verifier_workers {
            // Start the knownbots RDNS / IP-refresh workers alongside
            // the JSONL writer. The published crate runs them on a
            // thread of their own, so they no longer need the host's
            // runtime — but they *do* reach the network, which is why
            // a unit test starts the writer alone.
            if let Some(verifier) = self.bot_verifier.as_ref() {
                let _ = verifier.start_background();
            }
        }
        if already_started {
            // Already started — second call is a silent no-op so
            // a careless caller doesn't double-spawn and leak a task.
            return false;
        }
        let writer_for_task = writer.clone();
        let state = self.bot_writer_state.clone();
        // The writer runs under a supervisor: a panic in the writer
        // task would otherwise stop the JSONL file from growing for
        // the rest of the process lifetime, with nothing on the
        // panel to say so. See `supervisor::supervise`.
        let join = handle.spawn(async move {
            crate::supervisor::supervise(state, "bot_log", SupervisorConfig::default(), move || {
                writer_for_task.clone().run()
            })
            .await
        });
        *guard = Some(join);
        true
    }

    /// Trigger a graceful shutdown of the bot log writer task and
    /// wait for it to exit.
    ///
    /// Sequence:
    ///   1. Tell the supervisor to stop restarting (a panic that
    ///      lands after this point must not resurrect the writer).
    ///   2. Take the `JoinHandle` out of `bot_writer_task` (a
    ///      second call is a no-op so re-entrancy is safe).
    ///   3. `writer.shutdown()` to fire the task's `select!`
    ///      shutdown arm.
    ///   4. `tokio::time::timeout(SHUTDOWN_TIMEOUT, handle).await`.
    ///   5. On timeout: log a warning identifying the wedged
    ///      state; do NOT block process exit. On normal exit:
    ///      silent.
    ///
    /// Called from `main` after pingora's drain so the JSONL file
    /// is flushed before the process exits.
    ///
    /// Gap #5/#6 fix (was previously a sleep-loop + unconditional
    /// warn that always blocked 5 s and mislabeled queue-overflow
    /// drops as "Unflushed entries").
    pub async fn shutdown_bot_writer(&self) {
        if let Some(verifier) = self.bot_verifier.as_ref() {
            verifier.shutdown();
        }
        let Some(writer) = self.bot_writer.as_ref() else {
            return;
        };
        // The supervisor must stop restarting *before* the writer is
        // told to stop: a panic that lands in between would otherwise
        // resurrect the writer after the shutdown began.
        self.bot_writer_state.begin_shutdown();
        let handle = self.bot_writer_task.lock().take();
        writer.shutdown();
        let Some(handle) = handle else {
            // Task was never spawned (`start_bot_writer` returned
            // false because there was no runtime). Nothing to wait
            // for; silent return.
            return;
        };
        match tokio::time::timeout(Self::writer_shutdown_timeout(), handle).await {
            Ok(Ok(())) => {
                // The supervisor saw the writer exit cleanly.
            }
            Ok(Err(join_err)) => {
                // The *supervisor* task panicked. The writer's own
                // panics are handled inside the supervisor and never
                // reach this branch.
                log::error!("bot_log: supervisor task panicked: {join_err}");
            }
            Err(_elapsed) => {
                // Wedged disk / stuck fsync. Log loudly but
                // don't block process exit. The task may still
                // finish later in the background.
                log::warn!(
                    "bot_log: writer shutdown deadline ({:?}) reached; \
                     disk may be wedged. Last-known queue length could not \
                     be observed (writer handle was awaited, not polled).",
                    Self::writer_shutdown_timeout()
                );
            }
        }
    }

    /// The health of the bot-log JSONL writer task.
    ///
    /// The panel uses it to tell "no crawler traffic today" apart from
    /// "the writer is dead" — the two look the same on every other
    /// view of the side channel.
    pub fn bot_writer_health(&self) -> WriterHealth {
        // The bot log is always on, so the writer object always
        // exists — the panel may still say "not running" when the
        // task was never spawned (no runtime in scope).
        let available = self.bot_writer.is_some();
        let dropped = self.bot_writer.as_ref().map_or(0, |w| w.dropped_total());
        Self::writer_health(available, dropped, &self.bot_writer_state)
    }

    /// Spawn the background access-log writer task. Must be called
    /// **once**, from inside a tokio runtime context, after
    /// [`App::new`].
    ///
    /// Returns `true` if the task was spawned, `false` if any of:
    ///   - no tokio runtime is in scope (e.g. unit tests without
    ///     `#[tokio::test]`)
    ///   - `start_access_writer` was already called once (idempotent
    ///     guard — second call is a no-op)
    ///   - the `App` was built without an access writer
    ///
    /// Without the task the ring buffer and the SSE stream keep
    /// working — only the JSONL file stops growing.
    pub fn start_access_writer(&self) -> bool {
        let Some(writer) = self.access_writer.as_ref() else {
            return false;
        };
        let state = self.access_writer_state.clone();
        let mut guard = self.access_writer_task.lock();
        if guard.is_some() {
            // Already started — second call is a silent no-op so a
            // careless caller doesn't double-spawn and leak a task.
            return false;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            log::warn!(
                "access_log: writer task not spawned — no tokio runtime in scope. \
                 JSONL disk writes are disabled. Call App::start_access_writer() \
                 from inside a runtime context (main.rs does this automatically)."
            );
            return false;
        };
        let writer_for_task = writer.clone();
        // The writer runs under a supervisor: a panic in the writer
        // task would otherwise stop the JSONL file from growing for
        // the rest of the process lifetime, with nothing on the
        // panel to say so. See `supervisor::supervise`.
        let join = handle.spawn(async move {
            crate::supervisor::supervise(
                state,
                "access_log",
                SupervisorConfig::default(),
                move || writer_for_task.clone().run(),
            )
            .await
        });
        *guard = Some(join);
        true
    }

    /// Trigger a graceful shutdown of the access-log writer task and
    /// wait for it to exit, so the last rows are flushed before the
    /// process exits.
    ///
    /// Called from `main` after pingora's drain, next to
    /// [`App::shutdown_bot_writer`] and
    /// [`App::shutdown_referer_writer`].
    pub async fn shutdown_access_writer(&self) {
        let Some(writer) = self.access_writer.as_ref() else {
            return;
        };
        // The supervisor must stop restarting *before* the writer is
        // told to stop: a panic that lands in between would otherwise
        // resurrect the writer after the shutdown began.
        self.access_writer_state.begin_shutdown();
        let handle = self.access_writer_task.lock().take();
        writer.shutdown();
        let Some(handle) = handle else {
            // Task was never spawned (`start_access_writer` returned
            // false because there was no runtime). Nothing to wait
            // for; silent return.
            return;
        };
        match tokio::time::timeout(Self::writer_shutdown_timeout(), handle).await {
            Ok(Ok(())) => {
                // The supervisor saw the writer exit cleanly.
            }
            Ok(Err(join_err)) => {
                // The *supervisor* task panicked. The writer's own
                // panics are handled inside the supervisor and never
                // reach this branch.
                log::error!("access_log: supervisor task panicked: {join_err}");
            }
            Err(_elapsed) => {
                // Wedged disk / stuck fsync. Log loudly but don't
                // block process exit.
                log::warn!(
                    "access_log: writer shutdown deadline ({:?}) reached; \
                     disk may be wedged.",
                    Self::writer_shutdown_timeout()
                );
            }
        }
    }

    /// The health of the access-log JSONL writer task.
    ///
    /// The panel uses it to tell "no traffic today" apart from "the
    /// writer is dead" — the two look the same on every other view of
    /// the side channel.
    pub fn access_writer_health(&self) -> WriterHealth {
        // The access log is always on, so the writer object always
        // exists — the panel may still say "not running" when the
        // task was never spawned (no runtime in scope).
        let available = self.access_writer.is_some();
        let dropped = self.access_writer.as_ref().map_or(0, |w| w.dropped_total());
        Self::writer_health(available, dropped, &self.access_writer_state)
    }

    /// Spawn the background log-retention cleanup worker. Must be
    /// called **once**, from inside a tokio runtime context, after
    /// [`App::new`].
    ///
    /// Returns `true` if the task was spawned, `false` if:
    ///   - no tokio runtime is in scope (e.g. unit tests without
    ///     `#[tokio::test]`)
    ///   - `start_log_retention_worker` was already called once
    ///     (idempotent guard — second call is a no-op)
    ///
    /// The worker is the gateway's own answer to "the log directories
    /// grow without bound": it deletes the per-day files that fell
    /// out of the retention window (issue #406). It is **not** the
    /// tun's business — `pangolin-tun` never runs it.
    pub fn start_log_retention_worker(&self) -> bool {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            log::warn!(
                "log_retention: cleanup worker not spawned — no tokio runtime in scope. \
                 The log directories are not cleaned until someone calls \
                 App::start_log_retention_worker() from inside a runtime context \
                 (main.rs does this automatically)."
            );
            return false;
        };
        let mut guard = self.log_retention_task.lock();
        if guard.is_some() {
            // Already started — second call is a silent no-op so a
            // careless caller doesn't double-spawn and leak a task.
            return false;
        }
        let system_config = Arc::clone(&self.system_config);
        let streams = self.log_streams();
        let signal = Arc::clone(&self.log_retention_signal);
        let shutdown = Arc::clone(&self.log_retention_shutdown);
        let join = handle.spawn(async move {
            crate::log_retention::run(system_config, streams, signal, shutdown).await;
        });
        *guard = Some(join);
        true
    }

    /// Wake the log-retention cleanup worker.
    ///
    /// The worker reads the retention from the in-memory
    /// configuration, so the write that published the new values is
    /// enough — but the worker is waiting on its interval, and it
    /// would only notice the new values after up to one interval.
    /// This is the poke that makes them apply at once (issue #406).
    pub fn signal_log_retention(&self) {
        self.log_retention_signal.notify_one();
    }

    /// Trigger a graceful shutdown of the log-retention cleanup worker
    /// and wait for it to exit.
    ///
    /// Called from `main` after pingora's drain, next to the three
    /// writer shutdowns. The worker holds no state that has to reach
    /// the disk, so the shutdown is a plain stop.
    pub async fn shutdown_log_retention_worker(&self) {
        // `notify_one` and not `notify_waiters`: the worker may be
        // in the middle of a pass when the shutdown arrives, and only
        // `notify_one` stores the permit for a waiter that is not
        // registered yet.
        self.log_retention_shutdown.notify_one();
        let Some(handle) = self.log_retention_task.lock().take() else {
            // The task was never spawned (no runtime in scope).
            return;
        };
        match tokio::time::timeout(Self::writer_shutdown_timeout(), handle).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::warn!("log_retention: the cleanup worker panicked: {e}"),
            Err(_elapsed) => log::warn!(
                "log_retention: the cleanup worker did not stop within {:?}",
                Self::writer_shutdown_timeout()
            ),
        }
    }

    /// The three log directories the cleanup worker sweeps.
    ///
    /// The directories live in the YAML configuration, so they are
    /// read once: only the retentions change at runtime (issue #406).
    pub fn log_streams(&self) -> crate::log_retention::Streams {
        crate::log_retention::Streams {
            access_dir: self.config.log.access_log_dir.clone(),
            bot_dir: self.config.log.bot.dir.clone(),
            referer_dir: self.config.log.referer.dir.clone(),
        }
    }

    /// The health of the referer-log JSONL writer task.
    ///
    /// The referer log is always on (issue #227), so `available` is
    /// `true` for every `App` built by [`App::new`].
    pub fn referer_writer_health(&self) -> WriterHealth {
        let available = self.referer_writer.is_some();
        let dropped = self
            .referer_writer
            .as_ref()
            .map_or(0, |w| w.dropped_total());
        Self::writer_health(available, dropped, &self.referer_writer_state)
    }

    /// The one place a writer's health is assembled.
    ///
    /// Both side channels answer the same questions with the same
    /// fields, so the projection lives here once: a field added to
    /// [`WriterHealth`] then reaches both panels.
    fn writer_health(available: bool, dropped: u64, state: &SupervisedTask) -> WriterHealth {
        WriterHealth {
            available,
            alive: state.is_alive(),
            restarts: state.restart_count(),
            window_restarts: state.window_restart_count(),
            failed: state.gave_up(),
            dropped,
        }
    }

    /// Max time [`App::shutdown_bot_writer`] waits for the writer
    /// task to exit. Short enough that a wedged disk doesn't hold
    /// up the process; long enough that a healthy writer can
    /// finish its drain_and_write + flush + fdatasync cycle.
    fn writer_shutdown_timeout() -> std::time::Duration {
        std::time::Duration::from_secs(5)
    }
}

/// Message sent over a tunnel WebSocket from proxy to a remote tun node.
///
/// As of issue #39, the tunnel carries raw HTTP/1.1 bytes inside
/// yamux streams, and HTTP/WS responses are matched by stream
/// (not by an rid). The data-plane control message of the old
/// msgpack protocol is gone; only the registration lifecycle
/// remains.
#[derive(Debug, Clone)]
pub struct TunnelMessage {
    /// Reserved for future per-stream control-plane messages.
    /// Currently unused — kept so external callers can still
    /// construct a placeholder value when interfacing with the
    /// admin UI, which expects a stable message type.
    pub _reserved: (),
}

/// TLS certificate manager — disk blob layout + ACME issuance metadata.
///
/// In v2 there is no global "autorenew on/off" toggle. Auto-issuance is
/// controlled per-domain via `domains.auto_issue`; the global operational
/// tuning (cert_dir, renew threshold, etc.) is set via `[acme]` in pangolin.yml.
///
/// The `CertManager` itself is responsible for resolving on-disk cert blobs
/// to a (cert_path, key_path) pair at TLS handshake time. ACME renewal/issuance
/// orchestration lives in the `ngx` crate's `acme` module (PR-2 work).
pub struct CertManager {
    pub cert_dir: PathBuf,
    pub email: Option<String>,
    pub acme_directory: String,
    pub renew_threshold_days: u32,
    pub renew_check_interval_hours: u32,
    /// Private key type: "ecdsa" or "rsa".
    pub key_type: String,
}

impl CertManager {
    /// Create a new CertManager.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cert_dir: PathBuf,
        email: Option<String>,
        acme_directory: String,
        renew_threshold_days: u32,
        renew_check_interval_hours: u32,
        key_type: String,
    ) -> Self {
        Self {
            cert_dir,
            email,
            acme_directory,
            renew_threshold_days,
            renew_check_interval_hours,
            key_type,
        }
    }

    /// Resolve cert and key file paths for the given host.
    ///
    /// Search order for autocert blob layout:
    ///   1. `cert_dir/{host}` (ECDSA blob)
    ///   2. `cert_dir/{host}+rsa` (RSA blob)
    ///
    /// There is no `cert_dir/default` fallback — each host must have its own
    /// blob on disk; otherwise the SNI handshake for that host fails.
    /// Returns `(blob_path, blob_path)` — the blob is a combined key+cert file.
    pub fn resolve_cert(&self, host: &str) -> crate::Result<(String, String)> {
        // Try ECDSA blob first
        let ecdsa_blob = self.cert_dir.join(host);
        if ecdsa_blob.exists() {
            return Ok((
                ecdsa_blob.to_string_lossy().into_owned(),
                ecdsa_blob.to_string_lossy().into_owned(),
            ));
        }
        // Try RSA blob
        let rsa_blob = self.cert_dir.join(format!("{}+rsa", host));
        if rsa_blob.exists() {
            return Ok((
                rsa_blob.to_string_lossy().into_owned(),
                rsa_blob.to_string_lossy().into_owned(),
            ));
        }
        Err(crate::PangolinError::Config(format!(
            "no certificate found for host {} (searched {}/ and {}/+rsa); \
             upload a cert or enable auto_issue on the domain",
            host,
            self.cert_dir.display(),
            self.cert_dir.display()
        )))
    }

    /// Issue or retrieve an existing cert for the given domain.
    /// Returns `(cert_path, key_path)`.
    pub fn get_or_issue_cert(&self, domain: &str) -> crate::Result<(PathBuf, PathBuf)> {
        let (cert_path, key_path) = self.resolve_cert(domain)?;
        log::info!(
            "using certificate for {}: cert={}, key={}",
            domain,
            cert_path,
            key_path
        );
        Ok((PathBuf::from(cert_path), PathBuf::from(key_path)))
    }
}

impl Default for CertManager {
    fn default() -> Self {
        Self {
            cert_dir: PathBuf::from("./certs"),
            email: None,
            acme_directory: "https://acme-v02.api.letsencrypt.org/directory".into(),
            renew_threshold_days: 14,
            renew_check_interval_hours: 6,
            key_type: "ecdsa".into(),
        }
    }
}

#[cfg(test)]
mod tests;
