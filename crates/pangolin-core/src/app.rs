//! Application state — shared between gateway (ngx) and admin UI.
//!
//! Both `ngx` (the gateway binary) and `admin` (the UI library) use the same
//! `App` type from this shared crate.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pangolin_tun::{TransportKind, TunnelTransport};
use rusqlite::Connection;
use tokio::sync::{Mutex, RwLock, broadcast};
use tokio::task::JoinHandle;

use crate::bot::{BotIdentity, verify_bot};
use crate::bot_log::{BotLogBuffer, BotLogEntry, BotLogWriter};
use crate::bot_stats::BotStats;
use crate::cache::CacheAdmin;
use crate::cidr::CidrSet;
use crate::dashboard::DashboardStatus;
use crate::index::TunnelClassification;
use crate::provider::{GlobalProviderConfig, GuardRejectionCounter, ProviderKey};
use crate::ratelimit::RateLimiter;
use crate::referer::RefererHit;
use crate::referer_log::{RefererLogBuffer, RefererLogEntry, RefererLogWriter};
use crate::referer_stats::RefererStats;
use crate::reputation::build_library;
use crate::supervisor::{SupervisedTask, SupervisorConfig, WriterHealth};
use crate::traffic::TrafficHub;
use crate::tun_log::{TunLogBuffer, TunLogEntry};
use crate::tunnel_session::SessionRegistry;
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
    /// reload publishes a **new** revision with a single write, so
    /// the routing table and the tunnel classification are never
    /// visible in different states: a reader that holds a revision
    /// sees a self-consistent one (issue #212).
    ///
    /// The lock is a **sync** `parking_lot::RwLock` because the ALPN
    /// callback runs in a sync C context inside the handshake and
    /// cannot await. The inner `Arc` lets a reader clone the revision
    /// and release the lock immediately, so a request future never
    /// holds a lock guard across an `.await`.
    pub indexes: Arc<parking_lot::RwLock<Arc<Indexes>>>,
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
    /// the request path clones the handle and releases the lock
    /// immediately, so a request future never holds a lock guard
    /// across an `.await` and never deep-copies the configuration
    /// (issue #253).
    ///
    /// The lock is a **sync** `parking_lot::RwLock`: the hot path
    /// must not await to read a value that is replaced wholesale.
    pub system_config: Arc<parking_lot::RwLock<Arc<SystemConfig>>>,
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
    pub access_log_tx: broadcast::Sender<Arc<AccessLogEntry>>,
    /// Bounded ring buffer of recent access log entries (issue #73).
    /// Late-joining SSE subscribers get a snapshot of this buffer
    /// replayed as the first N `data:` frames before any live
    /// broadcasts. Sized by `config.log.access_log_recent`
    /// (default 100).
    pub access_log_recent: Arc<AccessLogBuffer>,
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
    pub bot_log_tx: broadcast::Sender<BotLogEntry>,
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
    /// The handle is behind a **sync** lock because the operator can
    /// change the provider credentials from the admin dashboard, and a
    /// new credential needs a new library instance: the key is baked
    /// into the instance when it is built, so it cannot be changed in
    /// place. [`App::rebuild_badbots`] swaps the instance after the
    /// dashboard write.
    ///
    /// The lock is only taken on the throttle path, never on a request
    /// that passed the rate limiter.
    pub badbots: Arc<parking_lot::RwLock<Option<Arc<badbots::BadBots>>>>,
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
    pub referer_log_tx: broadcast::Sender<RefererLogEntry>,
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
    pub tun_log_tx: broadcast::Sender<Arc<TunLogEntry>>,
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
    /// fetched from each of the provider's range URLs. The set is
    /// swapped atomically by the fetch service
    /// (`ngx::provider_ip`), so the request path never takes a
    /// database lock to answer the origin guard.
    pub provider_ranges: Arc<parking_lot::RwLock<HashMap<ProviderKey, Arc<CidrSet>>>>,
    /// The origin-guard rejection counters (issue #122).
    ///
    /// Guard rejections are answered inside the request filter and
    /// never reach the access log, so this counter is the only place
    /// the operator sees them.
    pub guard_rejections: Arc<GuardRejectionCounter>,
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
        let system_config = Arc::new(parking_lot::RwLock::new(Arc::new(system_config)));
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

        // Access log live channel (issue #73). tokio::sync::broadcast
        // already deduplicates per-subscriber but we still need to
        // set a real capacity here so the channel has somewhere to
        // queue messages — the `Sender::new(0)` form returns the
        // unit value and panics if `recv()` is ever called. We use
        // `max(1, …)` so a misconfigured `access_log_capacity: 0`
        // doesn't crash the binary at startup.
        let access_log_capacity = config.log.access_log_capacity.max(1);
        let access_log_recent_capacity = config.log.access_log_recent;
        let (access_log_tx, _initial_rx) = broadcast::channel(access_log_capacity);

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
        let (bot_log_tx, _initial_bot_rx) = broadcast::channel(bot_cfg.capacity.max(1));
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
        let (referer_log_tx, _initial_referer_rx) = broadcast::channel(referer_cfg.capacity.max(1));
        let referer_log_recent = Arc::new(RefererLogBuffer::new(referer_cfg.recent));
        let referer_stats = RefererStats::new();
        let referer_writer = Some(RefererLogWriter::new(referer_cfg.dir.clone()));
        let referer_writer_state = SupervisedTask::new();

        // Tun log side-channel (issue #293). Memory only — there is no
        // writer and no directory: the rows live in the ring buffer
        // and on the channel, and they are gone on restart.
        //
        // `max(1)` for the same reason the access log uses it: a
        // `capacity: 0` would make `broadcast::channel` panic at
        // startup, and a typo in the configuration must not take the
        // gateway down.
        let tun_cfg = &config.log.tun;
        let (tun_log_tx, _initial_tun_rx) = broadcast::channel(tun_cfg.capacity.max(1));
        let tun_log_recent = Arc::new(TunLogBuffer::new(tun_cfg.recent));

        let traffic_enabled = config.log.traffic.enabled;
        Ok(Self {
            db: Arc::new(Mutex::new(conn)),
            indexes: Arc::new(parking_lot::RwLock::new(Arc::new(indexes))),
            ws_path: config.tunnel.ws_path.clone(),
            dns_index: Arc::new(RwLock::new(dns_index)),
            system_config,
            config,
            dashboard_status: Arc::new(parking_lot::RwLock::new(DashboardStatus::default())),
            tun_sessions: Arc::new(crate::SessionRegistry::new()),
            tun_last_seen: Arc::new(RwLock::new(std::collections::HashMap::new())),
            cert_manager,
            events: Arc::new(EventBuffer::new()),
            dns_change_notify: Arc::new(tokio::sync::Notify::new()),
            cert_retrier: RwLock::new(None),
            cache_admin: parking_lot::RwLock::new(None),
            access_log_tx,
            access_log_recent: Arc::new(AccessLogBuffer::new(access_log_recent_capacity)),
            bot_log_tx,
            bot_log_recent,
            bot_stats,
            bot_writer,
            bot_verifier,
            badbots: Arc::new(parking_lot::RwLock::new(badbots)),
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
            provider_ranges: Arc::new(parking_lot::RwLock::new(HashMap::new())),
            guard_rejections: Arc::new(GuardRejectionCounter::new()),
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

    /// Rebuild the IP reputation library from the operator's settings
    /// (issue #141).
    ///
    /// Called after the dashboard wrote new settings. A provider key is
    /// baked into the library instance when it is built, so a new key
    /// needs a new instance — there is no way to change one in place.
    ///
    /// The old instance is replaced atomically: the request path reads
    /// the handle under a read lock, so a request that is in flight
    /// keeps the instance it started with.
    pub async fn rebuild_badbots(&self) {
        // The query runs on the blocking pool: a worker thread that
        // runs it is a worker thread that is not proxying requests
        // (issue #254).
        let library = self.with_db_or(build_badbots).await;
        *self.badbots.write() = library;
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
        // database read fails. Cloned before the DB lock is taken so
        // the two locks are never held at the same time.
        let previous_system_config = self.system_config.read().clone();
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
        // Publish the new routing revision. One write, one revision:
        // the routing table and the tunnel classification the ALPN
        // callback reads are never visible in different states
        // (issue #212).
        //
        // The outgoing revision is moved out of the lock before it is
        // dropped: freeing it tears down five hash maps and their
        // `Arc` reference counts, and doing that under the write lock
        // would park every reader (each request and each handshake)
        // for the whole teardown.
        let previous = {
            let mut slot = self.indexes.write();
            std::mem::replace(&mut *slot, Arc::new(indexes))
        };
        drop(previous);
        *self.dns_index.write().await = dns_index;
        // fix-client-ip: publish the singleton. It was read above
        // (before the index build) so the effective provider of every
        // site could be resolved against it.
        *self.system_config.write() = Arc::new(system_config);
        *self.badbots.write() = badbots;
        // Wake the AcmeState loop (if any) so it re-reads dns_providers.
        self.dns_change_notify.notify_one();
    }

    /// The tunnel classification of the currently published routing
    /// revision: the domains whose owning site has a `tun_name:`
    /// backend prefix, and the tunnel node that serves each of them.
    ///
    /// Both views are returned by handle — the caller gets the very
    /// allocations the revision holds, so the TLS ALPN callback can
    /// release the index lock before it looks at them. They come from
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
    /// handshake and cannot await.
    pub fn tunnel_classification(&self) -> TunnelClassification {
        let indexes = self.indexes.read();
        TunnelClassification {
            domains: indexes.tunnel_domains.clone(),
            hosts: indexes.tunnel_hosts.clone(),
        }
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
    pub fn push_access_log_verified(&self, entry: Arc<AccessLogEntry>, bot: Option<BotIdentity>) {
        // 1) ring buffer (sync, fast path). Even if the broadcast
        //    later drops the entry, the ring buffer always keeps
        //    the most-recent N entries for late-join replay.
        self.access_log_recent.push(entry.clone());

        // 2) live broadcast. Errors are *expected* (zero subscribers)
        //    so we discard the Result. A Lagged subscriber is the
        //    SSE endpoint's responsibility to surface.
        let _ = self.access_log_tx.send(entry.clone());

        // 3) Bot side-channel. The writer is always present (the bot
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
    /// returns early in five places, so a referer branch placed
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

        self.referer_log_recent.push(referer_entry.clone());
        self.referer_stats.record(&referer_entry);
        writer.enqueue(referer_entry.clone());
        let _ = self.referer_log_tx.send(referer_entry);
    }

    /// Snapshot the referer log ring buffer in chronological order
    /// (oldest first). Used by `/api/logs/referers/stream` to replay
    /// entries on connect. Empty Vec when `referer.recent: 0`.
    pub fn recent_referer_log(&self) -> Vec<RefererLogEntry> {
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
    /// gateway whose operator has no page open.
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
    pub fn recent_bot_log(&self) -> Vec<BotLogEntry> {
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

    /// Spawn the background bot-log writer task **alone** — the
    /// knownbots background workers are *not* started.
    ///
    /// The knownbots workers refresh the published IP lists over the
    /// network, and the published crate runs them on a thread of their
    /// own: a worker started by a unit test keeps downloading the
    /// vendor lists long after the test returned and competes with the
    /// rest of the suite for the CPU. The unit tests therefore start
    /// the writer alone; production calls [`App::start_bot_writer`],
    /// which starts both.
    #[cfg(test)]
    fn start_bot_log_writer(&self) -> bool {
        self.start_bot_writer_inner(false)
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
    /// finish its drain_and_write + sync_all cycle.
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
mod tests {
    use super::*;
    use crate::config::LogConfig;
    use crate::types::{DnsProvider, DnsProviderKind, Domain};
    use chrono::Utc;
    use std::fs;

    /// A transport that carries no bytes — the test only needs its
    /// `kind`.
    struct FakeTransport(TransportKind);

    #[async_trait::async_trait]
    impl TunnelTransport for FakeTransport {
        async fn open_stream(&self) -> pangolin_tun::Result<pangolin_tun::TunnelStream> {
            Err(pangolin_tun::Error::Invalid(
                "the fake transport opens no stream".into(),
            ))
        }
        async fn accept_stream(&self) -> Option<pangolin_tun::Result<pangolin_tun::TunnelStream>> {
            None
        }
        fn kind(&self) -> TransportKind {
            self.0
        }
    }

    /// The transport of a live tunnel session is recorded next to the
    /// session — and dropped with it.
    ///
    /// The TLS ALPN callback reads the kind to decide whether the
    /// tunnel's sites may negotiate h2 (issue #210), so the record has
    /// to live exactly as long as the session. It is written where the
    /// session is registered, not at the two call sites, so neither
    /// transport can be forgotten.
    ///
    /// A second session for the same name is **not** rejected any more
    /// (issue #291, R2): it becomes a Standby, and the Active
    /// session's transport is the one the ALPN callback reads.
    #[tokio::test]
    async fn register_tun_records_the_transport_and_the_removal_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();

        let quic = crate::TunSession::new(
            "office",
            TransportKind::Quic,
            "127.0.0.1:4000".parse().unwrap(),
            None,
            None,
        )
        .with_transport(Arc::new(FakeTransport(TransportKind::Quic)));
        let first = app.register_tun_session(quic, Some(Box::new(|| {})));
        assert!(first.is_active);
        assert_eq!(
            app.tun_kind("office"),
            Some(TransportKind::Quic),
            "the transport of a live session must be readable"
        );

        // A second session for the same name is a Standby — it must not
        // overwrite the recorded transport.
        let tcp = crate::TunSession::new(
            "office",
            TransportKind::Tcp,
            "127.0.0.1:4001".parse().unwrap(),
            None,
            None,
        )
        .with_transport(Arc::new(FakeTransport(TransportKind::Tcp)));
        let second = app.register_tun_session(tcp, Some(Box::new(|| {})));
        assert!(!second.is_active);
        assert_eq!(app.tun_kind("office"), Some(TransportKind::Quic));

        // Removing a session that is not registered leaves the record
        // alone.
        assert!(app.remove_tun_session(second.id + 100).is_none());
        assert_eq!(app.tun_kind("office"), Some(TransportKind::Quic));

        // The session that ends takes its transport with it — unless a
        // standby took over.
        let removal = app
            .remove_tun_session(first.id)
            .expect("the session is removed");
        assert_eq!(
            removal.promoted.as_ref().map(|session| session.id),
            Some(second.id)
        );
        assert_eq!(app.tun_kind("office"), Some(TransportKind::Tcp));

        // The last session ends: the tun is offline, has no transport,
        // and the ALPN callback answers h1.
        let removal = app
            .remove_tun_session(second.id)
            .expect("the session is removed");
        assert!(removal.node_offline);
        assert_eq!(app.tun_kind("office"), None);
    }

    #[test]
    fn resolve_cert_prefers_ecdsa_over_rsa() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(p.join("example.com"), "ecdsa-blob").unwrap();
        fs::write(p.join("example.com+rsa"), "rsa-blob").unwrap();
        let cm = CertManager {
            cert_dir: p.to_path_buf(),
            ..CertManager::default()
        };
        let (cert, key) = cm.resolve_cert("example.com").unwrap();
        assert!(cert.ends_with("example.com"));
        assert_eq!(cert, key);
    }

    #[test]
    fn resolve_cert_falls_back_to_rsa() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(p.join("example.com+rsa"), "rsa-blob").unwrap();
        let cm = CertManager {
            cert_dir: p.to_path_buf(),
            ..CertManager::default()
        };
        let (cert, _) = cm.resolve_cert("example.com").unwrap();
        assert!(cert.ends_with("example.com+rsa"));
    }

    #[test]
    fn resolve_cert_fails_without_default_fallback() {
        // v2: no `default` blob fallback. A missing host must error out.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(p.join("default"), "should-not-be-used").unwrap();
        let cm = CertManager {
            cert_dir: p.to_path_buf(),
            ..CertManager::default()
        };
        assert!(cm.resolve_cert("nope.example.com").is_err());
    }

    // ---- DnsIndex / plan_issuance tests ----

    fn make_provider(name: &str, kind: DnsProviderKind) -> DnsProvider {
        DnsProvider {
            name: name.into(),
            kind,
            enabled: true,
            config: "{}".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn make_domain(d: &str, auto: bool, dns: Option<&str>) -> Domain {
        Domain {
            domain: d.into(),
            site_name: "app".into(),
            enabled: true,
            auto_issue: auto,
            dns_provider: dns.map(String::from),
            challenge_kind: None,
            created_at: Utc::now(),
        }
    }

    /// Issue #55: build a domain with a specific `challenge_kind` for
    /// the new plan_issuance tests. The plain `make_domain` helper
    /// leaves the field at `None` (auto); this one sets it explicitly.
    fn make_domain_with_kind(
        d: &str,
        auto: bool,
        dns: Option<&str>,
        kind: Option<ChallengeKind>,
    ) -> Domain {
        Domain {
            domain: d.into(),
            site_name: "app".into(),
            enabled: true,
            auto_issue: auto,
            dns_provider: dns.map(String::from),
            challenge_kind: kind,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn dns_index_lookup_fqdn_first() {
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        assert_eq!(idx.lookup_dns("example.com").as_deref(), Some("cf"));
    }

    #[test]
    fn dns_index_lookup_falls_back_to_base() {
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        // foo.example.com → no FQDN hit → strip to example.com → hit.
        assert_eq!(idx.lookup_dns("foo.example.com").as_deref(), Some("cf"));
    }

    #[test]
    fn dns_index_lookup_wildcard_via_base() {
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        // No row keyed at `*.example.com` — but the base lookup hits.
        assert_eq!(idx.lookup_dns("*.example.com").as_deref(), Some("cf"));
    }

    #[test]
    fn dns_index_lookup_wildcard_exact_wins() {
        let providers = vec![
            make_provider("cf", DnsProviderKind::Cloudflare),
            make_provider("ali", DnsProviderKind::Aliyun),
        ];
        let domains = vec![
            make_domain("example.com", true, Some("cf")),
            make_domain("*.example.com", true, Some("ali")),
        ];
        let idx = DnsIndex::build(&providers, &domains);
        assert_eq!(idx.lookup_dns("*.example.com").as_deref(), Some("ali"));
    }

    #[test]
    fn dns_index_lookup_misses_for_unrelated() {
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        assert!(idx.lookup_dns("foo.bar.com").is_none());
    }

    #[test]
    fn plan_noop_when_auto_issue_false() {
        let idx = DnsIndex::default();
        let d = make_domain("example.com", false, None);
        let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
        assert!(plan.challenges.is_empty());
        assert!(plan.dns_provider_name.is_none());
    }

    #[test]
    fn plan_base_uses_http01_when_no_dns_association() {
        let idx = DnsIndex::default();
        let d = make_domain("example.com", true, None);
        let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
        assert_eq!(
            plan.challenges,
            vec![("example.com".into(), ChallengeType::Http01)]
        );
    }

    #[test]
    fn plan_base_uses_dns01_when_associated() {
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        let d = make_domain("foo.example.com", true, None); // lookup will fall back to base
        let plan = plan_issuance(&["foo.example.com".into()], &d, &idx).unwrap();
        assert_eq!(
            plan.challenges,
            vec![("foo.example.com".into(), ChallengeType::Dns01)]
        );
        assert_eq!(plan.dns_provider_name.as_deref(), Some("cf"));
    }

    #[test]
    fn plan_wildcard_must_have_dns() {
        let idx = DnsIndex::default();
        let d = make_domain("*.example.com", true, None);
        let err = plan_issuance(&["*.example.com".into()], &d, &idx).unwrap_err();
        assert!(err.to_string().contains("wildcard"), "{err}");
    }

    #[test]
    fn plan_mixed_san_list_per_identifier() {
        // Wildcard cert: SAN list is ["example.com", "*.example.com"].
        // example.com is associated with CF → DNS-01; *.example.com falls
        // back to the same base → DNS-01.
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        let d = make_domain("*.example.com", true, None);
        let plan =
            plan_issuance(&["example.com".into(), "*.example.com".into()], &d, &idx).unwrap();
        assert_eq!(plan.challenges.len(), 2);
        assert!(
            plan.challenges
                .iter()
                .all(|(_, c)| *c == ChallengeType::Dns01)
        );
    }

    #[test]
    fn plan_mixed_dns_and_no_dns_per_identifier() {
        // SAN: ["foo.example.com", "bar.example.com"]. Only foo has DNS.
        //
        // After the wildcard-base fix, the planner uses an
        // "all-or-nothing" policy for Dns01: if ANY SAN in the
        // order has a DNS provider attached, the WHOLE order is
        // routed through that provider. This avoids the
        // wildcard+base mismatch (where the wildcard forces Dns01
        // and the bare base falls back to Http01, leaving the
        // base unable to find a matching http-01 challenge in
        // the authorization). For per-SAN choice we'd need to
        // either pick a single challenge type per order or
        // implement per-SAN challenge switching; both add
        // complexity for a marginal case.
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("foo.example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        let d = make_domain("foo.example.com", true, Some("cf"));
        let plan = plan_issuance(
            &["foo.example.com".into(), "bar.example.com".into()],
            &d,
            &idx,
        )
        .unwrap();
        assert_eq!(
            plan.challenges,
            vec![
                ("foo.example.com".into(), ChallengeType::Dns01),
                ("bar.example.com".into(), ChallengeType::Dns01),
            ]
        );
    }

    #[test]
    fn plan_unknown_provider_errors() {
        // domain.dns_provider points to a name that no longer exists.
        let providers: Vec<DnsProvider> = vec![];
        let domains = vec![make_domain("example.com", true, Some("ghost"))];
        let idx = DnsIndex::build(&providers, &domains);
        let d = make_domain("example.com", true, Some("ghost"));
        let err = plan_issuance(&["example.com".into()], &d, &idx).unwrap_err();
        assert!(err.to_string().contains("unknown"), "{err}");
    }

    // ---- Issue #55: per-domain challenge_kind tests ----
    //
    // The pre-#55 behaviour was implicit (DNS-01 for any domain with a
    // DNS provider, HTTP-01 otherwise, dns-persist-01 for wildcards).
    // Post-#55 the domain row carries an explicit
    // `challenge_kind: Option<ChallengeKind>` that the planner honours
    // — the spec requires six scenarios below and a clear error
    // message containing "RFC 8555 §8.3" for the wildcard × http-01
    // case. These tests pin the behaviour so a future refactor
    // cannot silently change it.

    #[test]
    fn plan_explicit_http01_non_wildcard() {
        // Non-wildcard, no DNS provider, explicit http-01 — ok.
        let idx = DnsIndex::default();
        let d = make_domain_with_kind("example.com", true, None, Some(ChallengeKind::Http01));
        let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
        assert_eq!(plan.effective_kind, ChallengeKind::Http01);
        assert_eq!(
            plan.challenges,
            vec![("example.com".into(), ChallengeType::Http01)]
        );
        assert!(plan.dns_provider_name.is_none());
    }

    #[test]
    fn plan_explicit_dns01_with_provider() {
        // FQDN with linked DNS provider, explicit dns-01 — must use dns-01.
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        let d = make_domain_with_kind("example.com", true, Some("cf"), Some(ChallengeKind::Dns01));
        let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
        assert_eq!(plan.effective_kind, ChallengeKind::Dns01);
        assert_eq!(
            plan.challenges,
            vec![("example.com".into(), ChallengeType::Dns01)]
        );
        assert_eq!(plan.dns_provider_name.as_deref(), Some("cf"));
    }

    #[test]
    fn plan_explicit_dns_persist01_with_provider() {
        // FQDN with linked DNS provider, explicit dns-persist-01 — must
        // use dns-persist-01 (the plan's effective_kind is the source
        // of truth; the per-SAN ChallengeType stays Dns01 for
        // backwards-compat with the legacy match arms in ngx::acme).
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        let d = make_domain_with_kind(
            "example.com",
            true,
            Some("cf"),
            Some(ChallengeKind::DnsPersist01),
        );
        let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
        assert_eq!(plan.effective_kind, ChallengeKind::DnsPersist01);
        assert_eq!(plan.dns_provider_name.as_deref(), Some("cf"));
    }

    #[test]
    fn plan_explicit_http01_with_wildcard_rejected() {
        // Wildcard + explicit http-01 must be rejected with an error
        // message containing "RFC 8555 §8.3" (issue #55 verification
        // item + RFC 8555 §8.3 itself).
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        let d = make_domain_with_kind(
            "*.example.com",
            true,
            Some("cf"),
            Some(ChallengeKind::Http01),
        );
        let err = plan_issuance(&["*.example.com".into()], &d, &idx).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("RFC 8555 §8.3"),
            "error must contain the RFC reference, got: {msg}"
        );
    }

    #[test]
    fn plan_null_with_dns_provider_resolves_to_dns01() {
        // NULL challenge_kind + DNS provider linked — auto default is
        // dns-01 (NOT dns-persist-01, NOT http-01).
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        let d = make_domain_with_kind("example.com", true, Some("cf"), None);
        let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
        assert_eq!(plan.effective_kind, ChallengeKind::Dns01);
        assert_eq!(
            plan.challenges,
            vec![("example.com".into(), ChallengeType::Dns01)]
        );
    }

    #[test]
    fn plan_null_no_dns_provider_resolves_to_http01() {
        // NULL challenge_kind + no DNS provider — auto default is http-01.
        let idx = DnsIndex::default();
        let d = make_domain_with_kind("example.com", true, None, None);
        let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
        assert_eq!(plan.effective_kind, ChallengeKind::Http01);
        assert_eq!(
            plan.challenges,
            vec![("example.com".into(), ChallengeType::Http01)]
        );
    }

    #[test]
    fn plan_dns01_without_provider_errors_scenario_c() {
        // DNS-01 explicitly chosen but no DNS provider linked — must
        // error with a "scenario C" message telling the operator
        // exactly what to do (the error mentions /dns admin page so
        // they can fix it without reading the docs).
        let idx = DnsIndex::default();
        let d = make_domain_with_kind("example.com", true, None, Some(ChallengeKind::Dns01));
        let err = plan_issuance(&["example.com".into()], &d, &idx).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("DNS provider"), "got: {msg}");
        assert!(
            msg.contains("/dns"),
            "expected remediation hint, got: {msg}"
        );
    }

    #[test]
    fn plan_dns_persist01_without_provider_errors_scenario_c() {
        // Same as above for dns-persist-01.
        let idx = DnsIndex::default();
        let d = make_domain_with_kind("example.com", true, None, Some(ChallengeKind::DnsPersist01));
        let err = plan_issuance(&["example.com".into()], &d, &idx).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("DNS provider"), "got: {msg}");
    }

    #[test]
    fn plan_explicit_choice_overrides_dns_provider_link() {
        // FQDN with linked DNS provider but explicit http-01 — the
        // user's choice wins. No DNS provider is needed for the
        // order (http-01 is the only challenge).
        let providers = vec![make_provider("cf", DnsProviderKind::Cloudflare)];
        let domains = vec![make_domain("example.com", true, Some("cf"))];
        let idx = DnsIndex::build(&providers, &domains);
        let d = make_domain_with_kind("example.com", true, Some("cf"), Some(ChallengeKind::Http01));
        let plan = plan_issuance(&["example.com".into()], &d, &idx).unwrap();
        assert_eq!(plan.effective_kind, ChallengeKind::Http01);
        assert!(plan.dns_provider_name.is_none());
    }

    #[test]
    fn plan_challenge_kind_roundtrip_string() {
        // The on-disk form (lower-case, kebab-case) round-trips
        // through the public API. This pins the wire format so a
        // typo in `as_str` would break Pebble / admin tests.
        for k in ChallengeKind::ALL {
            let s = k.as_str();
            let parsed: ChallengeKind = s.parse().unwrap();
            assert_eq!(parsed, k, "roundtrip failed for {s}");
        }
    }

    // ---- Access log / issue #73 tests ----

    /// Build a `Config` with the access-log knobs overridden. Other
    /// fields fall through to `Config::default()`. We never call
    /// `App::new` here so the test doesn't need a SQLite DB or a
    /// cert dir.
    fn make_log_config(recent: usize, capacity: usize) -> Config {
        Config {
            log: LogConfig {
                level: "info".into(),
                file: String::new(),
                access_log_recent: recent,
                access_log_capacity: capacity,
                // The bot log is always on (issue #117) — the
                // defaults are the operator-visible knobs.
                bot: crate::BotLogConfig::default(),
                referer: crate::RefererLogConfig::default(),
                tun: crate::TunLogConfig::default(),
                traffic: crate::TrafficConfig::default(),
            },
            ..Config::default()
        }
    }

    /// Build an AccessLogEntry with the fields set so equality
    /// assertions can check them later. Uses `Utc::now()` for the
    /// timestamp; equality on the `path` is enough to disambiguate.
    fn make_entry(method: &str, path: &str, status: u16) -> AccessLogEntry {
        AccessLogEntry {
            timestamp: Utc::now(),
            method: method.into(),
            path: path.into(),
            host: "example.com".into(),
            status,
            duration_ms: 7,
            backend: "direct:127.0.0.1:8080".into(),
            client_ip: "10.0.0.1".into(),
            user_agent: None,
            referer: None,
            cache_hit: None,
        }
    }

    /// Stage-1 helper: build an entry with a known bot User-Agent
    /// and a Googlebot-range client IP (`66.249.66.1`). Tests that
    /// expect a verified hit must also call [`seed_googlebot_cidr`].
    fn make_bot_entry(ua: &str, path: &str) -> AccessLogEntry {
        AccessLogEntry {
            timestamp: Utc::now(),
            method: "GET".into(),
            path: path.into(),
            host: "example.com".into(),
            status: 200,
            duration_ms: 12,
            backend: "direct:127.0.0.1:8080".into(),
            client_ip: "66.249.66.1".into(),
            user_agent: Some(ua.into()),
            referer: None,
            cache_hit: None,
        }
    }

    /// Seed the App's knownbots verifier with a Googlebot CIDR so
    /// `make_bot_entry` traffic verifies without a network refresh.
    fn seed_googlebot_cidr(app: &App) {
        let v = app.bot_verifier.as_ref().expect("bot verifier enabled");
        v.seed_prefix("googlebot", "66.249.64.0/19")
            .expect("seed googlebot cidr");
    }

    /// The system configuration is published as an `Arc` **snapshot**
    /// (issue #253).
    ///
    /// The request path clones the handle, not the configuration: two
    /// readers share one allocation, so a request never deep-copies
    /// the whole configuration.
    #[tokio::test]
    async fn the_system_config_is_published_as_a_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

        let first = app.system_config.read().clone();
        let second = app.system_config.read().clone();
        assert!(
            Arc::ptr_eq(&first, &second),
            "two readers must share the published snapshot, not two copies"
        );
        assert_eq!(
            first.pgl_headers_enabled, second.pgl_headers_enabled,
            "the snapshot carries the configuration"
        );
    }

    /// The database query runs **off** the async worker thread
    /// (issue #253).
    ///
    /// The connection is a synchronous SQLite connection, so a query
    /// on a worker thread is a worker thread that is not proxying
    /// requests.
    #[tokio::test]
    async fn with_db_runs_the_query_off_the_worker_thread() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

        let worker = std::thread::current().id();
        let query_thread = app
            .with_db(|_| std::thread::current().id())
            .await
            .expect("the query ran");
        assert_ne!(
            query_thread, worker,
            "the query must not run on the async worker thread"
        );

        // The query really saw the database.
        let sites = app
            .with_db(|db| crate::db::list_sites(db).unwrap_or_default())
            .await
            .expect("the query ran");
        assert!(sites.is_empty(), "a fresh database has no sites");
    }

    /// The two wrappers the routes use run their query off the worker
    /// thread too (issue #254).
    ///
    /// `with_db_or` answers a read whose failure the caller never
    /// sees, `with_db_res` answers a write whose failure the caller
    /// has to see. Both move the query onto the blocking pool — a
    /// query that ran on a worker would still borrow a worker thread
    /// from the pool that proxies requests.
    #[tokio::test]
    async fn the_fallback_wrappers_run_the_query_off_the_worker_thread() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

        let worker = std::thread::current().id();
        let read_thread = app.with_db_or(|_| Some(std::thread::current().id())).await;
        assert_ne!(
            read_thread,
            Some(worker),
            "the read must not run on the async worker thread"
        );

        let write_thread = app
            .with_db_res(|_| Ok(std::thread::current().id()))
            .await
            .expect("the write ran");
        assert_ne!(
            write_thread, worker,
            "the write must not run on the async worker thread"
        );
    }

    /// A panicking query leaves the connection usable (issue #254).
    ///
    /// The query runs on the blocking pool, where the panic is
    /// caught: the caller is told the query failed and the request
    /// carries on, instead of the panic unwinding the request's own
    /// task. The connection is handed back either way — the lock is
    /// a `tokio::sync::Mutex`, which has no poisoning.
    #[tokio::test]
    async fn a_panicking_query_leaves_the_connection_usable() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();

        let panicked = app.with_db(|_| panic!("the query panicked")).await;
        assert!(
            panicked.is_err(),
            "the panic is reported to the caller, not swallowed"
        );

        // The connection is still usable.
        let sites = app
            .with_db(|db| crate::db::list_sites(db).unwrap_or_default())
            .await
            .expect("the query ran");
        assert!(sites.is_empty(), "a fresh database has no sites");
    }

    /// The bot side-channel trusts the verdict it is handed — it does
    /// not verify the crawler a second time (issue #253).
    ///
    /// `push_access_log` verifies on its own; `push_access_log_verified`
    /// does not. An entry whose user agent and address would **not**
    /// verify is still recorded when the caller hands the verdict in —
    /// which is exactly what "verified once per request" means.
    #[tokio::test]
    async fn the_bot_log_trusts_the_verdict_it_is_handed() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let app = App::new(&db_path, make_log_config(50, 16), CertManager::default()).unwrap();
        seed_googlebot_cidr(&app);

        // An entry whose address is **outside** the seeded range: the
        // verification would fail closed.
        let mut entry = make_bot_entry("Mozilla/5.0 (compatible; Googlebot/2.1)", "/bot");
        entry.client_ip = "198.51.100.9".into();

        // Without a verdict the entry is not a bot's.
        app.push_access_log_verified(Arc::new(entry.clone()), None);
        assert!(
            app.recent_bot_log().is_empty(),
            "no verdict means no bot entry"
        );

        // With the verdict the entry is recorded — the side-channel
        // does not verify it again.
        let bot = BotIdentity {
            name: "googlebot".into(),
            vendor: "Google".into(),
            category: crate::bot::BotCategory::SearchEngine,
        };
        app.push_access_log_verified(Arc::new(entry), Some(bot));
        let bots = app.recent_bot_log();
        assert_eq!(bots.len(), 1, "the handed verdict is recorded");
        assert_eq!(bots[0].bot_name, "googlebot");
    }

    #[test]
    fn domain_effective_challenge_kind_explicit_wins() {
        // `effective_challenge_kind` is a pure projection: explicit
        // `Some(_)` wins over the auto default. The function does
        // NOT enforce wildcard × http-01 (that lives in the planner
        // and the admin form).
        let d = make_domain_with_kind(
            "*.example.com",
            true,
            Some("cf"),
            Some(ChallengeKind::Http01),
        );
        // Even though this is a wildcard, the helper returns
        // Http01 because the caller asked for it. The planner
        // is the place that rejects this combination.
        assert_eq!(d.effective_challenge_kind(true), ChallengeKind::Http01);
    }

    #[test]
    fn domain_effective_challenge_kind_auto_with_dns() {
        let d = make_domain("example.com", true, Some("cf"));
        assert_eq!(d.effective_challenge_kind(true), ChallengeKind::Dns01);
    }

    #[test]
    fn domain_effective_challenge_kind_auto_without_dns() {
        let d = make_domain("example.com", true, None);
        assert_eq!(d.effective_challenge_kind(false), ChallengeKind::Http01);
    }

    #[test]
    fn domain_has_wildcard_san() {
        assert!(Domain::has_wildcard_san(&["*.example.com".into()]));
        assert!(Domain::has_wildcard_san(&[
            "example.com".into(),
            "*.example.com".into(),
        ]));
        assert!(!Domain::has_wildcard_san(&["example.com".into()]));
        assert!(!Domain::has_wildcard_san(&[]));
    }

    #[test]
    fn push_access_log_zero_capacity_does_not_panic_or_block() {
        // access_log_capacity=0 must not panic (broadcast channel
        // uses max(1, …) internally) and must not block. We just
        // exercise the API; the test passing is the proof.
        let cfg = make_log_config(10, 0);
        // We can construct an App-equivalent path by manually
        // building the broadcast + buffer. The cap=0 broadcast
        // variant in App::new uses max(1) to avoid the
        // `Sender::new(0)` trap, but the ring buffer is what
        // matters here for the "no panic" assertion.
        let (tx, _rx) = broadcast::channel::<Arc<AccessLogEntry>>(1);
        let buf = AccessLogBuffer::new(cfg.log.access_log_recent);
        // Mirror App::push_access_log.
        buf.push(Arc::new(make_entry("GET", "/a", 200)));
        let _ = tx.send(Arc::new(make_entry("GET", "/a", 200)));
        // Ring buffer should hold the entry.
        assert_eq!(buf.snapshot().len(), 1);
    }

    #[test]
    fn push_access_log_ring_buffer_evicts_oldest() {
        // The ring buffer is the source of truth for replay; verify
        // that exceeding `access_log_recent` evicts the oldest
        // entry, regardless of how many broadcast subscribers are
        // listening.
        let cfg = make_log_config(3, 100);
        let buf = AccessLogBuffer::new(cfg.log.access_log_recent);
        for i in 0..5 {
            buf.push(Arc::new(make_entry("GET", &format!("/p{i}"), 200)));
        }
        let snap = buf.snapshot();
        assert_eq!(snap.len(), 3);
        assert_eq!(snap[0].path, "/p2");
        assert_eq!(snap[1].path, "/p3");
        assert_eq!(snap[2].path, "/p4");
    }

    #[test]
    fn push_access_log_zero_subscribers_completes_ok() {
        // `App::push_access_log` MUST NOT panic or block when there
        // are zero subscribers — this is the "zero-overhead when no
        // subscribers" hard requirement from the issue. Construct
        // an `App` (requires a tempdir DB) and verify pushes are
        // silent + the ring buffer still receives them.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        // No broadcast subscribers — this is the key property
        // being asserted.
        let cfg = make_log_config(50, 16);
        let cert_mgr = CertManager::default();
        let app = App::new(&db_path, cfg, cert_mgr).unwrap();

        for i in 0..10 {
            // push_access_log returns (); we just need it not to
            // panic. With zero subscribers the broadcast
            // `.send()` returns Err(SendError) which we discard
            // — exactly the "drop the error, do not crash" design.
            app.push_access_log(make_entry("GET", &format!("/p{i}"), 200));
        }

        // Ring buffer received every push.
        let snap = app.recent_access_log();
        assert_eq!(snap.len(), 10);
        assert_eq!(snap[0].path, "/p0");
        assert_eq!(snap[9].path, "/p9");
    }

    #[test]
    fn push_access_log_broadcasts_to_subscriber() {
        // `App::push_access_log` MUST deliver the entry to a live
        // subscriber on the broadcast channel. Subscribe first, push
        // once, read once.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let cert_mgr = CertManager::default();
        let app = App::new(&db_path, cfg, cert_mgr).unwrap();

        let mut rx = app.access_log_tx.subscribe();
        app.push_access_log(make_entry("POST", "/submit", 201));

        // The entry must arrive. tokio broadcast is not a blocking
        // channel but it is delivered into a `recv()` future
        // synchronously when the sender is on the same runtime; if
        // not, this short timeout (1s) is plenty for the in-process
        // test.
        let entry = tokio_test_block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("recv timed out")
                .expect("broadcast channel closed unexpectedly")
        });
        assert_eq!(entry.method, "POST");
        assert_eq!(entry.path, "/submit");
        assert_eq!(entry.status, 201);
    }

    /// The fan-out **shares** one entry: the ring buffer and the
    /// broadcast carry the very same allocation (issue #224).
    ///
    /// Two copies would be equal in every field, so only the
    /// allocation's identity tells the two designs apart — hence
    /// `Arc::ptr_eq` rather than a field comparison.
    #[test]
    fn push_access_log_shares_one_entry_with_the_ring_buffer_and_the_broadcast() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let cert_mgr = CertManager::default();
        let app = App::new(&db_path, cfg, cert_mgr).unwrap();

        let mut rx = app.access_log_tx.subscribe();
        app.push_access_log(make_entry("GET", "/shared", 200));

        let snap = app.recent_access_log();
        assert_eq!(snap.len(), 1);

        let received = tokio_test_block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("recv timed out")
                .expect("broadcast channel closed unexpectedly")
        });

        assert!(
            Arc::ptr_eq(&snap[0], &received),
            "the ring buffer and the broadcast must carry the same entry, \
             not two copies of it"
        );
    }

    /// Tiny helper to block on a future from a non-async test fn.
    /// Used only by `push_access_log_broadcasts_to_subscriber`.
    fn tokio_test_block_on<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }

    // ---- Bot log side-channel tests (searchenginebots stage-1) ----
    //
    // These tests pin the contract of `push_access_log`'s bot
    // fan-out: every detected bot must land in the four sinks
    // (ring buffer / stats / writer queue / broadcast), and
    // non-bot traffic must NOT touch any of them. They also pin
    // the "always on" behaviour (issue #117): there is no switch
    // that turns the side-channel off.

    #[test]
    fn bot_log_is_always_on() {
        // The knownbots verifier and the JSONL writer exist in every
        // `App` — the rate limiter's known-bot exemption depends on
        // the verifier being present, and the retired
        // `log.bot.enabled` key no longer has any effect.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        assert!(
            app.bot_verifier.is_some(),
            "the knownbots verifier must always be present"
        );
        assert!(
            app.bot_writer.is_some(),
            "the bot log writer must always be present"
        );
    }

    #[test]
    fn push_access_log_googlebot_routes_to_bot_sinks() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let cert_mgr = CertManager::default();
        let app = App::new(&db_path, cfg, cert_mgr).unwrap();
        seed_googlebot_cidr(&app);

        // Subscribe to the bot broadcast before pushing so we can
        // verify the entry reaches a live subscriber.
        let mut bot_rx = app.bot_log_tx.subscribe();

        let ua = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
        app.push_access_log(make_bot_entry(ua, "/sitemap.xml"));

        // 1) Bot ring buffer received it.
        let snap = app.recent_bot_log();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].bot_name, "googlebot");
        assert_eq!(snap[0].bot_vendor, "Google");
        assert_eq!(snap[0].path, "/sitemap.xml");
        assert!(snap[0].ua.contains("Googlebot"));

        // 2) Stats counter incremented.
        let (rows, summary) = app.bot_stats_top_n(10);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].bot_name, "googlebot");
        assert_eq!(rows[0].hits, 1);
        assert_eq!(summary.total_records, 1);

        // 3) Bot broadcast delivered it.
        let delivered = tokio_test_block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(1), bot_rx.recv())
                .await
                .expect("bot recv timed out")
                .expect("bot broadcast channel closed unexpectedly")
        });
        assert_eq!(delivered.bot_name, "googlebot");
        assert_eq!(delivered.path, "/sitemap.xml");

        // 4) Generic access log ALSO received it (both paths run).
        assert_eq!(app.recent_access_log().len(), 1);
    }

    /// The bot row carries the request's `Referer` header — the same
    /// string the access log carries, verbatim.
    ///
    /// The two logs have to agree on one request: an analyst that
    /// joins a crawler hit against the access log must not find two
    /// different referers for the same request.
    #[test]
    fn push_access_log_carries_the_referer_into_the_bot_row() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        seed_googlebot_cidr(&app);

        let ua = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
        let mut entry = make_bot_entry(ua, "/sitemap.xml");
        // Verbatim: the query string and the fragment survive, because
        // the proxy does not parse the value.
        entry.referer = Some("https://news.example.org/a/b?q=1#frag".into());
        app.push_access_log(entry);

        let snap = app.recent_bot_log();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[0].referer.as_deref(),
            Some("https://news.example.org/a/b?q=1#frag")
        );
    }

    #[test]
    fn push_access_log_forged_googlebot_does_not_touch_bot_sinks() {
        // Real UA marker but IP outside Google's published ranges
        // → fail closed, no bot-log entry.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        seed_googlebot_cidr(&app);

        let mut entry = make_bot_entry(
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
            "/secret",
        );
        entry.client_ip = "1.2.3.4".into();
        app.push_access_log(entry);

        assert!(app.recent_bot_log().is_empty());
        let (rows, summary) = app.bot_stats_top_n(10);
        assert!(rows.is_empty());
        assert_eq!(summary.total_records, 0);
        // Access log still records the request.
        assert_eq!(app.recent_access_log().len(), 1);
    }

    #[test]
    fn push_access_log_non_bot_ua_does_not_touch_bot_sinks() {
        // A regular Chrome UA must not be classified as a bot and
        // therefore must not produce any bot-side writes.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();

        let chrome_ua = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
        app.push_access_log(make_bot_entry(chrome_ua, "/page"));

        // Bot sinks are empty.
        assert!(app.recent_bot_log().is_empty());
        let (rows, summary) = app.bot_stats_top_n(10);
        assert!(rows.is_empty());
        assert_eq!(summary.total_records, 0);

        // Generic access log got the entry (it's still a normal request).
        assert_eq!(app.recent_access_log().len(), 1);
    }

    #[test]
    fn push_access_log_missing_ua_does_not_touch_bot_sinks() {
        // No UA → detect_bot returns None → bot fan-out skipped.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();

        // make_entry has user_agent=None.
        app.push_access_log(make_entry("GET", "/page", 200));

        assert!(app.recent_bot_log().is_empty());
        let (rows, _) = app.bot_stats_top_n(10);
        assert!(rows.is_empty());
    }

    #[test]
    fn push_access_log_unparseable_client_ip_skips_bot_sinks() {
        // `client_ip::UNKNOWN` ("unknown") and any other non-IP
        // sentinel must not enter the bot log, even with a real
        // Googlebot UA and a seeded CIDR.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        seed_googlebot_cidr(&app);

        let mut entry = make_bot_entry(
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
            "/sitemap.xml",
        );
        entry.client_ip = crate::client_ip::UNKNOWN.into();
        app.push_access_log(entry);

        assert!(app.recent_bot_log().is_empty());
        let (rows, _) = app.bot_stats_top_n(10);
        assert!(rows.is_empty());
        assert_eq!(app.recent_access_log().len(), 1);
    }

    #[test]
    fn push_access_log_unverified_ua_never_reaches_the_bot_sinks() {
        // An unverified claim (the UA says Googlebot but the IP is
        // not in Google's range) must stay out of every sink — the
        // side-channel is fail-closed.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        seed_googlebot_cidr(&app);

        let ua = "Mozilla/5.0 (compatible; Googlebot/2.1)";
        // `make_bot_entry` reports 66.249.66.1 — inside the seeded
        // Googlebot range. Use an address outside it so the claim
        // stays unverified.
        let mut entry = make_bot_entry(ua, "/sitemap.xml");
        entry.client_ip = "203.0.113.9".into();
        app.push_access_log(entry);

        assert!(app.recent_bot_log().is_empty());
        let (rows, _) = app.bot_stats_top_n(10);
        assert!(rows.is_empty());
    }

    #[test]
    fn push_access_log_multiple_bots_aggregate_in_stats() {
        // Three googlebot hits + two bingbot hits → two rows,
        // correct hit counts, summary reflects the total.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        seed_googlebot_cidr(&app);
        app.bot_verifier
            .as_ref()
            .unwrap()
            .seed_prefix("bingbot", "40.77.0.0/16")
            .unwrap();

        let google = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
        let bing = "Mozilla/5.0 (compatible; bingbot/2.0; +http://www.bing.com/bingbot.htm)";
        for path in ["/a", "/b", "/c"] {
            app.push_access_log(make_bot_entry(google, path));
        }
        for path in ["/x", "/y"] {
            let mut e = make_bot_entry(bing, path);
            // bingbot seed above; use an IP inside that range.
            e.client_ip = "40.77.167.12".into();
            app.push_access_log(e);
        }

        let (rows, summary) = app.bot_stats_top_n(10);
        assert_eq!(rows.len(), 2);
        assert_eq!(summary.total_records, 5);
        assert_eq!(summary.total_hits, 5);
        let google_row = rows.iter().find(|r| r.bot_name == "googlebot").unwrap();
        let bing_row = rows.iter().find(|r| r.bot_name == "bingbot").unwrap();
        assert_eq!(google_row.hits, 3);
        assert_eq!(bing_row.hits, 2);
    }

    /// End-to-end: push a bot entry through `App::push_access_log`,
    /// let the spawned writer task drain the queue, verify the
    /// JSONL file contains the entry.
    ///
    /// This is the only stage-1 test that exercises the
    /// background-task path (all the others run as plain `#[test]`
    /// and so never spawn the writer — `bot_writer` stays `None`).
    /// The test pins the contract that `App::new` correctly
    /// spawns the writer when a tokio runtime is in scope and
    /// that the writer actually drains the queue.
    #[tokio::test]
    async fn push_access_log_writer_task_writes_jsonl_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let mut cfg = make_log_config(50, 16);
        // Point the writer at the same tempdir so we can read the
        // file back without crossing mount points.
        cfg.log.bot.dir = dir.path().to_path_buf();
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        assert!(
            app.bot_writer.is_some(),
            "writer must exist when bot log is enabled"
        );
        // `App::new` no longer spawns the writer task — it runs
        // before any tokio runtime exists. Production callers
        // invoke `start_bot_writer` from inside `block_on_host`;
        // this test does the equivalent — but starts the **writer
        // alone**: the knownbots workers reach the network, and a
        // unit test must not leave a downloader running for the rest
        // of the suite.
        assert!(
            app.start_bot_log_writer(),
            "writer task must spawn inside the #[tokio::test] runtime"
        );
        seed_googlebot_cidr(&app);
        app.bot_verifier
            .as_ref()
            .unwrap()
            .seed_prefix("bingbot", "40.77.0.0/16")
            .unwrap();

        app.push_access_log(make_bot_entry(
            "Mozilla/5.0 (compatible; Googlebot/2.1)",
            "/sitemap.xml",
        ));
        let mut bing = make_bot_entry("Mozilla/5.0 (compatible; bingbot/2.0)", "/other.xml");
        bing.client_ip = "40.77.167.12".into();
        app.push_access_log(bing);

        // Wait for the background writer to drain. 200 ms is plenty
        // for two entries (the writer is woken immediately by
        // `Notify::notify_one`); we poll the file rather than
        // `sleep` for a fixed interval to keep the test snappy.
        let today = chrono::Utc::now().date_naive();
        let path = dir.path().join(format!("bot-{today}.jsonl"));
        let mut found: Option<String> = None;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Ok(s) = std::fs::read_to_string(&path)
                && s.lines().count() >= 2
            {
                found = Some(s);
                break;
            }
        }

        // Trigger the final flush so the test exits deterministically.
        app.shutdown_bot_writer().await;

        let body = found.expect("jsonl file should have ≥2 lines after polling");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "expected 2 JSONL lines, got: {body}");
        // Spot-check each line is parseable JSON with the right bot.
        let v0: serde_json::Value =
            serde_json::from_str(lines[0]).expect("line 0 must be valid JSON");
        let v1: serde_json::Value =
            serde_json::from_str(lines[1]).expect("line 1 must be valid JSON");
        let names: Vec<&str> = [v0["bot_name"].as_str(), v1["bot_name"].as_str()]
            .iter()
            .filter_map(|s| *s)
            .collect();
        assert!(names.contains(&"googlebot"), "missing googlebot in: {body}");
        assert!(names.contains(&"bingbot"), "missing bingbot in: {body}");
    }

    /// Regression test for the post-merge critical bug:
    /// `start_bot_writer` must return `false` (not panic) when
    /// called from a sync `#[test]` (no tokio runtime), and
    /// `start_bot_writer` must be **idempotent** — a second call
    /// after a successful first one is a silent no-op, so a
    /// careless main.rs that calls it twice doesn't double-spawn
    /// the writer task.
    #[test]
    fn start_bot_writer_no_runtime_returns_false_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        // No `#[tokio::test]` ⇒ no runtime in scope. The call
        // must NOT panic and must NOT spawn the task; instead it
        // logs a warning and returns false. The `bot_writer`
        // object itself is still Some so the in-memory fan-out
        // continues to work — only JSONL disk writes are dormant.
        assert!(!app.start_bot_writer());
    }

    #[tokio::test]
    async fn start_bot_writer_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let mut app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        // Drop the verifier: the knownbots workers reach the network
        // (they refresh the published IP lists), and the published
        // crate runs them on a thread of its own — a worker started
        // by a unit test would keep downloading after the test
        // returned. The assertion here is about the writer task.
        app.bot_verifier = None;
        assert!(app.start_bot_writer(), "first spawn must succeed");
        assert!(
            !app.start_bot_writer(),
            "second call must be a silent no-op (return false)"
        );
    }

    /// The writer task and the knownbots workers are two different
    /// things, and a unit test must be able to start one without the
    /// other: the knownbots workers download the published IP lists
    /// over the network, and the published crate runs them on a thread
    /// of their own — a worker started by a test would keep
    /// downloading long after the test returned.
    ///
    /// So `start_bot_log_writer` starts the writer alone, and
    /// `start_bot_writer` — the production entry point — starts both.
    #[tokio::test]
    async fn the_writer_task_can_start_without_the_knownbots_workers() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let mut cfg = make_log_config(50, 16);
        // A cache root of its own, so the assertion below cannot see
        // the lists a previous run downloaded into the default one.
        cfg.log.bot.cache_dir = dir.path().join("bot-cache");
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        assert!(
            app.start_bot_log_writer(),
            "the writer task must spawn on its own"
        );
        // The knownbots workers were not started, so the verifier
        // never went out to the network: no prefix list was
        // downloaded into the cache root of this app.
        let cache = app.bot_verifier.as_ref().unwrap().root().join("googlebot");
        assert!(
            !cache.join("ips.txt").exists(),
            "a unit test must not download the vendor IP lists"
        );
    }

    // ---- Writer supervision (issue #219) ----

    /// Wait until the bot writer task is running, or give up.
    ///
    /// The supervisor is a task of its own, so the state it publishes
    /// lands a scheduling tick after the call that started it.
    async fn wait_for_bot_writer_alive(app: &App) -> bool {
        for _ in 0..200 {
            if app.bot_writer_health().alive {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        false
    }

    /// The panel has to be able to tell "no crawler traffic today"
    /// apart from "the writer is dead" — so it needs to know whether
    /// the writer task is running.
    #[tokio::test]
    async fn bot_writer_health_reports_a_running_writer() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        // The writer alone: the knownbots workers reach the network.
        assert!(app.start_bot_log_writer());
        assert!(
            wait_for_bot_writer_alive(&app).await,
            "the writer task must be running: {:?}",
            app.bot_writer_health()
        );
        let health = app.bot_writer_health();
        assert!(health.available, "the bot log is always on");
        assert!(health.alive);
        assert!(!health.failed, "a healthy writer has not failed");
        assert_eq!(health.restarts, 0);
        assert_eq!(health.dropped, 0);
    }

    /// The graceful shutdown has to stop the *supervisor* too, and it
    /// has to do so inside the existing 5 s budget — the writer
    /// flushes and exits, the supervisor sees the clean exit and
    /// returns.
    #[tokio::test]
    async fn shutdown_bot_writer_stops_the_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        assert!(app.start_bot_log_writer());
        assert!(wait_for_bot_writer_alive(&app).await);

        app.shutdown_bot_writer().await;

        let health = app.bot_writer_health();
        assert!(
            !health.alive,
            "the writer must be gone after the shutdown: {health:?}"
        );
        assert!(!health.failed, "a shutdown is not a failure: {health:?}");
    }

    /// The referer log is always on (issue #227), so the writer
    /// always exists — the panel can always report on it.
    ///
    /// The configuration still carries the retired key: a retired key
    /// must not take the writer away.
    #[tokio::test]
    async fn the_referer_writer_is_always_available() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = crate::config::Config::from_str("log:\n  referer:\n    enabled: false\n")
            .expect("an old config must still parse");
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        let health = app.referer_writer_health();
        assert!(
            health.available,
            "the referer log is always on, so it always has a writer: {health:?}"
        );
        assert!(!health.alive);
        assert!(!health.failed);
    }

    /// A writer that panics must come back and keep writing the
    /// same day's file.
    ///
    /// The supervisor restarts the *same* `Arc`, so the queue the
    /// writer had not drained yet is still there after the restart.
    /// (A batch that was already being written when the panic hit is
    /// lost — it had left the queue and had not reached the disk.)
    #[tokio::test]
    async fn bot_writer_keeps_writing_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let mut cfg = make_log_config(50, 16);
        cfg.log.bot.dir = dir.path().to_path_buf();
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        let writer = app.bot_writer.clone().expect("the bot writer exists");

        // The supervisor's factory: the first attempt panics, the
        // second one is the real writer. The state is the app's own,
        // so the panel's "Restarted N times" line is pinned end to
        // end.
        let state = app.bot_writer_state.clone();
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writer_for_task = writer.clone();
        let runs_for_task = runs.clone();
        let supervisor = tokio::spawn(crate::supervisor::supervise(
            state.clone(),
            "bot_log",
            SupervisorConfig {
                max_restarts: 5,
                stable_run: std::time::Duration::from_secs(60),
                backoff: std::time::Duration::from_millis(1),
                max_backoff: std::time::Duration::from_millis(5),
            },
            move || {
                let runs = runs_for_task.clone();
                let writer = writer_for_task.clone();
                async move {
                    if runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        panic!("the writer task panicked");
                    }
                    writer.run().await;
                }
            },
        ));

        // Wait for the restart to have happened.
        let mut restarted = false;
        for _ in 0..200 {
            if state.restart_count() == 1 {
                restarted = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(restarted, "the supervisor must restart the writer");
        assert_eq!(
            app.bot_writer_health().restarts,
            1,
            "the panel must see the restart"
        );

        // The entry goes into the queue of the *same* writer the
        // restarted task drains.
        let entry = crate::bot_log::BotLogEntry::from_access_log(
            &make_bot_entry(
                "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
                "/sitemap.xml",
            ),
            crate::bot::BotIdentity {
                name: "Googlebot".into(),
                vendor: "Google".into(),
                category: crate::bot::BotCategory::SearchEngine,
            },
        )
        .expect("a bot entry");
        writer.enqueue(entry);

        let today = chrono::Utc::now().date_naive();
        let path = crate::bot_log::file_path_for(dir.path(), today);
        let mut body = String::new();
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Ok(text) = std::fs::read_to_string(&path) {
                body = text;
                if body.contains("/sitemap.xml") {
                    break;
                }
            }
        }
        writer.shutdown();
        let _ = supervisor.await;
        assert!(
            body.contains("/sitemap.xml"),
            "the restarted writer must keep writing the day's file: {body}"
        );
    }

    // ---- Referer log side-channel tests ----

    /// Build a `RefererHit` for the given referrer host.
    fn referer_hit(referer_host: &str) -> crate::referer::RefererHit {
        crate::referer::RefererHit {
            referer: format!("https://{referer_host}/landing"),
            referer_host: referer_host.into(),
        }
    }

    /// The referer fan-out must reach the ring buffer, the counters,
    /// the JSONL writer and the broadcast channel — and must not
    /// disturb the bot channel.
    #[test]
    fn push_referer_log_routes_to_every_referer_sink() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let mut cfg = make_log_config(50, 16);
        cfg.log.referer.dir = dir.path().to_path_buf();
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        assert!(app.referer_writer.is_some());

        let mut rx = app.referer_log_tx.subscribe();
        let entry = make_entry("GET", "/landing", 200);
        app.push_referer_log(&entry, &referer_hit("news.example.org"));

        // 1) Ring buffer.
        let snap = app.recent_referer_log();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].referer_host, "news.example.org");
        assert_eq!(snap[0].host, "example.com");
        assert_eq!(snap[0].path, "/landing");

        // 2) Counters.
        let (rows, summary) = app.referer_stats_top_n(10, |_| true);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hits, 1);
        assert_eq!(rows[0].referer_host, "news.example.org");
        assert_eq!(rows[0].host, "example.com");
        assert_eq!(summary.total_hits, 1);

        // 3) Broadcast channel.
        let delivered = tokio_test_block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("referer recv timed out")
                .expect("referer broadcast channel closed unexpectedly")
        });
        assert_eq!(delivered.referer_host, "news.example.org");

        // 4) The bot channel is untouched — the two side-channels are
        //    independent.
        assert!(app.recent_bot_log().is_empty());
    }

    /// The retired `log.referer.enabled: false` must not silence the
    /// side-channel (issue #227).
    ///
    /// The config is built through the real loader, so the test walks
    /// the path an operator's old `ngx.yml` takes: the key is parsed,
    /// ignored, and the referer log keeps recording.
    #[test]
    fn the_referer_log_records_even_when_the_config_carries_the_retired_key() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");

        let mut cfg = crate::config::Config::from_str("log:\n  referer:\n    enabled: false\n")
            .expect("an old config must still parse");
        // The loader merges the `NGX_*` environment layer, so the
        // knobs are pinned here rather than read from the YAML.
        cfg.log.referer.recent = 200;
        cfg.log.referer.capacity = 1000;
        cfg.log.referer.dir = dir.path().to_path_buf();

        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        assert!(
            app.referer_writer.is_some(),
            "the retired key must not take the writer away"
        );

        let entry = make_entry("GET", "/landing", 200);
        app.push_referer_log(&entry, &referer_hit("news.example.org"));

        assert_eq!(app.recent_referer_log().len(), 1);
        let (rows, summary) = app.referer_stats_top_n(10, |_| true);
        assert_eq!(rows.len(), 1);
        assert_eq!(summary.total_hits, 1);
    }

    /// The JSONL writer writes one JSON object per line into
    /// `referer-YYYY-MM-DD.jsonl`.
    #[tokio::test]
    async fn push_referer_log_writer_task_writes_jsonl_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let mut cfg = make_log_config(50, 16);
        cfg.log.referer.dir = dir.path().to_path_buf();
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        assert!(
            app.start_referer_writer(),
            "writer task must spawn inside the #[tokio::test] runtime"
        );

        let entry = make_entry("GET", "/landing", 200);
        app.push_referer_log(&entry, &referer_hit("news.example.org"));

        let today = chrono::Utc::now().date_naive();
        let path = dir.path().join(format!("referer-{today}.jsonl"));
        let mut found: Option<String> = None;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Ok(s) = std::fs::read_to_string(&path)
                && s.lines().count() >= 1
            {
                found = Some(s);
                break;
            }
        }

        app.shutdown_referer_writer().await;

        let body = found.expect("referer jsonl file should have 1 line after polling");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 1, "expected 1 JSONL line, got: {body}");
        let v: serde_json::Value =
            serde_json::from_str(lines[0]).expect("line 0 must be valid JSON");
        assert_eq!(v["referer_host"], "news.example.org");
        assert_eq!(v["host"], "example.com");
        assert_eq!(v["path"], "/landing");
    }

    /// `start_referer_writer` must be a silent no-op without a
    /// runtime (mirrors the bot writer's contract).
    #[test]
    fn start_referer_writer_no_runtime_returns_false_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        assert!(!app.start_referer_writer());
    }

    #[tokio::test]
    async fn start_referer_writer_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pangolin.db");
        let cfg = make_log_config(50, 16);
        let app = App::new(&db_path, cfg, CertManager::default()).unwrap();
        assert!(app.start_referer_writer(), "first spawn must succeed");
        assert!(
            !app.start_referer_writer(),
            "second call must be a silent no-op (return false)"
        );
    }

    /// A typo in an operator-supplied bot override file must not
    /// take the gateway down: the file is skipped and reported, and
    /// `App::new` still succeeds (issue #136).
    #[test]
    fn app_new_survives_a_malformed_bot_override() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("bot-cache");
        let conf_d = cache_dir.join("conf.d");
        fs::create_dir_all(&conf_d).unwrap();
        let broken = conf_d.join("broken.yaml");
        fs::write(&broken, "name: brokenbot\n  ua: [unclosed\n").unwrap();

        let db_path = dir.path().join("pangolin.db");
        let cfg = Config {
            log: LogConfig {
                bot: crate::BotLogConfig {
                    cache_dir: cache_dir.clone(),
                    ..crate::BotLogConfig::default()
                },
                ..LogConfig::default()
            },
            ..Config::default()
        };
        let app = App::new(&db_path, cfg, CertManager::default())
            .expect("App::new must survive a malformed bot override");

        let verifier = app.bot_verifier.as_ref().expect("bot verifier enabled");
        assert!(!verifier.bots().iter().any(|b| b.name == "brokenbot"));
        let errors = verifier.config_errors();
        assert_eq!(errors.len(), 1, "errors: {errors:?}");
        assert_eq!(errors[0].path, broken.display().to_string());
    }
}
