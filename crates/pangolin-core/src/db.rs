//! SQLite schema and migration functions.
//!
//! Schema is managed by the `refinery` embedded migration system:
//!   migrations/V{version}__{name}.sql  →  compiled and run at startup
//!   schema_version table               →  tracks applied migrations
//!
//! Five tables, all with TEXT primary keys (natural keys, no surrogate ids):
//!   sites         (name PK, backend, enabled, ...)
//!   domains       (domain PK, site_name, enabled, auto_issue, dns_provider, created_at) FK→sites.name
//!   tun           (name PK, token, enabled, online, registered_at, last_seen_at, expires_at)
//!   certs         (domain PK, cert_file, key_file, expires_at, created_at, sans, source, ...)
//!   dns_providers (name PK, kind, enabled, config, created_at, updated_at)
//!
//! v2 (V2 migration): the `tokens` table was merged into `tun`. A tun
//! row now carries its own auth credential (`token`) and optional
//! `expires_at`. The two-table model required a 401/403 distinction and
//! forced operators to pre-register both halves; the merged model is a
//! single SELECT.
//!
//! v9 (V9 migration): the per-site rate limits and the IP rules live
//! in their own tables, owned by the rate-limit module:
//!   site_rate_limits (site_name PK, enabled, req_limit, ...)
//!   ip_rules         (id PK = "<scope>|<kind>|<cidr>", scope, kind, cidr, note, ...)
//!
//! v11 (V11 migration): the per-site list of known bots that are
//! **not** exempt from that site's rate limits:
//!   site_rate_limit_bots (site_name + bot_name PK, ...)
//!
//! No intermediate tables. No `tun_domains` (we removed it; site.backend
//! prefix is the single source of routing truth).
//!
//! `domains.dns_provider` is a logical FK to `dns_providers.name`, not enforced
//! at SQL level (no `REFERENCES`). The application code is responsible for
//! keeping the link consistent — in particular, deleting a provider is done
//! transactionally with a `SET NULL` on the referencing domains.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::embedded_migrations::run_migrations;
use crate::provider::{ProviderIpList, ProviderKey, SiteProviderOverride};
use crate::ratelimit::{IpRule, RateLimitPolicy, RuleKind};
use crate::types::{
    BadbotsEvidencePolicy, BadbotsSettings, Cert, CertErrorClass, CertStatus, ChallengeKind,
    ConfigWriteSource, DnsProvider, Domain, Site, SystemConfig, Tun,
};

/// SHA-256 hex of an auth token. Lowercase, 64 chars.
/// Used as the on-disk form of `tun.token` (V3 migration); the WS
/// server hashes the incoming Authorization header and compares
/// against this value, so a DB dump no longer leaks the cleartext
/// credential.
pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}
/// Open a connection with sensible defaults (WAL, foreign keys on).
pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path.as_ref(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    // A graceful reload (issue #234) runs **two** generations against
    // the same database file: the incoming one starts while the
    // outgoing one is still draining. WAL lets the readers of the two
    // run side by side, but the writers still collide — and without a
    // busy timeout SQLite answers the second writer with
    // `SQLITE_BUSY` straight away instead of waiting for the first
    // one to commit.
    //
    // The wait is bounded, so a database that is genuinely stuck
    // still fails the write instead of hanging the gateway.
    //
    // It goes **before** the pragmas: switching the journal mode
    // takes a lock of its own, so that statement needs the wait as
    // much as the writes do.
    conn.busy_timeout(std::time::Duration::from_secs(BUSY_TIMEOUT_SECS))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(conn)
}

/// How long a write waits for another process's write lock.
///
/// Five seconds is long enough for the writes of two generations to
/// take turns (they are all short — a row update, not a migration)
/// and short enough that a wedged database surfaces as an error.
const BUSY_TIMEOUT_SECS: u64 = 5;

/// Run pending refinery migrations. Safe to call on every startup —
/// already-applied migrations are skipped (tracked in schema_version table).
pub fn migrate(conn: &mut Connection) -> crate::Result<()> {
    run_migrations(conn)?;
    // V3: backfill `token_hash` for any tun row that pre-dates V3.
    // Done after refinery so the column exists. `backfill_tun_token_hashes`
    // is idempotent — re-running it on a populated DB is a no-op.
    backfill_tun_token_hashes(conn)?;
    Ok(())
}

// ---- Site CRUD ----

pub fn list_sites(conn: &Connection) -> rusqlite::Result<Vec<Site>> {
    let mut stmt = conn.prepare(
        "SELECT s.name, s.backend, s.enabled, s.host_mode, s.host_custom, s.created_at, s.updated_at,
                COUNT(d.domain) as domain_count
         FROM sites s
         LEFT JOIN domains d ON d.site_name = s.name
         GROUP BY s.name, s.backend, s.enabled, s.host_mode, s.host_custom, s.created_at, s.updated_at
         ORDER BY s.name",
    )?;
    let rows = stmt.query_map([], row_to_site_with_count)?;
    rows.collect()
}

pub fn get_site(conn: &Connection, name: &str) -> rusqlite::Result<Option<Site>> {
    let mut stmt = conn.prepare(
        "SELECT name, backend, enabled, host_mode, host_custom, created_at, updated_at FROM sites WHERE name = ?1",
    )?;
    stmt.query_row(params![name], row_to_site).optional()
}

pub fn upsert_site(conn: &Connection, site: &Site) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO sites (name, backend, enabled, host_mode, host_custom, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(name) DO UPDATE SET
            backend = excluded.backend,
            enabled = excluded.enabled,
            host_mode = excluded.host_mode,
            host_custom = excluded.host_custom,
            updated_at = excluded.updated_at",
        params![
            site.name,
            site.backend,
            site.enabled as i32,
            site.host_mode.to_string(),
            site.host_custom,
            site.created_at.to_rfc3339(),
            site.updated_at.to_rfc3339(),
        ],
    )?;
    Ok(())
}

/// Delete a site and everything that belongs to it.
///
/// The V9 tables have no foreign key, so the cleanup is explicit:
/// the site's rate-limit policy and the IP rules scoped to it are
/// removed with the site. Leaving them behind would silently revive
/// the old limits (and the old custom 429 page) when a site with the
/// same name is created again.
///
/// The `domains` rows of a deleted site are *not* removed — that is
/// pre-existing behaviour (a domain may be re-attached to a new
/// site), and the domain cleanup lives in the domain CRUD.
pub fn delete_site(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    let n = conn.execute("DELETE FROM sites WHERE name = ?1", params![name])?;
    if n > 0 {
        conn.execute(
            "DELETE FROM site_rate_limits WHERE site_name = ?1",
            params![name],
        )?;
        conn.execute(
            "DELETE FROM site_rate_limit_bots WHERE site_name = ?1",
            params![name],
        )?;
        conn.execute("DELETE FROM ip_rules WHERE scope = ?1", params![name])?;
        // The per-site provider configuration and the manual allow
        // ranges belong to the site: leaving them behind would
        // resurrect a stale origin guard (and its stale ranges) when
        // a site with the same name is created again.
        conn.execute(
            "DELETE FROM site_providers WHERE site_name = ?1",
            params![name],
        )?;
        conn.execute(
            "DELETE FROM site_origin_allow WHERE site_name = ?1",
            params![name],
        )?;
    }
    Ok(n > 0)
}

// ---- Domain CRUD ----

pub fn list_domains(conn: &Connection) -> rusqlite::Result<Vec<Domain>> {
    let mut stmt = conn.prepare(
        "SELECT domain, site_name, enabled, auto_issue, dns_provider, challenge_kind, created_at
         FROM domains ORDER BY domain",
    )?;
    let rows = stmt.query_map([], row_to_domain)?;
    rows.collect()
}

pub fn list_domains_for_site(conn: &Connection, site_name: &str) -> rusqlite::Result<Vec<Domain>> {
    let mut stmt = conn.prepare(
        "SELECT domain, site_name, enabled, auto_issue, dns_provider, challenge_kind, created_at
         FROM domains WHERE site_name = ?1 ORDER BY domain",
    )?;
    let rows = stmt.query_map(params![site_name], row_to_domain)?;
    rows.collect()
}

pub fn upsert_domain(conn: &Connection, domain: &Domain) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO domains (domain, site_name, enabled, auto_issue, dns_provider, challenge_kind, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(domain) DO UPDATE SET
            site_name = excluded.site_name,
            enabled = excluded.enabled,
            auto_issue = excluded.auto_issue,
            dns_provider = excluded.dns_provider,
            challenge_kind = excluded.challenge_kind",
        params![
            domain.domain,
            domain.site_name,
            domain.enabled as i32,
            domain.auto_issue as i32,
            domain.dns_provider,
            domain.challenge_kind.map(|k| k.as_str().to_string()),
            domain.created_at.to_rfc3339(),
        ],
    )?;
    Ok(())
}

pub fn delete_domain(conn: &Connection, domain: &str) -> rusqlite::Result<bool> {
    let n = conn.execute("DELETE FROM domains WHERE domain = ?1", params![domain])?;
    Ok(n > 0)
}

/// Get a single domain by its primary key. Returns None if not found.
/// Cheaper than list_domains().find() when only one row is needed.
pub fn get_domain(conn: &Connection, domain: &str) -> rusqlite::Result<Option<Domain>> {
    let mut stmt = conn.prepare(
        "SELECT domain, site_name, enabled, auto_issue, dns_provider, challenge_kind, created_at
         FROM domains WHERE domain = ?1",
    )?;
    // Delegate to the shared `row_to_domain` so the column indices,
    // types, and the `challenge_kind` parse are defined in exactly
    // one place. (A previous hand-rolled version of this closure
    // drifted on the `challenge_kind` parse, accepting malformed
    // strings the `row_to_domain` path rejected — the two read
    // paths now agree.)
    let result = stmt.query_row(params![domain], row_to_domain);
    match result {
        Ok(d) => Ok(Some(d)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Toggle / set the `enabled` flag on a single domain row. Returns true
/// if the row existed and was updated. Used by the admin UI's per-row
/// toggle switch (POST /admin/api/domains/{domain}/toggle).
pub fn set_domain_enabled(
    conn: &Connection,
    domain: &str,
    enabled: bool,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE domains SET enabled = ?1 WHERE domain = ?2",
        params![enabled as i32, domain],
    )?;
    Ok(n > 0)
}

// ---- Tun CRUD ----

pub fn list_tuns(conn: &Connection) -> rusqlite::Result<Vec<Tun>> {
    let mut stmt = conn.prepare(
        "SELECT name, token, token_hash, enabled, online, registered_at, last_seen_at, expires_at,
                last_error, last_error_kind, last_error_at, last_error_transport
         FROM tun ORDER BY name",
    )?;
    let rows = stmt.query_map([], row_to_tun)?;
    rows.collect()
}

pub fn get_tun(conn: &Connection, name: &str) -> rusqlite::Result<Option<Tun>> {
    let mut stmt = conn.prepare(
        "SELECT name, token, token_hash, enabled, online, registered_at, last_seen_at, expires_at,
                last_error, last_error_kind, last_error_at, last_error_transport
         FROM tun WHERE name = ?1",
    )?;
    stmt.query_row(params![name], row_to_tun).optional()
}

pub fn upsert_tun(conn: &Connection, tun: &Tun) -> rusqlite::Result<()> {
    // V3 stores the credential as `sha256(token)`. The legacy `token`
    // column is kept (V4 drop pending operator verification that no
    // tooling is reading it); we still write the cleartext there so a
    // downgrade path stays viable.
    let token_hash = tun.token_hash.clone().or_else(|| {
        tun.token
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(sha256_hex)
    });
    conn.execute(
        "INSERT INTO tun (name, token, token_hash, enabled, online, registered_at, last_seen_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(name) DO UPDATE SET
            token = excluded.token,
            token_hash = excluded.token_hash,
            enabled = excluded.enabled,
            online = excluded.online,
            last_seen_at = excluded.last_seen_at,
            expires_at = excluded.expires_at",
        params![
            tun.name,
            tun.token.as_deref().unwrap_or(""),
            token_hash.unwrap_or_default(),
            tun.enabled as i32,
            tun.online as i32,
            tun.registered_at.map(|t| t.to_rfc3339()),
            tun.last_seen_at.map(|t| t.to_rfc3339()),
            tun.expires_at.map(|t| t.to_rfc3339()),
        ],
    )?;
    Ok(())
}

pub fn delete_tun(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    let n = conn.execute("DELETE FROM tun WHERE name = ?1", params![name])?;
    Ok(n > 0)
}

pub fn set_tun_online(conn: &Connection, name: &str, online: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE tun SET online = ?1, last_seen_at = ?2 WHERE name = ?3",
        params![online as i32, Utc::now().to_rfc3339(), name],
    )?;
    Ok(())
}

/// Whether the `tun` table holds a row for `name`.
///
/// The tunnel path asks before it records a connection error: the
/// tunnel port is usually public, so a name that has no row must not
/// cost a write — and an `UPDATE` takes the database's write lock even
/// when it matches nothing.
pub fn tun_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tun WHERE name = ?1)",
        params![name],
        |r| r.get::<_, i64>(0).map(|n| n != 0),
    )
}

/// Record the reason the gateway refused a tunnel node's connection
/// (V18, issue #285).
///
/// The `UPDATE` never inserts: a name the `tun` table does not hold has
/// no row to show the error on, and the tunnel port is usually public —
/// an attempt against an unknown name must not add a row. Returns
/// whether a row was updated.
///
/// The caller owns the *message*: it is the gateway's own technical
/// wording, and it must never carry the presented token or its sha256.
pub fn set_tun_last_error(
    conn: &Connection,
    name: &str,
    kind: crate::types::TunErrorKind,
    message: &str,
    transport: &str,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE tun
         SET last_error = ?1, last_error_kind = ?2, last_error_at = ?3, last_error_transport = ?4
         WHERE name = ?5",
        params![
            message,
            kind.as_str(),
            Utc::now().to_rfc3339(),
            transport,
            name
        ],
    )?;
    Ok(n > 0)
}

/// Forget the recorded connection error — the tun authenticated and its
/// session was registered, so the error describes the past (V18).
///
/// Returns whether a row was updated.
pub fn clear_tun_last_error(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE tun
         SET last_error = NULL, last_error_kind = NULL, last_error_at = NULL,
             last_error_transport = NULL
         WHERE name = ?1",
        params![name],
    )?;
    Ok(n > 0)
}

/// Mark every tun offline — the state a generation starts from
/// (V18, issue #285).
///
/// `tun.online` was only ever written when a session registered or
/// ended, so a gateway that was killed left its tuns "online" for ever.
/// A generation that comes up owns no session yet, and it says so.
pub fn mark_all_tuns_offline(conn: &Connection) -> rusqlite::Result<usize> {
    let n = conn.execute("UPDATE tun SET online = 0 WHERE online != 0", [])?;
    Ok(n)
}

/// Look up a tun by both its `name` and `token` in a single query.
/// Returns the row's enabled flag and expires_at if it matched.
/// This is the only auth check the WS server needs; there's no
/// two-table validation step anymore.
///
/// V3: `token` is matched as `sha256(token)` against the
/// `token_hash` column. Empty cleartext hashes to the empty-string
/// sha256, which still rejects an Authorization header that supplies
/// the empty bearer — because `auth_tun` is called with whatever
/// the client presented (typically a 32-char random token), and
/// that hash will not collide with the empty-hash legacy default.
pub fn auth_tun(
    conn: &Connection,
    name: &str,
    token: &str,
) -> rusqlite::Result<Option<(bool, Option<DateTime<Utc>>)>> {
    let token_hash = sha256_hex(token);
    let mut stmt = conn.prepare(
        "SELECT enabled, expires_at FROM tun
         WHERE name = ?1 AND token_hash = ?2",
    )?;
    let row = stmt
        .query_row(params![name, token_hash], |r| {
            let enabled: i32 = r.get(0)?;
            let expires_at: Option<String> = r.get(1)?;
            Ok((enabled != 0, expires_at.as_deref().and_then(parse_dt_opt)))
        })
        .optional()?;
    Ok(row)
}

/// How far a tun's `(name, token)` got (V18, issue #285).
///
/// [`auth_tun`] answers "does this pair match an existing row", which
/// cannot tell the gateway *why* a 401 happened. The tunnel path needs
/// the reason — a wrong token, an expired one and a disabled row are
/// three different operator problems — and it gets it here by looking
/// the row up by name first and comparing the digest afterwards.
///
/// The answer the tun receives does **not** change with this: the
/// caller maps every variant back onto the status code
/// [`auth_tun`] + the tunnel server already produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunAuthState {
    /// No row carries this name. Nothing is recorded: there is no row.
    UnknownName,
    /// The row exists, but the presented token's sha256 is not the
    /// stored `token_hash`.
    TokenMismatch,
    /// The token matched, but the row is `enabled = 0`.
    Disabled,
    /// The token matched, but `expires_at` is not in the future.
    Expired,
    /// The tun may connect.
    Authenticated,
}

/// Look a tun up by name and say how far the presented token got.
///
/// The same decision as [`auth_tun`] plus the caller's expiry check —
/// see [`TunAuthState`] for why the split is visible here.
pub fn tun_auth_state(
    conn: &Connection,
    name: &str,
    token: &str,
) -> rusqlite::Result<TunAuthState> {
    let mut stmt =
        conn.prepare("SELECT token_hash, enabled, expires_at FROM tun WHERE name = ?1")?;
    let row = stmt
        .query_row(params![name], |r| {
            let token_hash: Option<String> = r.get(0)?;
            let enabled: i32 = r.get(1)?;
            let expires_at: Option<String> = r.get(2)?;
            Ok((
                token_hash.unwrap_or_default(),
                enabled != 0,
                expires_at.as_deref().and_then(parse_dt_opt),
            ))
        })
        .optional()?;
    let Some((token_hash, enabled, expires_at)) = row else {
        return Ok(TunAuthState::UnknownName);
    };
    // A row with no digest — the legacy default for a never-provisioned
    // tun — matches nothing, exactly as `auth_tun`'s `token_hash = ?`
    // never matches it.
    if token_hash != sha256_hex(token) {
        return Ok(TunAuthState::TokenMismatch);
    }
    if !enabled {
        return Ok(TunAuthState::Disabled);
    }
    match expires_at {
        Some(expires_at) if expires_at <= Utc::now() => Ok(TunAuthState::Expired),
        _ => Ok(TunAuthState::Authenticated),
    }
}

/// Backfill `token_hash` for any rows that pre-date V3. Called once
/// from `migrate` after refinery runs V3. Idempotent: rows that
/// already have a non-empty hash are skipped.
///
/// Empty `token` (the legacy default for never-provisioned rows)
/// hashes to the sha256 of the empty string, which is also what
/// `auth_tun` computes for an empty bearer — so backfilled empty
/// rows will not match any real client (no false positives).
pub fn backfill_tun_token_hashes(conn: &Connection) -> rusqlite::Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT name, token FROM tun
         WHERE token_hash IS NULL OR token_hash = ''",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let n = rows.len();
    for (name, token) in rows {
        let hash = sha256_hex(&token);
        conn.execute(
            "UPDATE tun SET token_hash = ?1 WHERE name = ?2",
            params![hash, name],
        )?;
    }
    Ok(n)
}

// ---- Cert CRUD ----

pub fn list_certs(conn: &Connection) -> rusqlite::Result<Vec<Cert>> {
    let mut stmt = conn.prepare(
        "SELECT domain, cert_file, key_file, expires_at, created_at,
                sans, source, acme_dns_provider, acme_account_id, issued_at,
                status, started_at, last_error,
                next_retry_at, error_class, attempt_count, order_url
         FROM certs ORDER BY domain",
    )?;
    let rows = stmt.query_map([], row_to_cert)?;
    rows.collect()
}

/// List certs whose `status` is one of the given values, ordered by
/// most-recent activity first (`started_at` DESC, NULLs last) so the
/// status-filtered table view surfaces freshly attempted rows at the top.
///
/// Empty `statuses` returns an empty Vec (no rows) — the caller should
/// use [`list_certs`] for the unfiltered case.
pub fn list_certs_by_status(
    conn: &Connection,
    statuses: &[CertStatus],
) -> rusqlite::Result<Vec<Cert>> {
    if statuses.is_empty() {
        return Ok(Vec::new());
    }
    // Build the IN-clause inline: `status IN (?, ?, ?)`. Status values
    // are well-known constants (`CertStatus::as_str`) so this is a
    // safe parameter list, not user input concatenation.
    let placeholders: Vec<&str> = statuses.iter().map(|_| "?").collect();
    let sql = format!(
        "SELECT domain, cert_file, key_file, expires_at, created_at,
                sans, source, acme_dns_provider, acme_account_id, issued_at,
                status, started_at, last_error,
                next_retry_at, error_class, attempt_count, order_url
         FROM certs
         WHERE status IN ({})
         ORDER BY COALESCE(started_at, created_at) DESC, domain",
        placeholders.join(",")
    );
    let mut stmt = conn.prepare(&sql)?;
    let values: Vec<String> = statuses.iter().map(|s| s.as_str().to_string()).collect();
    let params_iter = rusqlite::params_from_iter(values.iter());
    let rows = stmt.query_map(params_iter, row_to_cert)?;
    rows.collect()
}

/// Atomically transition a cert row to a new status, recording the
/// `last_error` (cleared on success) and optionally bumping `started_at`.
///
/// Returns `true` when the row existed and was updated, `false` when the
/// domain has no row in `certs` (caller must `upsert_cert` first — this
/// helper deliberately does not insert because the schema's NOT NULL
/// `cert_file`/`key_file` columns have no sensible default).
///
/// `started_at` semantics: set to `Some(now)` whenever a new ACME attempt
/// begins (Pending → Issuing transition, manual retry). Pass `None` to
/// keep the existing value (e.g. on the Issuing → Issued/Failed transition).
///
/// **`CertLinkCache` interaction (fix/cert_www):** this helper does NOT
/// touch the in-memory cert link cache. The status flow that matters for
/// serving is `Pending → Issuing → Issued`, and the cache only needs to
/// reflect the `Issued` state (the only one considered "linkable" by
/// `find_best_cert_for`). In the current code, the transition to
/// `Issued` happens via `upsert_cert`, not this helper, and the
/// `upsert_cert` callers in `acme.rs` and `admin/certs/mutate.rs` are
/// the ones that invoke `relink_for_cert`.
///
/// If a future caller transitions a cert to `Issued` *only* via this
/// helper (without a follow-up `upsert_cert`), the cache will not see
/// the change. Either route through `upsert_cert`, or add a
/// `relink_for_cert` call at the new call site. See
/// `docs/design/cert-link.md` §6.
pub fn set_cert_status_atomic(
    conn: &Connection,
    domain: &str,
    status: CertStatus,
    last_error: Option<&str>,
    started_at: Option<DateTime<Utc>>,
) -> rusqlite::Result<bool> {
    // Two SQL shapes: one that touches `started_at`, one that leaves
    // it alone. Using a single statement with a CASE WHEN would be
    // shorter, but the row-touched count would still differ from the
    // semantics callers want (they pass `None` precisely so the
    // existing timestamp is preserved).
    let n = match started_at {
        Some(ts) => conn.execute(
            "UPDATE certs
                SET status = ?1, last_error = ?2, started_at = ?3
              WHERE domain = ?4",
            params![status.as_str(), last_error, ts.to_rfc3339(), domain],
        )?,
        None => conn.execute(
            "UPDATE certs
                SET status = ?1, last_error = ?2
              WHERE domain = ?3",
            params![status.as_str(), last_error, domain],
        )?,
    };
    Ok(n > 0)
}

/// Atomically apply the V5 outcome of a failed ACME attempt: set the
/// new status, the error class (so the UI can render it), the next
/// retry timestamp (so the loop schedules itself), and bump the
/// attempt counter (so backoff escalates). All in one UPDATE so
/// concurrent readers never see a half-applied state.
///
/// `error_class` is `Some(class)` for the failing case, `None` when
/// the row is being cleared (e.g. on transition to `Issued` or
/// `Permanent` where the loop must not retry on its own).
pub fn set_cert_failure(
    conn: &Connection,
    domain: &str,
    status: CertStatus,
    last_error: &str,
    error_class: &CertErrorClass,
    next_retry_at: DateTime<Utc>,
    attempt_count: u32,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE certs
            SET status = ?1,
                last_error = ?2,
                error_class = ?3,
                next_retry_at = ?4,
                attempt_count = ?5
          WHERE domain = ?6",
        params![
            status.as_str(),
            Some(last_error),
            Some(error_class.as_str()),
            next_retry_at.to_rfc3339(),
            attempt_count as i64,
            domain,
        ],
    )?;
    Ok(n > 0)
}

/// Clear the V5 failure fields on a successful issuance. The retry
/// counter resets to 0 and `next_retry_at` / `error_class` go to NULL
/// so the renewal loop will treat the row as healthy and the next
/// expiry check will be the one to drive a renewal.
pub fn clear_cert_failure(conn: &Connection, domain: &str) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE certs
            SET last_error = NULL,
                error_class = NULL,
                next_retry_at = NULL,
                attempt_count = 0
          WHERE domain = ?1",
        params![domain],
    )?;
    Ok(n > 0)
}

/// Record the in-flight instant-acme order URL on the row, so the
/// loop can resume polling it after a restart instead of opening a
/// fresh order (and burning another rate-limit slot).
pub fn set_cert_order_url(
    conn: &Connection,
    domain: &str,
    order_url: Option<&str>,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE certs
            SET order_url = ?1,
                status = CASE WHEN ?1 IS NULL THEN status ELSE 'issuing' END
          WHERE domain = ?2",
        params![order_url, domain],
    )?;
    Ok(n > 0)
}

/// Find the next `next_retry_at` across all rows in a retryable
/// failure state. Used by `AcmeService::run` to pick the sleep
/// duration for the per-row schedule: instead of a fixed 6h ticker,
/// the loop sleeps until the earliest due row.
///
/// `None` means "no rows are due; the loop can sleep the full
/// `idle_sleep` (default 6h) before re-checking".
pub fn earliest_pending_retry(conn: &Connection) -> rusqlite::Result<Option<DateTime<Utc>>> {
    let mut stmt = conn.prepare(
        "SELECT MIN(next_retry_at)
         FROM certs
         WHERE next_retry_at IS NOT NULL
           AND status IN ('failed', 'rate_limited', 'skipped')",
    )?;
    let raw: Option<String> = stmt.query_row([], |row| row.get(0))?;
    Ok(raw.as_deref().and_then(parse_dt_opt))
}

/// Aggregate count of rows per [`CertStatus`]. Every variant appears in
/// the result (zero-valued when no rows match) so dashboard rendering
/// doesn't have to special-case missing keys.
///
/// Backed by `idx_certs_status` (V4) so this stays O(distinct statuses)
/// rather than O(rows).
pub fn count_certs_by_status(
    conn: &Connection,
) -> rusqlite::Result<std::collections::HashMap<CertStatus, usize>> {
    let mut counts: std::collections::HashMap<CertStatus, usize> =
        CertStatus::all().iter().map(|s| (*s, 0_usize)).collect();
    let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM certs GROUP BY status")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let raw: String = row.get(0)?;
        let n: i64 = row.get(1)?;
        // Unknown statuses (e.g. data from a downgrade) are silently
        // dropped — the UI would render them as a fifth bucket with no
        // meaning anyway.
        if let Ok(s) = raw.parse::<CertStatus>() {
            *counts.entry(s).or_insert(0) = n as usize;
        }
    }
    Ok(counts)
}

/// Look up a single cert row by domain. Cheaper than `list_certs()
/// .find()` when only one row is needed.
pub fn get_cert(conn: &Connection, domain: &str) -> rusqlite::Result<Option<Cert>> {
    let mut stmt = conn.prepare(
        "SELECT domain, cert_file, key_file, expires_at, created_at,
                sans, source, acme_dns_provider, acme_account_id, issued_at,
                status, started_at, last_error,
                next_retry_at, error_class, attempt_count, order_url
         FROM certs WHERE domain = ?1",
    )?;
    stmt.query_row(params![domain], row_to_cert).optional()
}

pub fn upsert_cert(conn: &Connection, cert: &Cert) -> rusqlite::Result<()> {
    let sans_json = serde_json::to_string(&cert.sans).unwrap_or_else(|_| "[]".to_string());
    let error_class_str = cert.error_class.as_ref().map(|c| c.as_str());
    conn.execute(
        "INSERT INTO certs (domain, cert_file, key_file, expires_at, created_at,
                             sans, source, acme_dns_provider, acme_account_id, issued_at,
                             status, started_at, last_error,
                             next_retry_at, error_class, attempt_count, order_url)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
         ON CONFLICT(domain) DO UPDATE SET
            cert_file = excluded.cert_file,
            key_file = excluded.key_file,
            expires_at = excluded.expires_at,
            sans = excluded.sans,
            source = excluded.source,
            acme_dns_provider = excluded.acme_dns_provider,
            acme_account_id = excluded.acme_account_id,
            issued_at = excluded.issued_at,
            status = excluded.status,
            started_at = excluded.started_at,
            last_error = excluded.last_error,
            next_retry_at = excluded.next_retry_at,
            error_class = excluded.error_class,
            attempt_count = excluded.attempt_count,
            order_url = excluded.order_url",
        params![
            cert.domain,
            cert.cert_file,
            cert.key_file,
            cert.expires_at.map(|t| t.to_rfc3339()),
            cert.created_at.to_rfc3339(),
            sans_json,
            cert.source,
            cert.acme_dns_provider,
            cert.acme_account_id,
            cert.issued_at,
            cert.status.as_str(),
            cert.started_at.map(|t| t.to_rfc3339()),
            cert.last_error,
            cert.next_retry_at.map(|t| t.to_rfc3339()),
            error_class_str,
            cert.attempt_count,
            cert.order_url,
        ],
    )?;
    Ok(())
}

pub fn delete_cert(conn: &Connection, domain: &str) -> rusqlite::Result<bool> {
    let n = conn.execute("DELETE FROM certs WHERE domain = ?1", params![domain])?;
    Ok(n > 0)
}

/// Insert a `Pending` placeholder cert row for `domain` if and only if no
/// cert row already exists. Used by `handle_create` immediately after
/// `upsert_domain` (when `auto_issue=true`) and by `AcmeState::ensure_one`
/// at the start of every renewal scan, so the admin UI sees a row from
/// the moment auto-issue is enabled — no vacuum window between domain
/// creation and the first ACME tick.
///
/// Idempotent: if a row exists in any status (Issued, Failed, Skipped,
/// Pending, Issuing) this is a no-op. The lifecycle is then driven by
/// `set_cert_status_atomic` from `ensure_one`. Specifically, toggling
/// `auto_issue=false` does NOT delete the row, and toggling it back on
/// does NOT reset a prior Failed status — operators see the history
/// until they explicitly retry or delete.
///
/// Returns `true` if a row was inserted, `false` if a row already existed.
///
/// `cert_file`/`key_file` are populated with placeholder paths under the
/// configured cert_dir; the real blob path is written by ACME on success
/// via `upsert_cert`. Placeholder paths never reach the TLS handshake
/// because the row's `status` is not `Issued` until then.
pub fn ensure_pending_cert_row(
    conn: &Connection,
    domain: &str,
    cert_dir: &Path,
) -> rusqlite::Result<bool> {
    // Check first — both because we want a precise return value and
    // because `INSERT OR IGNORE` would silently swallow the conflict
    // without telling us whether anything changed.
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM certs WHERE domain = ?1",
            params![domain],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if exists {
        return Ok(false);
    }
    // Placeholder blob path — same convention as `CertManager::resolve_cert`
    // so that, once ACME writes the real blob, the path matches what TLS
    // handshake expects to read.
    let blob_path = cert_dir.join(domain).to_string_lossy().into_owned();
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO certs (domain, cert_file, key_file, created_at,
                            sans, source, issued_at,
                            status, started_at, last_error)
         VALUES (?1, ?2, ?3, ?4, ?5, 'acme', 0, 'pending', ?6, NULL)",
        params![
            domain,
            blob_path,
            blob_path,
            now,
            serde_json::to_string(&[domain]).unwrap_or_else(|_| "[]".into()),
            now,
        ],
    )?;
    Ok(true)
}

/// Stale-`Issuing` watchdog (issue #45 follow-up).
///
/// `ensure_one` transitions a cert row to `Issuing` BEFORE awaiting the
/// blocking ACME call. If the process is killed / panics / OOMs between
/// those two moments, the row is left in `Issuing` forever — the next
/// renewal scan won't ever come back to it because there's no
/// out-of-band timer that says "this took too long, give up". The
/// row sits there showing a blue spinner until an operator either
/// retries manually or restarts and waits `renew_check_interval_hours`.
///
/// This helper, called once at `App::new` startup, demotes every row
/// whose `status = 'issuing'` and `started_at` is older than `threshold`
/// to `Failed` with a `last_error` of "issuance interrupted (process
/// restart or timeout)". Rows whose `started_at` is recent (or NULL,
/// which is the case after a manual DB poke) are left alone — that
/// would race against an actually-in-flight issuance on a fast restart.
///
/// Returns the domains that were swept so the caller can surface them
/// in startup logs.
pub fn recover_stuck_issuing_rows(
    conn: &Connection,
    threshold: chrono::Duration,
) -> rusqlite::Result<Vec<String>> {
    let cutoff = (chrono::Utc::now() - threshold).to_rfc3339();
    // Two-step (SELECT then UPDATE) so we can return the swept domains.
    // RETURNING would be cleaner but rusqlite's `execute` doesn't expose
    // it; a small SELECT + UPDATE matches the rest of the helper module.
    let mut stmt = conn.prepare(
        "SELECT domain FROM certs
         WHERE status = 'issuing' AND started_at IS NOT NULL AND started_at < ?1",
    )?;
    let stuck: Vec<String> = stmt
        .query_map(params![cutoff], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if stuck.is_empty() {
        return Ok(stuck);
    }
    conn.execute(
        "UPDATE certs
            SET status = 'failed',
                last_error = 'issuance interrupted (process restart or timeout)'
          WHERE status = 'issuing' AND started_at IS NOT NULL AND started_at < ?1",
        params![cutoff],
    )?;
    Ok(stuck)
}

// ---- DNS provider CRUD ----

pub fn list_dns_providers(conn: &Connection) -> rusqlite::Result<Vec<DnsProvider>> {
    let mut stmt = conn.prepare(
        "SELECT name, kind, enabled, config, created_at, updated_at
         FROM dns_providers ORDER BY name",
    )?;
    let rows = stmt.query_map([], row_to_dns_provider)?;
    rows.collect()
}

pub fn get_dns_provider(conn: &Connection, name: &str) -> rusqlite::Result<Option<DnsProvider>> {
    let mut stmt = conn.prepare(
        "SELECT name, kind, enabled, config, created_at, updated_at
         FROM dns_providers WHERE name = ?1",
    )?;
    stmt.query_row(params![name], row_to_dns_provider)
        .optional()
}

pub fn upsert_dns_provider(conn: &Connection, p: &DnsProvider) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO dns_providers (name, kind, enabled, config, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(name) DO UPDATE SET
            kind = excluded.kind,
            enabled = excluded.enabled,
            config = excluded.config,
            updated_at = excluded.updated_at",
        params![
            p.name,
            p.kind.to_string(),
            p.enabled as i32,
            p.config,
            p.created_at.to_rfc3339(),
            p.updated_at.to_rfc3339(),
        ],
    )?;
    Ok(())
}

/// Delete a DNS provider. Returns the number of rows affected (always 0 or 1).
///
/// Callers are responsible for transactionally clearing `domains.dns_provider`
/// references *before* this is called — we do not use SQL-level ON DELETE
/// SET NULL (the schema has no SQL FK on purpose). The admin route handler
/// does this in a transaction.
pub fn delete_dns_provider(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    let n = conn.execute("DELETE FROM dns_providers WHERE name = ?1", params![name])?;
    Ok(n > 0)
}

// ---- System config (singleton; V7) ----

/// Read the singleton system config row.
///
/// The V7 migration seeds the row, so this almost always returns
/// `Ok(cfg)`. `QueryReturnedNoRows` is possible only if a manual
/// `DELETE FROM system_config` slipped through; the callers in
/// `App::new` / `App::reload_indexes` treat that as "use defaults"
/// rather than a hard error, since the operator can recover by
/// POSTing `/api/system/config` (which calls `update_system_config`
/// + `reload_indexes`).
pub fn get_system_config(conn: &Connection) -> rusqlite::Result<SystemConfig> {
    let mut stmt = conn.prepare(
        "SELECT provider, pgl_headers_enabled, client_ip_header,
                client_country_header, client_region_header,
                origin_guard_enabled, revision, synced_revision, updated_at
         FROM system_config WHERE id = 1",
    )?;
    stmt.query_row([], row_to_system_config)
}

/// Update the singleton system config row in place and answer the row
/// as it was written.
///
/// This is the **only** place that moves the version counters
/// (issue #273), and it is the only place that may do so: the
/// caller's own `revision` / `synced_revision` are ignored.
///
/// * `revision` goes up by one **only when the content really
///   changes**. `updated_at` and the two counters are not content —
///   a write that changes nothing leaves the revision alone.
/// * `synced_revision` follows the writer: a dashboard write aligns
///   it with the revision (the row is what the dashboard pushed), a
///   local admin write leaves it alone (the row drifted away from
///   what the dashboard pushed).
///
/// Caller is responsible for holding the DB write lock if used
/// concurrently. The admin route handler runs this inside
/// `App::with_db`, which holds the lock for the whole closure.
pub fn update_system_config(
    conn: &Connection,
    cfg: &SystemConfig,
    source: ConfigWriteSource,
) -> rusqlite::Result<SystemConfig> {
    // The current row is the base of the version. A missing row (a
    // manual DELETE slipped through) is written back as revision 1,
    // never synchronised — the operator's next dashboard sync
    // overwrites it anyway.
    let current = stored_system_config(conn)?;
    let revision = match &current {
        Some(c) if system_config_content_eq(c, cfg) => c.revision,
        Some(c) => c.revision + 1,
        None => 1,
    };
    let synced_revision = match source {
        ConfigWriteSource::Dashboard => revision,
        ConfigWriteSource::Admin => current.map(|c| c.synced_revision).unwrap_or(0),
    };
    // `INSERT OR REPLACE` rather than `UPDATE`: a row that is gone
    // (a manual DELETE) is written back, so the operator's recovery
    // path — POST the form again — works.
    conn.execute(
        "INSERT OR REPLACE INTO system_config
            (id, provider, pgl_headers_enabled, client_ip_header,
             client_country_header, client_region_header, origin_guard_enabled,
             revision, synced_revision, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            cfg.provider.to_string(),
            cfg.pgl_headers_enabled as i64,
            cfg.client_ip_header,
            cfg.client_country_header,
            cfg.client_region_header,
            cfg.origin_guard_enabled as i64,
            revision,
            synced_revision,
            cfg.updated_at.to_rfc3339(),
        ],
    )?;
    Ok(SystemConfig {
        revision,
        synced_revision,
        ..cfg.clone()
    })
}

/// Whether two system-config rows carry the same **content**.
///
/// The version counters and `updated_at` are not content: they say
/// *when* the row was written, not *what* it says. Only the fields
/// the gateway acts on decide whether the revision moves.
fn system_config_content_eq(a: &SystemConfig, b: &SystemConfig) -> bool {
    a.provider == b.provider
        && a.pgl_headers_enabled == b.pgl_headers_enabled
        && a.client_ip_header == b.client_ip_header
        && a.client_country_header == b.client_country_header
        && a.client_region_header == b.client_region_header
        && a.origin_guard_enabled == b.origin_guard_enabled
}

/// The stored system-config row, or `None` when the row is gone.
///
/// Only a **missing** row is `None` — a manual `DELETE FROM
/// system_config` slipped through, which the write re-creates. Every
/// other error is propagated: a row the read cannot parse is a corrupt
/// row, and the write has to fail loudly instead of resetting the
/// counters and overwriting the evidence. The enum columns carry a
/// CHECK constraint, so the timestamp is the field a hand-edited row
/// can break.
fn stored_system_config(conn: &Connection) -> rusqlite::Result<Option<SystemConfig>> {
    match get_system_config(conn) {
        Ok(cfg) => Ok(Some(cfg)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The stored reputation row, or `None` when the row is gone.
///
/// The same rule as [`stored_system_config`]: only a missing row is
/// `None`, a corrupt one is an error the write propagates.
fn stored_badbots_config(conn: &Connection) -> rusqlite::Result<Option<BadbotsSettings>> {
    match get_badbots_config(conn) {
        Ok(cfg) => Ok(Some(cfg)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

// ---- IP reputation configuration (V12) ----

/// Read the singleton IP-reputation configuration row.
///
/// The row is seeded by the V12 migration, so it always exists. A
/// missing row is reported as an error rather than silently replaced
/// by the defaults: the operator's keys must never disappear because
/// a read went wrong.
pub fn get_badbots_config(conn: &Connection) -> rusqlite::Result<BadbotsSettings> {
    let mut stmt = conn.prepare(
        "SELECT enabled, evidence_policy,
                abuseipdb_api_key, crowdsec_api_key,
                revision, synced_revision, updated_at
         FROM badbots_config WHERE id = 1",
    )?;
    stmt.query_row([], row_to_badbots_config)
}

/// Update the singleton IP-reputation configuration row in place and
/// answer the row as it was written.
///
/// The version counters are decided here, exactly as in
/// [`update_system_config`]: the revision moves only when the
/// content really changes, and the sync counter follows the writer.
pub fn update_badbots_config(
    conn: &Connection,
    cfg: &BadbotsSettings,
    source: ConfigWriteSource,
) -> rusqlite::Result<BadbotsSettings> {
    let current = stored_badbots_config(conn)?;
    let revision = match &current {
        Some(c) if badbots_content_eq(c, cfg) => c.revision,
        Some(c) => c.revision + 1,
        None => 1,
    };
    let synced_revision = match source {
        ConfigWriteSource::Dashboard => revision,
        ConfigWriteSource::Admin => current.map(|c| c.synced_revision).unwrap_or(0),
    };
    // `INSERT OR REPLACE` rather than `UPDATE`: a row that is gone
    // (a manual DELETE) is written back, so the operator's recovery
    // path — POST the form again — works.
    conn.execute(
        "INSERT OR REPLACE INTO badbots_config
            (id, enabled, evidence_policy, abuseipdb_api_key, crowdsec_api_key,
             revision, synced_revision, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            cfg.enabled as i64,
            cfg.evidence_policy.as_str(),
            cfg.abuseipdb_api_key,
            cfg.crowdsec_api_key,
            revision,
            synced_revision,
            cfg.updated_at.to_rfc3339(),
        ],
    )?;
    Ok(BadbotsSettings {
        revision,
        synced_revision,
        ..cfg.clone()
    })
}

/// Whether two reputation rows carry the same **content**.
///
/// The credentials are content: replacing a key with another one is
/// a change, even though the dashboard only ever sees *whether* a
/// key is configured.
fn badbots_content_eq(a: &BadbotsSettings, b: &BadbotsSettings) -> bool {
    a.enabled == b.enabled
        && a.evidence_policy == b.evidence_policy
        && a.abuseipdb_api_key == b.abuseipdb_api_key
        && a.crowdsec_api_key == b.crowdsec_api_key
}

fn row_to_badbots_config(row: &rusqlite::Row<'_>) -> rusqlite::Result<BadbotsSettings> {
    let enabled: i64 = row.get(0)?;
    let policy_raw: String = row.get(1)?;
    let abuseipdb_api_key: Option<String> = row.get(2)?;
    let crowdsec_api_key: Option<String> = row.get(3)?;
    let revision: i64 = row.get(4)?;
    let synced_revision: i64 = row.get(5)?;
    let updated_at: String = row.get(6)?;
    let evidence_policy = BadbotsEvidencePolicy::parse(&policy_raw).ok_or_else(|| {
        rusqlite::Error::InvalidParameterName(format!("invalid evidence policy: {policy_raw}"))
    })?;
    Ok(BadbotsSettings {
        enabled: enabled != 0,
        evidence_policy,
        abuseipdb_api_key,
        crowdsec_api_key,
        revision,
        synced_revision,
        updated_at: parse_dt(&updated_at)?,
    })
}

// ---- Site rate limits + IP rules (V9) ----

/// Read the rate-limit policy of every site that has one.
///
/// Sites without a row are simply absent from the map — the caller
/// gives them the default policy (limits off).
pub fn list_site_rate_limits(
    conn: &Connection,
) -> rusqlite::Result<HashMap<String, RateLimitPolicy>> {
    let mut stmt = conn.prepare(
        "SELECT site_name, enabled, req_limit, req_window_secs,
                page_limit, page_window_secs, ip_capacity,
                throttle_capacity, throttle_secs, custom_429_body,
                custom_403_body
         FROM site_rate_limits",
    )?;
    let rows = stmt.query_map([], row_to_rate_limit_policy)?;
    let mut out = HashMap::new();
    for row in rows {
        let (site_name, policy) = row?;
        out.insert(site_name, policy);
    }
    Ok(out)
}

/// Read the rate-limit policy of one site.
pub fn get_site_rate_limit(
    conn: &Connection,
    site_name: &str,
) -> rusqlite::Result<Option<RateLimitPolicy>> {
    let mut stmt = conn.prepare(
        "SELECT site_name, enabled, req_limit, req_window_secs,
                page_limit, page_window_secs, ip_capacity,
                throttle_capacity, throttle_secs, custom_429_body,
                custom_403_body
         FROM site_rate_limits WHERE site_name = ?1",
    )?;
    stmt.query_row(params![site_name], |row| {
        let (name, policy) = row_to_rate_limit_policy(row)?;
        Ok((name, policy))
    })
    .optional()
    .map(|v| v.map(|(_, policy)| policy))
}

/// Insert or update the rate-limit policy of a site.
///
/// The row is keyed by the site name, so re-submitting the form
/// overwrites the previous policy instead of adding a second row.
pub fn upsert_site_rate_limit(
    conn: &Connection,
    site_name: &str,
    policy: &RateLimitPolicy,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO site_rate_limits (
            site_name, enabled, req_limit, req_window_secs,
            page_limit, page_window_secs, ip_capacity,
            throttle_capacity, throttle_secs, custom_429_body,
            custom_403_body, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(site_name) DO UPDATE SET
            enabled = excluded.enabled,
            req_limit = excluded.req_limit,
            req_window_secs = excluded.req_window_secs,
            page_limit = excluded.page_limit,
            page_window_secs = excluded.page_window_secs,
            ip_capacity = excluded.ip_capacity,
            throttle_capacity = excluded.throttle_capacity,
            throttle_secs = excluded.throttle_secs,
            custom_429_body = excluded.custom_429_body,
            custom_403_body = excluded.custom_403_body,
            updated_at = excluded.updated_at",
        params![
            site_name,
            policy.enabled as i64,
            policy.req_limit as i64,
            policy.req_window_secs as i64,
            policy.page_limit as i64,
            policy.page_window_secs as i64,
            policy.ip_capacity as i64,
            policy.throttle_capacity as i64,
            policy.throttle_secs as i64,
            policy.custom_429_body,
            policy.custom_403_body,
            Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

/// Delete the rate-limit policy of a site. Returns whether a row
/// was removed.
pub fn delete_site_rate_limit(conn: &Connection, site_name: &str) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "DELETE FROM site_rate_limits WHERE site_name = ?1",
        params![site_name],
    )?;
    Ok(n > 0)
}

// ---- Per-site known-bot rate-limit list (V11) ----

/// Read the bot-limited list of every site that has one.
///
/// A site without a row is simply absent from the map — the caller
/// treats it as an empty list, which exempts every verified bot.
pub fn list_site_rate_limit_bots(
    conn: &Connection,
) -> rusqlite::Result<HashMap<String, BTreeSet<String>>> {
    let mut stmt = conn.prepare(
        "SELECT site_name, bot_name FROM site_rate_limit_bots ORDER BY site_name, bot_name",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out: HashMap<String, BTreeSet<String>> = HashMap::new();
    for row in rows {
        let (site_name, bot_name) = row?;
        out.entry(site_name).or_default().insert(bot_name);
    }
    Ok(out)
}

/// Read the bot-limited list of one site.
///
/// An empty set means "every verified bot is exempt on this site" —
/// the same behaviour as a site that was never listed.
pub fn get_site_rate_limit_bots(
    conn: &Connection,
    site_name: &str,
) -> rusqlite::Result<BTreeSet<String>> {
    let mut stmt =
        conn.prepare("SELECT bot_name FROM site_rate_limit_bots WHERE site_name = ?1")?;
    let rows = stmt.query_map(params![site_name], |row| row.get::<_, String>(0))?;
    let mut out = BTreeSet::new();
    for row in rows {
        out.insert(row?);
    }
    Ok(out)
}

/// Replace the bot-limited list of a site.
///
/// The site's rows are deleted and the new ones inserted inside one
/// transaction, so a site's list is replaced atomically — a reader
/// never sees the old list half-replaced by the new one.
pub fn set_site_rate_limit_bots(
    conn: &Connection,
    site_name: &str,
    bots: &BTreeSet<String>,
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM site_rate_limit_bots WHERE site_name = ?1",
        params![site_name],
    )?;
    {
        let mut stmt =
            tx.prepare("INSERT INTO site_rate_limit_bots (site_name, bot_name) VALUES (?1, ?2)")?;
        for bot in bots {
            stmt.execute(params![site_name, bot])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Read every IP rule.
pub fn list_ip_rules(conn: &Connection) -> rusqlite::Result<Vec<IpRule>> {
    let mut stmt = conn.prepare(
        "SELECT id, scope, kind, cidr, note, created_at
         FROM ip_rules ORDER BY scope, kind, cidr",
    )?;
    let rows = stmt.query_map([], row_to_ip_rule)?;
    rows.collect()
}

/// Insert or update an IP rule.
///
/// The row is keyed by the natural id `"<scope>|<kind>|<cidr>"`, so
/// adding the same rule twice is an upsert.
pub fn upsert_ip_rule(conn: &Connection, rule: &IpRule) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO ip_rules (id, scope, kind, cidr, note, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
            note = excluded.note",
        params![
            rule.id,
            rule.scope,
            rule.kind.as_str(),
            rule.cidr,
            rule.note,
            rule.created_at.to_rfc3339(),
        ],
    )?;
    Ok(())
}

/// Delete an IP rule by its id. Returns whether a row was removed.
pub fn delete_ip_rule(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    let n = conn.execute("DELETE FROM ip_rules WHERE id = ?1", params![id])?;
    Ok(n > 0)
}

// ---- Per-site provider configuration (V10) ----

/// Read the per-site provider override of every site that has one.
///
/// Sites without a row are simply absent from the map — the caller
/// gives them the global defaults.
pub fn list_site_providers(
    conn: &Connection,
) -> rusqlite::Result<HashMap<String, SiteProviderOverride>> {
    let mut stmt = conn.prepare(
        "SELECT site_name, provider, client_ip_header, country_header,
                region_header, origin_guard_enabled
         FROM site_providers",
    )?;
    let rows = stmt.query_map([], row_to_site_provider)?;
    let mut out = HashMap::new();
    for row in rows {
        let (site_name, over) = row?;
        out.insert(site_name, over);
    }
    Ok(out)
}

/// Read the per-site provider override of one site.
pub fn get_site_provider(
    conn: &Connection,
    site_name: &str,
) -> rusqlite::Result<Option<SiteProviderOverride>> {
    let mut stmt = conn.prepare(
        "SELECT site_name, provider, client_ip_header, country_header,
                region_header, origin_guard_enabled
         FROM site_providers WHERE site_name = ?1",
    )?;
    stmt.query_row(params![site_name], |row| {
        let (name, over) = row_to_site_provider(row)?;
        Ok((name, over))
    })
    .optional()
    .map(|v| v.map(|(_, over)| over))
}

/// Insert or update the per-site provider override of a site.
///
/// The row is keyed by the site name, so re-submitting the form
/// overwrites the previous override instead of adding a second row.
pub fn upsert_site_provider(
    conn: &Connection,
    site_name: &str,
    over: &SiteProviderOverride,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO site_providers (
            site_name, provider, client_ip_header, country_header,
            region_header, origin_guard_enabled, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(site_name) DO UPDATE SET
            provider = excluded.provider,
            client_ip_header = excluded.client_ip_header,
            country_header = excluded.country_header,
            region_header = excluded.region_header,
            origin_guard_enabled = excluded.origin_guard_enabled,
            updated_at = excluded.updated_at",
        params![
            site_name,
            over.provider.map(|p| p.to_string()),
            over.client_ip_header,
            over.country_header,
            over.region_header,
            over.origin_guard_enabled.map(|b| b as i64),
            Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

/// Delete the per-site provider override of a site. Returns whether a
/// row was removed.
///
/// The site then inherits every global default again.
pub fn delete_site_provider(conn: &Connection, site_name: &str) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "DELETE FROM site_providers WHERE site_name = ?1",
        params![site_name],
    )?;
    Ok(n > 0)
}

/// Read the manual allow ranges of every site that has some.
///
/// The values are the canonical text form of an address or a CIDR
/// range, one entry per row.
pub fn list_site_origin_allow(conn: &Connection) -> rusqlite::Result<HashMap<String, Vec<String>>> {
    let mut stmt =
        conn.prepare("SELECT site_name, cidr FROM site_origin_allow ORDER BY site_name, cidr")?;
    let rows = stmt.query_map([], |row| {
        let site_name: String = row.get(0)?;
        let cidr: String = row.get(1)?;
        Ok((site_name, cidr))
    })?;
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (site_name, cidr) = row?;
        out.entry(site_name).or_default().push(cidr);
    }
    Ok(out)
}

/// Replace the manual allow ranges of a site.
///
/// The ranges are the whole set of the site — the previous rows are
/// dropped and the new ones inserted, so removing a range from the
/// form actually removes it.
pub fn replace_site_origin_allow(
    conn: &Connection,
    site_name: &str,
    cidrs: &[String],
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM site_origin_allow WHERE site_name = ?1",
        params![site_name],
    )?;
    for cidr in cidrs {
        conn.execute(
            "INSERT OR IGNORE INTO site_origin_allow (site_name, cidr) VALUES (?1, ?2)",
            params![site_name, cidr],
        )?;
    }
    Ok(())
}

/// Read every stored provider range list.
pub fn list_provider_ip_lists(conn: &Connection) -> rusqlite::Result<Vec<ProviderIpList>> {
    let mut stmt = conn.prepare(
        "SELECT provider, url, cidrs, fetched_at, etag, last_modified,
                status, last_error
         FROM provider_ip_lists ORDER BY provider, url",
    )?;
    let rows = stmt.query_map([], row_to_provider_ip_list)?;
    rows.collect()
}

/// Insert or update the stored range list of one `(provider, url)`
/// pair.
///
/// Each URL keeps its own validators, so a `304 Not Modified` for one
/// URL never disturbs the ranges of another.
pub fn upsert_provider_ip_list(conn: &Connection, row: &ProviderIpList) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO provider_ip_lists (
            provider, url, cidrs, fetched_at, etag, last_modified,
            status, last_error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(provider, url) DO UPDATE SET
            cidrs = excluded.cidrs,
            fetched_at = excluded.fetched_at,
            etag = excluded.etag,
            last_modified = excluded.last_modified,
            status = excluded.status,
            last_error = excluded.last_error",
        params![
            row.provider.as_str(),
            row.url,
            row.cidrs,
            row.fetched_at.to_rfc3339(),
            row.etag,
            row.last_modified,
            row.status,
            row.last_error,
        ],
    )?;
    Ok(())
}

// ---- api_config (the dashboard channel, issue #185, reworked by #262) ----

/// The dashboard's API base address a node dials when the operator
/// did not configure one.
///
/// The default points at the dashboard the project ships against. An
/// operator who runs their own dashboard overrides it on the
/// settings page.
pub const DEFAULT_DASH_API: &str = "https://dash.kynocdn.com/api/v1/";

/// The singleton row of the `api_config` table.
///
/// This is the **runtime** state of the dashboard channel: everything
/// the operator may need to change without restarting the gateway.
/// The listen address is *not* here — there is none: since issue
/// #262 the node dials **out** to the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiConfigRow {
    /// Always 1 — the table is a singleton.
    pub id: i64,
    /// The stable id this node is known by in the dashboard.
    pub instance_id: String,
    /// The bearer token, **in cleartext**.
    ///
    /// The token is the shared secret of the channel: the node signs
    /// its requests with it (HMAC-SHA256) and the dashboard verifies
    /// them with it. A node that only had the token's digest could
    /// not compute the signature, so the digest is not enough any
    /// more — the token itself is stored.
    ///
    /// The token is written by the dashboard and handed to the
    /// operator. It travels in the `Authorization` header of every
    /// request, inside the TLS session — and a database dump carries
    /// it, so the dump is as sensitive as the credential.
    pub token: String,
    /// The dashboard's API base address. Empty means "use the
    /// built-in default".
    pub dash_api: String,
    pub updated_at: String,
}

impl ApiConfigRow {
    /// The dash API the node actually dials.
    ///
    /// The operator may leave the field empty — the built-in default
    /// is then in force.
    pub fn effective_dash_api(&self) -> &str {
        let configured = self.dash_api.trim();
        if configured.is_empty() {
            DEFAULT_DASH_API
        } else {
            configured
        }
    }
}

/// Read the `api_config` singleton.
///
/// `None` means "never configured" — the node then has no token and
/// does not dial at all.
pub fn get_api_config(conn: &Connection) -> rusqlite::Result<Option<ApiConfigRow>> {
    conn.query_row(
        "SELECT id, instance_id, token, dash_api, updated_at
         FROM api_config WHERE id = 1",
        [],
        |row| {
            let id: i64 = row.get(0)?;
            let instance_id: String = row.get(1)?;
            let token: String = row.get(2)?;
            let dash_api: String = row.get(3)?;
            let updated_at: String = row.get(4)?;
            Ok(ApiConfigRow {
                id,
                instance_id,
                token,
                dash_api,
                updated_at,
            })
        },
    )
    .optional()
}

/// Insert or update the `api_config` singleton.
///
/// `id` is forced to 1: the table's CHECK constraint rejects any
/// other value, and the singleton has no meaningful identity beyond
/// "the one row".
pub fn upsert_api_config(conn: &Connection, row: &ApiConfigRow) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO api_config (id, instance_id, token, dash_api, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET
            instance_id = excluded.instance_id,
            token = excluded.token,
            dash_api = excluded.dash_api,
            updated_at = excluded.updated_at",
        params![row.instance_id, row.token, row.dash_api, row.updated_at,],
    )?;
    Ok(())
}

/// Create the `api_config` singleton if it does not exist yet, and
/// return the row that is in the table afterwards.
///
/// The first boot of a fresh database has no `api_config` row, so the
/// node has no token and does not dial the dashboard until an
/// operator configures one. This helper makes that first boot
/// explicit: it seeds the row with the instance id and leaves an
/// already-configured row alone.
pub fn ensure_api_config(conn: &Connection, instance_id: &str) -> rusqlite::Result<ApiConfigRow> {
    if let Some(existing) = get_api_config(conn)? {
        return Ok(existing);
    }
    let row = ApiConfigRow {
        id: 1,
        instance_id: instance_id.to_string(),
        token: String::new(),
        dash_api: String::new(),
        updated_at: Utc::now().to_rfc3339(),
    };
    upsert_api_config(conn, &row)?;
    Ok(row)
}

/// Write the operator's dashboard settings.
///
/// **Only the two columns the settings form owns are touched**, so a
/// concurrent write of the instance id is not reverted.
pub fn update_api_settings(conn: &Connection, token: &str, dash_api: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE api_config
            SET token = ?1, dash_api = ?2, updated_at = ?3
          WHERE id = 1",
        params![token, dash_api, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

// ---- Row mappers ----

fn row_to_site(row: &rusqlite::Row<'_>) -> rusqlite::Result<Site> {
    let name: String = row.get(0)?;
    let backend: String = row.get(1)?;
    let enabled: i32 = row.get(2)?;
    let host_mode_raw: String = row.get(3)?;
    let host_custom: Option<String> = row.get(4)?;
    let created_at: String = row.get(5)?;
    let updated_at: String = row.get(6)?;
    let host_mode: crate::types::HostMode = host_mode_raw.parse().map_err(|_| {
        rusqlite::Error::InvalidParameterName(format!("invalid host_mode: {}", host_mode_raw))
    })?;
    Ok(Site {
        name,
        backend,
        enabled: enabled != 0,
        host_mode,
        host_custom,
        created_at: parse_dt(&created_at)?,
        updated_at: parse_dt(&updated_at)?,
        domain_count: 0,
    })
}

fn row_to_site_with_count(row: &rusqlite::Row<'_>) -> rusqlite::Result<Site> {
    let name: String = row.get(0)?;
    let backend: String = row.get(1)?;
    let enabled: i32 = row.get(2)?;
    let host_mode_raw: String = row.get(3)?;
    let host_custom: Option<String> = row.get(4)?;
    let created_at: String = row.get(5)?;
    let updated_at: String = row.get(6)?;
    let domain_count: i32 = row.get(7)?;
    let host_mode: crate::types::HostMode = host_mode_raw.parse().map_err(|_| {
        rusqlite::Error::InvalidParameterName(format!("invalid host_mode: {}", host_mode_raw))
    })?;
    Ok(Site {
        name,
        backend,
        enabled: enabled != 0,
        host_mode,
        host_custom,
        created_at: parse_dt(&created_at)?,
        updated_at: parse_dt(&updated_at)?,
        domain_count: domain_count as usize,
    })
}

fn row_to_domain(row: &rusqlite::Row<'_>) -> rusqlite::Result<Domain> {
    let domain: String = row.get(0)?;
    let site_name: String = row.get(1)?;
    let enabled: i32 = row.get(2)?;
    let auto_issue: i32 = row.get(3)?;
    let dns_provider: Option<String> = row.get(4)?;
    let challenge_kind_raw: Option<String> = row.get(5)?;
    let created_at: String = row.get(6)?;
    let challenge_kind: Option<ChallengeKind> = match challenge_kind_raw {
        None => None,
        Some(s) => Some(s.parse().map_err(|e: String| {
            rusqlite::Error::InvalidParameterName(format!("invalid challenge_kind: {e}"))
        })?),
    };
    Ok(Domain {
        domain,
        site_name,
        enabled: enabled != 0,
        auto_issue: auto_issue != 0,
        dns_provider,
        challenge_kind,
        created_at: parse_dt(&created_at)?,
    })
}

fn row_to_dns_provider(row: &rusqlite::Row<'_>) -> rusqlite::Result<DnsProvider> {
    let name: String = row.get(0)?;
    let kind_raw: String = row.get(1)?;
    let enabled: i32 = row.get(2)?;
    let config: String = row.get(3)?;
    let created_at: String = row.get(4)?;
    let updated_at: String = row.get(5)?;
    let kind: crate::types::DnsProviderKind = kind_raw.parse().map_err(|_| {
        rusqlite::Error::InvalidParameterName(format!("invalid dns provider kind: {}", kind_raw))
    })?;
    Ok(DnsProvider {
        name,
        kind,
        enabled: enabled != 0,
        config,
        created_at: parse_dt(&created_at)?,
        updated_at: parse_dt(&updated_at)?,
    })
}

fn row_to_system_config(row: &rusqlite::Row<'_>) -> rusqlite::Result<SystemConfig> {
    let provider_raw: String = row.get(0)?;
    let pgl_enabled: i64 = row.get(1)?;
    let client_ip_header: Option<String> = row.get(2)?;
    let client_country_header: Option<String> = row.get(3)?;
    let client_region_header: Option<String> = row.get(4)?;
    let origin_guard_enabled: i64 = row.get(5)?;
    let revision: i64 = row.get(6)?;
    let synced_revision: i64 = row.get(7)?;
    let updated_at: String = row.get(8)?;
    let provider: ProviderKey = provider_raw.parse().map_err(|e: String| {
        rusqlite::Error::InvalidParameterName(format!("invalid provider: {e}"))
    })?;
    Ok(SystemConfig {
        provider,
        pgl_headers_enabled: pgl_enabled != 0,
        client_ip_header,
        client_country_header,
        client_region_header,
        origin_guard_enabled: origin_guard_enabled != 0,
        revision,
        synced_revision,
        updated_at: parse_dt(&updated_at)?,
    })
}

fn row_to_tun(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tun> {
    let name: String = row.get(0)?;
    let token: Option<String> = row.get(1)?;
    let token_hash: Option<String> = row.get(2)?;
    let enabled: i32 = row.get(3)?;
    let online: i32 = row.get(4)?;
    let registered_at: Option<String> = row.get(5)?;
    let last_seen_at: Option<String> = row.get(6)?;
    let expires_at: Option<String> = row.get(7)?;
    let last_error: Option<String> = row.get(8)?;
    let last_error_kind: Option<String> = row.get(9)?;
    let last_error_at: Option<String> = row.get(10)?;
    let last_error_transport: Option<String> = row.get(11)?;
    Ok(Tun {
        name,
        token: if token.as_deref().unwrap_or("").is_empty() {
            None
        } else {
            token
        },
        token_hash: token_hash.filter(|h| !h.is_empty()),
        enabled: enabled != 0,
        online: online != 0,
        registered_at: registered_at.as_deref().and_then(parse_dt_opt),
        last_seen_at: last_seen_at.as_deref().and_then(parse_dt_opt),
        expires_at: expires_at.as_deref().and_then(parse_dt_opt),
        last_error,
        last_error_kind,
        last_error_at: last_error_at.as_deref().and_then(parse_dt_opt),
        last_error_transport,
    })
}

fn row_to_cert(row: &rusqlite::Row<'_>) -> rusqlite::Result<Cert> {
    let domain: String = row.get(0)?;
    let cert_file: String = row.get(1)?;
    let key_file: String = row.get(2)?;
    let expires_at: Option<String> = row.get(3)?;
    let created_at: String = row.get(4)?;
    let sans_json: String = row.get(5)?;
    let source: String = row.get(6)?;
    let acme_dns_provider: Option<String> = row.get(7)?;
    let acme_account_id: Option<String> = row.get(8)?;
    let issued_at: i64 = row.get(9)?;
    let status_raw: String = row.get(10)?;
    let started_at: Option<String> = row.get(11)?;
    let last_error: Option<String> = row.get(12)?;
    let next_retry_at: Option<String> = row.get(13)?;
    let error_class: Option<String> = row.get(14)?;
    let attempt_count: i64 = row.get(15)?;
    let order_url: Option<String> = row.get(16)?;
    let sans: Vec<String> = serde_json::from_str(&sans_json).unwrap_or_default();
    // Unknown statuses (downgrade artefact, manual SQL edit) fall back to
    // the conservative `Issued` default — the cert is still on disk, so
    // hiding it would be worse than showing it without a fresh badge.
    let status = status_raw
        .parse::<CertStatus>()
        .unwrap_or(CertStatus::Issued);
    Ok(Cert {
        domain,
        cert_file,
        key_file,
        expires_at: expires_at.as_deref().and_then(parse_dt_opt),
        created_at: parse_dt(&created_at)?,
        sans,
        source,
        acme_dns_provider,
        acme_account_id,
        issued_at,
        status,
        started_at: started_at.as_deref().and_then(parse_dt_opt),
        last_error,
        next_retry_at: next_retry_at.as_deref().and_then(parse_dt_opt),
        error_class: error_class.as_deref().and_then(CertErrorClass::parse),
        attempt_count: attempt_count.max(0) as u32,
        order_url,
    })
}

/// Map a `site_rate_limits` row to `(site_name, policy)`.
fn row_to_rate_limit_policy(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, RateLimitPolicy)> {
    let site_name: String = row.get(0)?;
    let enabled: i64 = row.get(1)?;
    let req_limit: i64 = row.get(2)?;
    let req_window_secs: i64 = row.get(3)?;
    let page_limit: i64 = row.get(4)?;
    let page_window_secs: i64 = row.get(5)?;
    let ip_capacity: i64 = row.get(6)?;
    let throttle_capacity: i64 = row.get(7)?;
    let throttle_secs: i64 = row.get(8)?;
    let custom_429_body: Option<String> = row.get(9)?;
    let custom_403_body: Option<String> = row.get(10)?;
    Ok((
        site_name,
        RateLimitPolicy {
            enabled: enabled != 0,
            req_limit: req_limit.max(0) as u32,
            req_window_secs: req_window_secs.max(0) as u64,
            page_limit: page_limit.max(0) as u32,
            page_window_secs: page_window_secs.max(0) as u64,
            ip_capacity: ip_capacity.max(0) as u32,
            throttle_capacity: throttle_capacity.max(0) as u32,
            throttle_secs: throttle_secs.max(0) as u64,
            // An empty body means "no custom page" — the built-in
            // default is served instead.
            custom_429_body: custom_429_body.filter(|b| !b.trim().is_empty()),
            custom_403_body: custom_403_body.filter(|b| !b.trim().is_empty()),
        },
    ))
}

/// Map an `ip_rules` row to an [`IpRule`].
fn row_to_ip_rule(row: &rusqlite::Row<'_>) -> rusqlite::Result<IpRule> {
    let id: String = row.get(0)?;
    let scope: String = row.get(1)?;
    let kind_raw: String = row.get(2)?;
    let cidr: String = row.get(3)?;
    let note: Option<String> = row.get(4)?;
    let created_at: String = row.get(5)?;
    let kind = RuleKind::parse(&kind_raw).ok_or_else(|| {
        rusqlite::Error::InvalidParameterName(format!("invalid ip_rules.kind: {kind_raw}"))
    })?;
    Ok(IpRule {
        id,
        scope,
        kind,
        cidr,
        note,
        created_at: parse_dt(&created_at)?,
    })
}

/// Map a `site_providers` row to a [`SiteProviderOverride`].
fn row_to_site_provider(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, SiteProviderOverride)> {
    let site_name: String = row.get(0)?;
    let provider_raw: Option<String> = row.get(1)?;
    let client_ip_header: Option<String> = row.get(2)?;
    let country_header: Option<String> = row.get(3)?;
    let region_header: Option<String> = row.get(4)?;
    let origin_guard_enabled: Option<i64> = row.get(5)?;
    let provider = match provider_raw {
        None => None,
        Some(raw) => Some(raw.parse::<ProviderKey>().map_err(|e: String| {
            rusqlite::Error::InvalidParameterName(format!("invalid site_providers.provider: {e}"))
        })?),
    };
    Ok((
        site_name,
        SiteProviderOverride {
            provider,
            client_ip_header: client_ip_header.filter(|h| !h.trim().is_empty()),
            country_header: country_header.filter(|h| !h.trim().is_empty()),
            region_header: region_header.filter(|h| !h.trim().is_empty()),
            origin_guard_enabled: origin_guard_enabled.map(|v| v != 0),
        },
    ))
}

/// Map a `provider_ip_lists` row to a [`ProviderIpList`].
fn row_to_provider_ip_list(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProviderIpList> {
    let provider_raw: String = row.get(0)?;
    let url: String = row.get(1)?;
    let cidrs: String = row.get(2)?;
    let fetched_at: String = row.get(3)?;
    let etag: Option<String> = row.get(4)?;
    let last_modified: Option<String> = row.get(5)?;
    let status: String = row.get(6)?;
    let last_error: Option<String> = row.get(7)?;
    let provider = provider_raw.parse::<ProviderKey>().map_err(|e: String| {
        rusqlite::Error::InvalidParameterName(format!("invalid provider_ip_lists.provider: {e}"))
    })?;
    Ok(ProviderIpList {
        provider,
        url,
        cidrs,
        fetched_at: parse_dt(&fetched_at)?,
        etag: etag.filter(|v| !v.is_empty()),
        last_modified: last_modified.filter(|v| !v.is_empty()),
        status,
        last_error: last_error.filter(|v| !v.is_empty()),
    })
}

fn parse_dt(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::from_str(s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn parse_dt_opt(s: &str) -> Option<DateTime<Utc>> {
    DateTime::from_str(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        DnsProvider, DnsProviderKind, Domain, HostMode, Site, SystemConfig, Tun, TunErrorKind,
    };

    fn make_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        // migrate() takes &mut, so we need a mutable binding here even
        // though we never mutate the binding itself after.
        let mut conn = conn;
        migrate(&mut conn).unwrap();
        conn
    }

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    /// The `api_config` table carries exactly the columns of the
    /// outbound dashboard channel (issue #262, R10).
    #[test]
    fn the_api_config_table_has_the_outbound_channel_columns() {
        let conn = make_conn();
        let mut stmt = conn.prepare("PRAGMA table_info(api_config)").unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            columns,
            vec!["id", "instance_id", "token", "dash_api", "updated_at"]
        );
    }

    /// The V16 migration keeps the instance id and drops the old
    /// token's hash (issue #262, R10 and R11).
    ///
    /// The old `token_hash` was a one-way hash: it cannot become the
    /// token again, so the migration leaves the token empty and the
    /// operator has to paste a new one into the "Dashboard" card.
    #[test]
    fn the_api_config_migration_keeps_the_instance_id_and_drops_the_hash() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::embedded_migrations::run_migrations_up_to(&mut conn, 15).unwrap();
        conn.execute(
            "INSERT INTO api_config
                 (id, instance_id, token_hash, dashboard_port, dashboard_ip, enabled, updated_at)
             VALUES (1, 'the-instance', 'deadbeef', 443, '10.0.0.1', 1, '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();

        crate::embedded_migrations::run_migrations_up_to(&mut conn, 16).unwrap();

        let row = get_api_config(&conn).unwrap().expect("the row survived");
        assert_eq!(row.instance_id, "the-instance");
        assert_eq!(row.token, "", "the old hash cannot become the token");
        assert_eq!(row.dash_api, "", "the dash API is set by the operator");
    }

    /// The per-site bot list round trips: what was written is what
    /// comes back (issue #131).
    #[test]
    fn site_rate_limit_bots_round_trip() {
        let conn = make_conn();
        let bots: BTreeSet<String> = ["gptbot".to_string(), "ccbot".to_string()]
            .into_iter()
            .collect();
        set_site_rate_limit_bots(&conn, "a", &bots).unwrap();

        assert_eq!(get_site_rate_limit_bots(&conn, "a").unwrap(), bots);
        let all = list_site_rate_limit_bots(&conn).unwrap();
        assert_eq!(all.get("a"), Some(&bots));
        // A site without a row has an empty list.
        assert_eq!(
            get_site_rate_limit_bots(&conn, "b").unwrap(),
            BTreeSet::new()
        );
        assert!(!all.contains_key("b"));
    }

    /// Saving the list replaces it — the old ids are gone, not merged.
    #[test]
    fn setting_the_bot_list_replaces_it() {
        let conn = make_conn();
        let first: BTreeSet<String> = ["gptbot".to_string()].into_iter().collect();
        set_site_rate_limit_bots(&conn, "a", &first).unwrap();
        let second: BTreeSet<String> = ["ccbot".to_string()].into_iter().collect();
        set_site_rate_limit_bots(&conn, "a", &second).unwrap();
        assert_eq!(get_site_rate_limit_bots(&conn, "a").unwrap(), second);

        // An empty list empties the site's list.
        set_site_rate_limit_bots(&conn, "a", &BTreeSet::new()).unwrap();
        assert!(get_site_rate_limit_bots(&conn, "a").unwrap().is_empty());
    }

    /// Deleting a site removes its bot list — a site recreated under
    /// the same name must not inherit the old list.
    #[test]
    fn deleting_a_site_removes_its_bot_list() {
        let conn = make_conn();
        upsert_site(
            &conn,
            &Site {
                name: "a".into(),
                backend: "http://127.0.0.1:8080".into(),
                enabled: true,
                created_at: dt("2026-01-01T00:00:00+00:00"),
                updated_at: dt("2026-01-01T00:00:00+00:00"),
                host_mode: HostMode::Passthrough,
                host_custom: None,
                domain_count: 0,
            },
        )
        .unwrap();
        let bots: BTreeSet<String> = ["gptbot".to_string()].into_iter().collect();
        set_site_rate_limit_bots(&conn, "a", &bots).unwrap();
        assert!(delete_site(&conn, "a").unwrap());
        assert!(get_site_rate_limit_bots(&conn, "a").unwrap().is_empty());
    }

    #[test]
    fn schema_applies_idempotently() {
        let mut conn = make_conn();
        // Calling migrate again should be a no-op (refinery skips applied migrations).
        migrate(&mut conn).unwrap();
    }

    #[test]
    fn schema_version_table_tracks_applied_migrations() {
        #[allow(unused_mut)]
        let mut conn = make_conn();
        // refinery creates a `refinery_schema_history` table — verify
        // it's there and lists V1..V15 as applied. (V2 merges
        // tokens into tun; V3 stores token as sha256; V4 adds the
        // ACME-lifecycle columns on `certs` for issue #45; V5 adds
        // next_retry_at / error_class / attempt_count / order_url for
        // the per-row backoff schedule; V6 adds per-domain challenge_kind
        // for issue #55; V7 adds the system_config singleton; V8 adds
        // the gateway-header configuration for issue #115; V9 adds the
        // per-site rate limits + IP rules for issue #117; V10 adds the
        // per-site provider configuration + origin guard for issue #122;
        // V11 adds the per-site known-bot rate-limit list for issue #131;
        // V12 adds the badbots_config singleton for issue #141; V13
        // drops the list-refresh-interval setting for issue #151; V14
        // rewrites the per-site bot list for the removed crawlers; V15
        // adds the api_config singleton for issue #185; V16 rewrites it
        // for the outbound dashboard channel of issue #262; V17 adds the
        // revision counters of the two global singletons for issue #273;
        // V18 adds the tun row's last connection error for issue #285.)
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM refinery_schema_history", [], |r| {
                r.get(0)
            })
            .expect("refinery_schema_history must exist after migrate()");
        assert_eq!(
            count, 18,
            "expected V1 + V2 + V3 + V4 + V5 + V6 + V7 + V8 + V9 + V10 + V11 + V12 + V13 + V14 + V15 + V16 + V17 + V18 to be applied"
        );

        // Verify V2 is recorded.
        let v2_present: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM refinery_schema_history WHERE version = 2",
                [],
                |r| r.get(0),
            )
            .expect("version column present");
        assert_eq!(v2_present, 1, "V2 (merge tokens into tun) must be applied");

        // Verify V4 is recorded.
        let v4_present: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM refinery_schema_history WHERE version = 4",
                [],
                |r| r.get(0),
            )
            .expect("version column present");
        assert_eq!(v4_present, 1, "V4 (cert status lifecycle) must be applied");
    }

    #[test]
    fn sha256_hex_is_lowercase_64_chars() {
        // Empty input is the well-known sha256("") — regression pin.
        assert_eq!(
            sha256_hex(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // sha256("abc") — well-known.
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Length + character-class invariant.
        let h = sha256_hex("anything");
        assert_eq!(h.len(), 64);
        assert!(
            h.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn backfill_populates_token_hash_for_legacy_rows() {
        // Simulate a v2 database with a tun whose `token` is cleartext
        // but `token_hash` is empty (the post-V3 starting state). The
        // backfill helper should compute sha256(token) and write it.
        let conn = make_conn();
        conn.execute(
            "INSERT INTO tun (name, token, enabled, online) VALUES (?1, ?2, 1, 0)",
            params!["legacy", "cleartext-credential"],
        )
        .unwrap();
        let n = backfill_tun_token_hashes(&conn).unwrap();
        assert_eq!(n, 1, "backfilled exactly the one legacy row");
        let stored: String = conn
            .query_row(
                "SELECT token_hash FROM tun WHERE name = 'legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, sha256_hex("cleartext-credential"));

        // Idempotent: a second call should skip the row because
        // `token_hash` is now non-empty.
        let n2 = backfill_tun_token_hashes(&conn).unwrap();
        assert_eq!(n2, 0, "no rows to backfill on second pass");
    }

    #[test]
    fn upsert_tun_populates_token_hash_from_cleartext() {
        // Inserting a tun via the public API must end up with a
        // matching token_hash even if the caller didn't set it.
        let conn = make_conn();
        upsert_tun(
            &conn,
            &Tun {
                name: "auto".into(),
                token: Some("caller-supplied".into()),
                token_hash: None,
                enabled: true,
                online: false,
                registered_at: None,
                last_seen_at: None,
                expires_at: None,
                last_error: None,
                last_error_kind: None,
                last_error_at: None,
                last_error_transport: None,
            },
        )
        .unwrap();
        let back = get_tun(&conn, "auto").unwrap().unwrap();
        assert_eq!(
            back.token_hash.as_deref(),
            Some(sha256_hex("caller-supplied").as_str())
        );
    }

    #[test]
    fn domains_v2_columns_exist_after_migrate() {
        // Regression: V1 (post-merge) must include the v2 columns on
        // `domains` (auto_issue, dns_provider) and the dns_providers
        // table. If a future refactor accidentally drops them, this
        // test catches it.
        #[allow(unused_mut)]
        let mut conn = make_conn();

        let mut stmt = conn
            .prepare("PRAGMA table_info(domains)")
            .expect("PRAGMA domains");
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            cols.contains(&"auto_issue".to_string()),
            "domains.auto_issue missing: {cols:?}"
        );
        assert!(
            cols.contains(&"dns_provider".to_string()),
            "domains.dns_provider missing: {cols:?}"
        );

        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='dns_providers'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "dns_providers table must exist post-migrate");
    }

    #[test]
    fn site_upsert_and_get() {
        let conn = make_conn();
        let s = Site {
            name: "app".into(),
            backend: "http://127.0.0.1:8080".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        };
        upsert_site(&conn, &s).unwrap();
        let back = get_site(&conn, "app").unwrap().unwrap();
        assert_eq!(back.name, s.name);
        assert_eq!(back.backend, s.backend);
        assert!(back.enabled);
    }

    #[test]
    fn site_upsert_overwrites() {
        let conn = make_conn();
        let s1 = Site {
            name: "app".into(),
            backend: "http://x:80".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        };
        upsert_site(&conn, &s1).unwrap();
        let s2 = Site {
            backend: "https://y:443".into(),
            updated_at: dt("2026-02-01T00:00:00+00:00"),
            ..s1.clone()
        };
        upsert_site(&conn, &s2).unwrap();
        let back = get_site(&conn, "app").unwrap().unwrap();
        assert_eq!(back.backend, "https://y:443");
        // created_at preserved
        assert_eq!(back.created_at, s1.created_at);
    }

    #[test]
    fn site_delete() {
        let conn = make_conn();
        let s = Site {
            name: "app".into(),
            backend: "http://x:80".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        };
        upsert_site(&conn, &s).unwrap();
        assert!(delete_site(&conn, "app").unwrap());
        assert!(!delete_site(&conn, "app").unwrap());
    }

    #[test]
    fn domain_upsert_and_list() {
        let conn = make_conn();
        let s = Site {
            name: "app".into(),
            backend: "http://x:80".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        };
        upsert_site(&conn, &s).unwrap();
        let d = Domain {
            domain: "app.example.com".into(),
            site_name: "app".into(),
            enabled: true,
            auto_issue: false,
            dns_provider: None,
            challenge_kind: None,
            created_at: dt("2026-01-01T00:00:00+00:00"),
        };
        upsert_domain(&conn, &d).unwrap();
        let list = list_domains(&conn).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].domain, "app.example.com");
    }

    #[test]
    fn domain_delete() {
        let conn = make_conn();
        let s = Site {
            name: "app".into(),
            backend: "http://x:80".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        };
        upsert_site(&conn, &s).unwrap();
        let d = Domain {
            domain: "app.example.com".into(),
            site_name: "app".into(),
            enabled: true,
            auto_issue: false,
            dns_provider: None,
            challenge_kind: None,
            created_at: dt("2026-01-01T00:00:00+00:00"),
        };
        upsert_domain(&conn, &d).unwrap();
        assert!(delete_domain(&conn, "app.example.com").unwrap());
        assert!(!delete_domain(&conn, "app.example.com").unwrap());
    }

    #[test]
    fn domain_challenge_kind_db_roundtrip_each_variant() {
        // Issue #55: V5 migration adds the `challenge_kind` column.
        // Each variant must round-trip cleanly through upsert +
        // get_domain + list_domains so the admin form value
        // survives a refresh. NULL is also exercised (the auto
        // default for pre-existing rows).
        let conn = make_conn();
        let s = Site {
            name: "app".into(),
            backend: "http://x:80".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        };
        upsert_site(&conn, &s).unwrap();

        let cases: Vec<(&str, Option<ChallengeKind>)> = vec![
            ("none.example.com", None),
            ("http.example.com", Some(ChallengeKind::Http01)),
            ("dns.example.com", Some(ChallengeKind::Dns01)),
            ("persist.example.com", Some(ChallengeKind::DnsPersist01)),
        ];
        for (i, (name, kind)) in cases.iter().enumerate() {
            let d = Domain {
                domain: name.to_string(),
                site_name: "app".into(),
                enabled: true,
                auto_issue: true,
                dns_provider: if i == 0 { None } else { Some("main-cf".into()) },
                challenge_kind: *kind,
                created_at: dt("2026-01-01T00:00:00+00:00"),
            };
            upsert_domain(&conn, &d).unwrap();
        }

        // list_domains path.
        let listed = list_domains(&conn).unwrap();
        assert_eq!(listed.len(), 4);
        for (name, expected) in &cases {
            let row = listed.iter().find(|d| d.domain == *name).expect("row");
            assert_eq!(
                &row.challenge_kind, expected,
                "challenge_kind mismatch for {name}"
            );
        }

        // get_domain path (separate code path that also parses the
        // column).
        for (name, expected) in &cases {
            let row = get_domain(&conn, name).unwrap().expect("row");
            assert_eq!(
                &row.challenge_kind, expected,
                "get_domain mismatch for {name}"
            );
        }
    }

    #[test]
    fn domain_challenge_kind_upsert_overwrites() {
        // Switching a domain from auto to explicit http-01 (and back)
        // must round-trip through ON CONFLICT(domain) DO UPDATE. The
        // UPSERT path is the only one operators can change a domain
        // after the initial save (there is no separate "update"
        // endpoint), so any bug here would silently lock the kind.
        let conn = make_conn();
        let s = Site {
            name: "app".into(),
            backend: "http://x:80".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        };
        upsert_site(&conn, &s).unwrap();

        let mut d = Domain {
            domain: "switch.example.com".into(),
            site_name: "app".into(),
            enabled: true,
            auto_issue: true,
            dns_provider: Some("main-cf".into()),
            challenge_kind: None,
            created_at: dt("2026-01-01T00:00:00+00:00"),
        };
        upsert_domain(&conn, &d).unwrap();
        d.challenge_kind = Some(ChallengeKind::Dns01);
        upsert_domain(&conn, &d).unwrap();
        assert_eq!(
            get_domain(&conn, "switch.example.com")
                .unwrap()
                .unwrap()
                .challenge_kind,
            Some(ChallengeKind::Dns01)
        );

        d.challenge_kind = Some(ChallengeKind::Http01);
        upsert_domain(&conn, &d).unwrap();
        assert_eq!(
            get_domain(&conn, "switch.example.com")
                .unwrap()
                .unwrap()
                .challenge_kind,
            Some(ChallengeKind::Http01)
        );

        // Back to auto.
        d.challenge_kind = None;
        upsert_domain(&conn, &d).unwrap();
        assert_eq!(
            get_domain(&conn, "switch.example.com")
                .unwrap()
                .unwrap()
                .challenge_kind,
            None
        );
    }

    #[test]
    fn tun_upsert_and_set_online() {
        let conn = make_conn();
        let t = Tun {
            name: "office".into(),
            token: Some("dev".into()),
            token_hash: None,
            enabled: true,
            online: false,
            registered_at: None,
            last_seen_at: None,
            expires_at: None,
            last_error: None,
            last_error_kind: None,
            last_error_at: None,
            last_error_transport: None,
        };
        upsert_tun(&conn, &t).unwrap();
        let back = get_tun(&conn, "office").unwrap().unwrap();
        assert!(!back.online);
        assert_eq!(back.token.as_deref(), Some("dev"));
        // V3: upsert populated token_hash from sha256(token).
        assert_eq!(back.token_hash.as_deref(), Some(sha256_hex("dev").as_str()));
        set_tun_online(&conn, "office", true).unwrap();
        let back = get_tun(&conn, "office").unwrap().unwrap();
        assert!(back.online);
    }

    #[test]
    fn auth_tun_match_and_mismatch() {
        let conn = make_conn();
        let t = Tun {
            name: "office".into(),
            token: Some("dev".into()),
            token_hash: None,
            enabled: true,
            online: false,
            registered_at: None,
            last_seen_at: None,
            expires_at: None,
            last_error: None,
            last_error_kind: None,
            last_error_at: None,
            last_error_transport: None,
        };
        upsert_tun(&conn, &t).unwrap();

        // Match → Some((enabled, _))
        let r = auth_tun(&conn, "office", "dev").unwrap();
        assert_eq!(r.map(|(e, _)| e), Some(true));

        // Wrong token → None
        assert!(auth_tun(&conn, "office", "wrong").unwrap().is_none());

        // Wrong name → None
        assert!(auth_tun(&conn, "nope", "dev").unwrap().is_none());
    }

    #[test]
    fn auth_tun_disabled_returns_none() {
        // If the admin explicitly disabled a tun, the WS server must
        // not authenticate against it even when the (name, token)
        // pair matches.
        let conn = make_conn();
        upsert_tun(
            &conn,
            &Tun {
                name: "office".into(),
                token: Some("dev".into()),
                token_hash: None,
                enabled: false,
                online: false,
                registered_at: None,
                last_seen_at: None,
                expires_at: None,
                last_error: None,
                last_error_kind: None,
                last_error_at: None,
                last_error_transport: None,
            },
        )
        .unwrap();
        // auth_tun is "row matches (name, token)" — caller's auth
        // check is then `row.enabled && not expired`. Verify the
        // matching row surfaces enabled=false so the caller can drop it.
        let (enabled, _) = auth_tun(&conn, "office", "dev").unwrap().unwrap();
        assert!(!enabled);
    }

    // ──────────────────────────────────────────────────────────────────
    // V18 — the tun row's last connection error (issue #285).
    // ──────────────────────────────────────────────────────────────────

    /// A tun row with no recorded error, enabled and with `token`.
    fn tun_row(name: &str, token: &str) -> Tun {
        Tun {
            name: name.into(),
            token: Some(token.into()),
            token_hash: None,
            enabled: true,
            online: false,
            registered_at: None,
            last_seen_at: None,
            expires_at: None,
            last_error: None,
            last_error_kind: None,
            last_error_at: None,
            last_error_transport: None,
        }
    }

    /// The V18 columns are there on a fresh database and read back as
    /// `None` (issue #285, R1).
    #[test]
    fn the_v18_migration_adds_the_last_error_columns() {
        let conn = make_conn();
        let mut stmt = conn.prepare("PRAGMA table_info(tun)").unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        for column in [
            "last_error",
            "last_error_kind",
            "last_error_at",
            "last_error_transport",
        ] {
            assert!(columns.iter().any(|c| c == column), "{column}: {columns:?}");
        }

        upsert_tun(&conn, &tun_row("office", "dev")).unwrap();
        let back = get_tun(&conn, "office").unwrap().unwrap();
        assert_eq!(back.last_error, None);
        assert_eq!(back.last_error_kind, None);
        assert_eq!(back.last_error_at, None);
        assert_eq!(back.last_error_transport, None);
    }

    /// A database built at V17 upgrades in place: the four columns
    /// arrive, the row keeps its content, and the error reads as "none"
    /// (issue #285, R1).
    #[test]
    fn the_v18_migration_upgrades_an_existing_row() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::embedded_migrations::run_migrations_up_to(&mut conn, 17).unwrap();
        conn.execute(
            "INSERT INTO tun (name, token, token_hash, enabled, online) VALUES ('office', 'dev', ?, 1, 1)",
            params![sha256_hex("dev")],
        )
        .unwrap();

        crate::embedded_migrations::run_migrations_up_to(&mut conn, 18).unwrap();

        let back = get_tun(&conn, "office").unwrap().expect("the row survived");
        assert_eq!(back.token.as_deref(), Some("dev"));
        assert!(back.online);
        assert_eq!(back.last_error, None);
        assert_eq!(back.last_error_kind, None);
    }

    /// Rotating a tun's token through the admin's write path leaves the
    /// recorded error alone (issue #285, R2).
    ///
    /// The admin reads the whole row, changes a field and hands it to
    /// `upsert_tun` — so `upsert_tun` must not write the four columns,
    /// or every edit would blank the operator's only clue.
    #[test]
    fn admin_tun_update_keeps_the_recorded_error() {
        let conn = make_conn();
        upsert_tun(&conn, &tun_row("office", "old-token")).unwrap();
        assert!(
            set_tun_last_error(
                &conn,
                "office",
                TunErrorKind::TokenMismatch,
                "the tunnel node presented a token that does not match the stored one",
                "quic",
            )
            .unwrap()
        );
        let recorded = get_tun(&conn, "office").unwrap().unwrap();

        // What `routes::tun::mutate::handle_update` does: read the row,
        // rotate the token, write it back.
        let mut tun = get_tun(&conn, "office").unwrap().unwrap();
        tun.token = Some("new-token".into());
        tun.token_hash = None;
        upsert_tun(&conn, &tun).unwrap();

        let back = get_tun(&conn, "office").unwrap().unwrap();
        assert_eq!(
            back.token_hash.as_deref(),
            Some(sha256_hex("new-token").as_str())
        );
        assert_eq!(back.last_error, recorded.last_error);
        assert_eq!(back.last_error_kind.as_deref(), Some("token_mismatch"));
        assert_eq!(back.last_error_at, recorded.last_error_at);
        assert_eq!(back.last_error_transport.as_deref(), Some("quic"));
    }

    /// An attempt against a name the table does not hold adds no row
    /// (issue #285, R3).
    #[test]
    fn unknown_tun_name_writes_no_error_row() {
        let conn = make_conn();
        upsert_tun(&conn, &tun_row("office", "dev")).unwrap();

        let updated = set_tun_last_error(
            &conn,
            "ghost",
            TunErrorKind::TokenMismatch,
            "whatever",
            "tcp",
        )
        .unwrap();

        assert!(!updated, "there is no row to update");
        assert_eq!(list_tuns(&conn).unwrap().len(), 1);
        assert!(!tun_exists(&conn, "ghost").unwrap());
    }

    /// The stored kind is the closed set's own spelling, verbatim
    /// (issue #285, R4).
    #[test]
    fn set_tun_last_error_stores_each_kind_verbatim() {
        let conn = make_conn();
        upsert_tun(&conn, &tun_row("office", "dev")).unwrap();

        for kind in TunErrorKind::ALL {
            assert!(
                set_tun_last_error(&conn, "office", kind, "the reason", "tcp").unwrap(),
                "{kind} must reach the row"
            );
            let back = get_tun(&conn, "office").unwrap().unwrap();
            assert_eq!(back.last_error_kind.as_deref(), Some(kind.as_str()));
            assert_eq!(back.last_error.as_deref(), Some("the reason"));
            assert_eq!(back.last_error_transport.as_deref(), Some("tcp"));
            assert!(back.last_error_at.is_some(), "{kind} must carry a time");
        }
        assert_eq!(TunErrorKind::ALL.len(), 5, "the set is closed");
    }

    /// Clearing forgets all four columns (issue #285, R9).
    #[test]
    fn clear_tun_last_error_forgets_the_four_columns() {
        let conn = make_conn();
        upsert_tun(&conn, &tun_row("office", "dev")).unwrap();
        set_tun_last_error(
            &conn,
            "office",
            TunErrorKind::Expired,
            "the tunnel node's token has expired",
            "quic",
        )
        .unwrap();

        assert!(clear_tun_last_error(&conn, "office").unwrap());

        let back = get_tun(&conn, "office").unwrap().unwrap();
        assert_eq!(back.last_error, None);
        assert_eq!(back.last_error_kind, None);
        assert_eq!(back.last_error_at, None);
        assert_eq!(back.last_error_transport, None);
        // A row that never failed is not an error.
        assert!(!clear_tun_last_error(&conn, "ghost").unwrap());
    }

    /// A generation that starts owns no session, so every tun is
    /// offline (issue #285, R10).
    #[test]
    fn mark_all_tuns_offline_resets_every_row() {
        let conn = make_conn();
        upsert_tun(&conn, &tun_row("office", "dev")).unwrap();
        upsert_tun(&conn, &tun_row("branch", "dev")).unwrap();
        set_tun_online(&conn, "office", true).unwrap();
        set_tun_online(&conn, "branch", true).unwrap();

        assert_eq!(mark_all_tuns_offline(&conn).unwrap(), 2);

        for tun in list_tuns(&conn).unwrap() {
            assert!(!tun.online, "{} is still online", tun.name);
        }
        // Nothing to reset is not an error.
        assert_eq!(mark_all_tuns_offline(&conn).unwrap(), 0);
    }

    /// `tun_auth_state` says *why* a credential was refused, and agrees
    /// with `auth_tun` on every answer the tun is given (issue #285, R5).
    #[test]
    fn tun_auth_state_names_the_reason_and_matches_auth_tun() {
        let conn = make_conn();
        let mut tun = tun_row("office", "dev");
        tun.expires_at = Some(dt("2000-01-01T00:00:00+00:00"));
        upsert_tun(&conn, &tun).unwrap();

        // Wrong token: `auth_tun` finds nothing, the state says why.
        assert!(auth_tun(&conn, "office", "wrong").unwrap().is_none());
        assert_eq!(
            tun_auth_state(&conn, "office", "wrong").unwrap(),
            TunAuthState::TokenMismatch
        );

        // Right token, expired.
        assert!(auth_tun(&conn, "office", "dev").unwrap().is_some());
        assert_eq!(
            tun_auth_state(&conn, "office", "dev").unwrap(),
            TunAuthState::Expired
        );

        // A name nobody registered.
        assert!(auth_tun(&conn, "ghost", "dev").unwrap().is_none());
        assert_eq!(
            tun_auth_state(&conn, "ghost", "dev").unwrap(),
            TunAuthState::UnknownName
        );

        // Disabled, and not expired any more.
        let mut tun = tun_row("office", "dev");
        tun.enabled = false;
        upsert_tun(&conn, &tun).unwrap();
        assert_eq!(
            tun_auth_state(&conn, "office", "dev").unwrap(),
            TunAuthState::Disabled
        );

        let mut tun = tun_row("office", "dev");
        tun.expires_at = Some(dt("2999-01-01T00:00:00+00:00"));
        upsert_tun(&conn, &tun).unwrap();
        assert_eq!(
            tun_auth_state(&conn, "office", "dev").unwrap(),
            TunAuthState::Authenticated
        );
    }

    #[test]
    fn cert_upsert_and_list() {
        let conn = make_conn();
        let c = Cert {
            domain: "example.com".into(),
            cert_file: "/etc/ssl/example.com.crt".into(),
            key_file: "/etc/ssl/example.com.key".into(),
            expires_at: Some(dt("2026-12-31T00:00:00+00:00")),
            created_at: dt("2026-01-01T00:00:00+00:00"),
            sans: vec!["example.com".into(), "www.example.com".into()],
            source: "manual".into(),
            acme_dns_provider: None,
            acme_account_id: None,
            issued_at: 0,
            status: CertStatus::Issued,
            started_at: None,
            last_error: None,
            next_retry_at: None,
            error_class: None,
            attempt_count: 0,
            order_url: None,
        };
        upsert_cert(&conn, &c).unwrap();
        let list = list_certs(&conn).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].sans, vec!["example.com", "www.example.com"]);
        assert_eq!(list[0].status, CertStatus::Issued);
        assert!(list[0].started_at.is_none());
        assert!(list[0].last_error.is_none());
        assert!(list[0].next_retry_at.is_none());
        assert!(list[0].error_class.is_none());
        assert_eq!(list[0].attempt_count, 0);
        assert!(delete_cert(&conn, "example.com").unwrap());
    }

    // ──────────────────────────────────────────────────────────────────
    // V4 — cert status lifecycle helpers (issue #45).
    // ──────────────────────────────────────────────────────────────────

    fn make_cert(domain: &str, status: CertStatus, last_error: Option<&str>) -> Cert {
        Cert {
            domain: domain.into(),
            cert_file: format!("/blob/{}", domain),
            key_file: format!("/blob/{}", domain),
            expires_at: None,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            sans: vec![domain.into()],
            source: "acme".into(),
            acme_dns_provider: None,
            acme_account_id: None,
            issued_at: 0,
            status,
            started_at: None,
            last_error: last_error.map(String::from),
            next_retry_at: None,
            error_class: None,
            attempt_count: 0,
            order_url: None,
        }
    }

    #[test]
    fn cert_status_defaults_to_issued_for_legacy_rows() {
        // A row inserted before V4 carried no `status` column. V4's
        // `DEFAULT 'issued'` should leave that row valid and visible.
        let conn = make_conn();
        conn.execute(
            "INSERT INTO certs (domain, cert_file, key_file, created_at, sans, source, issued_at)
             VALUES (?1, ?2, ?3, ?4, '[]', 'manual', 0)",
            params![
                "legacy.example.com",
                "/blob/legacy.example.com",
                "/blob/legacy.example.com",
                "2026-01-01T00:00:00+00:00",
            ],
        )
        .unwrap();
        let list = list_certs(&conn).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].status, CertStatus::Issued);
        assert!(list[0].last_error.is_none());
    }

    #[test]
    fn set_cert_status_atomic_updates_existing_row() {
        let conn = make_conn();
        upsert_cert(
            &conn,
            &make_cert("a.example.com", CertStatus::Pending, None),
        )
        .unwrap();
        let updated = set_cert_status_atomic(
            &conn,
            "a.example.com",
            CertStatus::Issuing,
            None,
            Some(dt("2026-06-01T00:00:00+00:00")),
        )
        .unwrap();
        assert!(updated);
        let c = get_cert(&conn, "a.example.com").unwrap().unwrap();
        assert_eq!(c.status, CertStatus::Issuing);
        assert_eq!(c.started_at, Some(dt("2026-06-01T00:00:00+00:00")));
        assert!(c.last_error.is_none());

        // Transition to Failed — last_error captured, started_at preserved
        // (None means "don't touch").
        let updated = set_cert_status_atomic(
            &conn,
            "a.example.com",
            CertStatus::Failed,
            Some("boom"),
            None,
        )
        .unwrap();
        assert!(updated);
        let c = get_cert(&conn, "a.example.com").unwrap().unwrap();
        assert_eq!(c.status, CertStatus::Failed);
        assert_eq!(c.last_error.as_deref(), Some("boom"));
        assert_eq!(c.started_at, Some(dt("2026-06-01T00:00:00+00:00")));

        // Transition to Issued clears last_error.
        let updated =
            set_cert_status_atomic(&conn, "a.example.com", CertStatus::Issued, None, None).unwrap();
        assert!(updated);
        let c = get_cert(&conn, "a.example.com").unwrap().unwrap();
        assert_eq!(c.status, CertStatus::Issued);
        assert!(c.last_error.is_none());
    }

    #[test]
    fn set_cert_status_atomic_returns_false_for_missing_row() {
        let conn = make_conn();
        let updated =
            set_cert_status_atomic(&conn, "ghost.example.com", CertStatus::Failed, None, None)
                .unwrap();
        assert!(!updated);
    }

    #[test]
    fn list_certs_by_status_returns_only_matching_rows() {
        let conn = make_conn();
        upsert_cert(
            &conn,
            &make_cert("a.example.com", CertStatus::Pending, None),
        )
        .unwrap();
        upsert_cert(
            &conn,
            &make_cert("b.example.com", CertStatus::Failed, Some("err")),
        )
        .unwrap();
        upsert_cert(&conn, &make_cert("c.example.com", CertStatus::Issued, None)).unwrap();

        let only_failed = list_certs_by_status(&conn, &[CertStatus::Failed]).unwrap();
        assert_eq!(only_failed.len(), 1);
        assert_eq!(only_failed[0].domain, "b.example.com");

        let in_flight =
            list_certs_by_status(&conn, &[CertStatus::Pending, CertStatus::Issuing]).unwrap();
        assert_eq!(in_flight.len(), 1);
        assert_eq!(in_flight[0].domain, "a.example.com");

        // Empty status list → empty result (caller's responsibility to
        // use list_certs() for the unfiltered case).
        let empty = list_certs_by_status(&conn, &[]).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn count_certs_by_status_includes_zero_buckets() {
        let conn = make_conn();
        upsert_cert(
            &conn,
            &make_cert("a.example.com", CertStatus::Pending, None),
        )
        .unwrap();
        upsert_cert(
            &conn,
            &make_cert("b.example.com", CertStatus::Failed, Some("err")),
        )
        .unwrap();
        upsert_cert(&conn, &make_cert("c.example.com", CertStatus::Issued, None)).unwrap();
        upsert_cert(&conn, &make_cert("d.example.com", CertStatus::Issued, None)).unwrap();

        let counts = count_certs_by_status(&conn).unwrap();
        // Every variant present, including the zero-valued ones.
        // (V5 added `RateLimited` and `Permanent` to the CertStatus
        // enum, so the count goes from 5 to 7.)
        assert_eq!(counts.len(), 7);
        assert_eq!(counts[&CertStatus::Pending], 1);
        assert_eq!(counts[&CertStatus::Issuing], 0);
        assert_eq!(counts[&CertStatus::Issued], 2);
        assert_eq!(counts[&CertStatus::Failed], 1);
        assert_eq!(counts[&CertStatus::Skipped], 0);
        assert_eq!(counts[&CertStatus::RateLimited], 0);
        assert_eq!(counts[&CertStatus::Permanent], 0);
    }

    #[test]
    fn ensure_pending_cert_row_inserts_when_missing() {
        let conn = make_conn();
        let dir = std::path::Path::new("/tmp/certs");
        let inserted = ensure_pending_cert_row(&conn, "new.example.com", dir).unwrap();
        assert!(inserted);
        let c = get_cert(&conn, "new.example.com").unwrap().unwrap();
        assert_eq!(c.status, CertStatus::Pending);
        assert!(c.started_at.is_some());
        assert!(c.last_error.is_none());
        assert_eq!(c.source, "acme");
        // Placeholder blob path follows CertManager::resolve_cert's
        // host-named convention so the row's path matches the eventual
        // ACME-written blob.
        assert!(c.cert_file.ends_with("/new.example.com"));
        assert_eq!(c.cert_file, c.key_file);
    }

    #[test]
    fn ensure_pending_cert_row_preserves_existing_history() {
        let conn = make_conn();
        let dir = std::path::Path::new("/tmp/certs");
        // Pre-existing Failed row: must NOT be overwritten back to
        // Pending — the operator needs to see the failure history.
        upsert_cert(
            &conn,
            &make_cert("old.example.com", CertStatus::Failed, Some("boom")),
        )
        .unwrap();
        let inserted = ensure_pending_cert_row(&conn, "old.example.com", dir).unwrap();
        assert!(!inserted, "second call must be a no-op");
        let c = get_cert(&conn, "old.example.com").unwrap().unwrap();
        assert_eq!(c.status, CertStatus::Failed);
        assert_eq!(c.last_error.as_deref(), Some("boom"));
    }

    #[test]
    fn recover_stuck_issuing_demotes_old_rows_only() {
        // The startup watchdog must sweep rows whose Issuing transition
        // happened long ago (process restart / OOM / panic), but leave
        // recent rows alone — a fresh restart on a still-running ACME
        // call would otherwise stomp on an in-flight issuance.
        let conn = make_conn();
        // Stale row: started_at well past the 10-minute window.
        let mut stale = make_cert("stale.example.com", CertStatus::Issuing, None);
        stale.started_at = Some(dt("2026-01-01T00:00:00+00:00"));
        upsert_cert(&conn, &stale).unwrap();
        // Recent row: started_at "now" — should NOT be touched.
        let mut recent = make_cert("recent.example.com", CertStatus::Issuing, None);
        recent.started_at = Some(chrono::Utc::now());
        upsert_cert(&conn, &recent).unwrap();
        // Unrelated row in a different status — never touched regardless.
        upsert_cert(
            &conn,
            &make_cert("ok.example.com", CertStatus::Issued, None),
        )
        .unwrap();

        let swept = recover_stuck_issuing_rows(&conn, chrono::Duration::minutes(10)).unwrap();
        assert_eq!(swept, vec!["stale.example.com".to_string()]);

        let stale_after = get_cert(&conn, "stale.example.com").unwrap().unwrap();
        assert_eq!(stale_after.status, CertStatus::Failed);
        assert_eq!(
            stale_after.last_error.as_deref(),
            Some("issuance interrupted (process restart or timeout)")
        );
        let recent_after = get_cert(&conn, "recent.example.com").unwrap().unwrap();
        assert_eq!(recent_after.status, CertStatus::Issuing);
        let ok_after = get_cert(&conn, "ok.example.com").unwrap().unwrap();
        assert_eq!(ok_after.status, CertStatus::Issued);
    }

    #[test]
    fn recover_stuck_issuing_skips_null_started_at() {
        // Rows poked directly into the DB without `started_at` (e.g. a
        // manual SQL repair) must NOT be swept — we can't tell whether
        // they're old or new. Operator can still hit Retry.
        let conn = make_conn();
        let mut row = make_cert("nullstart.example.com", CertStatus::Issuing, None);
        row.started_at = None;
        upsert_cert(&conn, &row).unwrap();
        let swept = recover_stuck_issuing_rows(&conn, chrono::Duration::seconds(0)).unwrap();
        assert!(swept.is_empty(), "NULL started_at must be left alone");
        let after = get_cert(&conn, "nullstart.example.com").unwrap().unwrap();
        assert_eq!(after.status, CertStatus::Issuing);
    }

    #[test]
    fn domain_with_auto_issue_and_dns_provider() {
        let conn = make_conn();
        upsert_site(
            &conn,
            &Site {
                name: "app".into(),
                backend: "http://x:80".into(),
                enabled: true,
                created_at: dt("2026-01-01T00:00:00+00:00"),
                updated_at: dt("2026-01-01T00:00:00+00:00"),
                host_mode: HostMode::Passthrough,
                host_custom: None,
                domain_count: 0,
            },
        )
        .unwrap();
        upsert_domain(
            &conn,
            &Domain {
                domain: "*.example.com".into(),
                site_name: "app".into(),
                enabled: true,
                auto_issue: true,
                dns_provider: Some("main-cf".into()),
                challenge_kind: None,
                created_at: dt("2026-01-01T00:00:00+00:00"),
            },
        )
        .unwrap();
        let d = list_domains(&conn).unwrap();
        assert_eq!(d.len(), 1);
        assert!(d[0].auto_issue);
        assert_eq!(d[0].dns_provider.as_deref(), Some("main-cf"));
    }

    #[test]
    fn domain_default_auto_issue_is_false() {
        let conn = make_conn();
        upsert_site(
            &conn,
            &Site {
                name: "app".into(),
                backend: "http://x:80".into(),
                enabled: true,
                created_at: dt("2026-01-01T00:00:00+00:00"),
                updated_at: dt("2026-01-01T00:00:00+00:00"),
                host_mode: HostMode::Passthrough,
                host_custom: None,
                domain_count: 0,
            },
        )
        .unwrap();
        // Insert without specifying auto_issue/dns_provider.
        upsert_domain(
            &conn,
            &Domain {
                domain: "foo.example.com".into(),
                site_name: "app".into(),
                enabled: true,
                auto_issue: false,
                dns_provider: None,
                challenge_kind: None,
                created_at: dt("2026-01-01T00:00:00+00:00"),
            },
        )
        .unwrap();
        let d = list_domains(&conn).unwrap();
        assert!(!d[0].auto_issue);
        assert!(d[0].dns_provider.is_none());
    }

    #[test]
    fn dns_provider_upsert_and_list() {
        let conn = make_conn();
        let p = DnsProvider {
            name: "main-cf".into(),
            kind: DnsProviderKind::Cloudflare,
            enabled: true,
            config: r#"{"api_token":"abc"}"#.into(),
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
        };
        upsert_dns_provider(&conn, &p).unwrap();
        let back = get_dns_provider(&conn, "main-cf").unwrap().unwrap();
        assert_eq!(back.kind, DnsProviderKind::Cloudflare);
        assert_eq!(back.config, r#"{"api_token":"abc"}"#);
        let list = list_dns_providers(&conn).unwrap();
        assert_eq!(list.len(), 1);

        // Update kind + config.
        let mut p2 = p.clone();
        p2.kind = DnsProviderKind::Aliyun;
        p2.config = r#"{"access_key_id":"x","access_key_secret":"y"}"#.into();
        p2.updated_at = dt("2026-02-01T00:00:00+00:00");
        upsert_dns_provider(&conn, &p2).unwrap();
        let back = get_dns_provider(&conn, "main-cf").unwrap().unwrap();
        assert_eq!(back.kind, DnsProviderKind::Aliyun);
        assert_eq!(back.updated_at, dt("2026-02-01T00:00:00+00:00"));
        // created_at preserved.
        assert_eq!(back.created_at, dt("2026-01-01T00:00:00+00:00"));
    }

    #[test]
    fn dns_provider_delete() {
        let conn = make_conn();
        let p = DnsProvider {
            name: "main-cf".into(),
            kind: DnsProviderKind::Cloudflare,
            enabled: true,
            config: "{}".into(),
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
        };
        upsert_dns_provider(&conn, &p).unwrap();
        assert!(delete_dns_provider(&conn, "main-cf").unwrap());
        assert!(!delete_dns_provider(&conn, "main-cf").unwrap());
    }

    #[test]
    fn system_config_seeded_after_migrate() {
        // V7 must INSERT the default row as part of the migration,
        // so a fresh DB never sees `QueryReturnedNoRows` from
        // `get_system_config` (the App::new/reload_indexes fallback
        // path exists for defensive coverage but should not fire
        // in practice).
        //
        // The default row carries provider='direct' and the
        // gateway-header knobs keep their documented defaults: the
        // `P-*` headers are enabled, `client_ip_header` holds the
        // value V8 migrated over from the old `trusted_headers`
        // list, and the two geo keys are unset.
        let conn = make_conn();
        let cfg = get_system_config(&conn).expect("system_config row exists post-V7");
        assert_eq!(cfg.provider, ProviderKey::Direct);
        assert!(
            !cfg.origin_guard_enabled,
            "the origin guard must be off by default"
        );
        assert!(
            cfg.pgl_headers_enabled,
            "the P-* gateway headers must be enabled by default"
        );
        // V8 copies the first entry of the old `trusted_headers`
        // list into `client_ip_header`, seeding `X-Real-IP` when
        // the list was empty. That keeps the pre-migration
        // behaviour of `custom_lb` mode (which read `X-Real-IP`
        // when no list was configured) intact across the upgrade.
        assert_eq!(
            cfg.client_ip_header.as_deref(),
            Some("X-Real-IP"),
            "V8 must seed client_ip_header from the old trusted_headers list"
        );
        assert_eq!(
            cfg.client_country_header, None,
            "default client_country_header must be unset"
        );
        assert_eq!(
            cfg.client_region_header, None,
            "default client_region_header must be unset"
        );
    }

    /// V17 adds the two version counters to both global singletons
    /// (issue #273).
    ///
    /// The seeded rows read `revision = 1` — the row is the first
    /// version of itself — and `synced_revision = 0`, which means
    /// "never synchronised with the dashboard". The two differ, so an
    /// upgraded node tells the dashboard to push its desired state
    /// once.
    #[test]
    fn the_v17_migration_adds_the_revision_counters() {
        for table in ["system_config", "badbots_config"] {
            let conn = make_conn();
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .expect("the table is readable");
            let columns: Vec<String> = stmt
                .query_map([], |row| row.get(1))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(
                columns.iter().any(|c| c == "revision"),
                "{table} must carry the revision column: {columns:?}"
            );
            assert!(
                columns.iter().any(|c| c == "synced_revision"),
                "{table} must carry the synced_revision column: {columns:?}"
            );
        }

        let conn = make_conn();
        let cfg = get_system_config(&conn).expect("the system_config row exists");
        assert_eq!(cfg.revision, 1);
        assert_eq!(cfg.synced_revision, 0);

        let badbots = get_badbots_config(&conn).expect("the badbots_config row exists");
        assert_eq!(badbots.revision, 1);
        assert_eq!(badbots.synced_revision, 0);
    }

    /// The V17 migration upgrades a database that already carries the
    /// two rows (issue #273, R17).
    ///
    /// The rows keep their content and read `revision = 1` /
    /// `synced_revision = 0` — "never synchronised" — so an upgraded
    /// node tells the dashboard to push its desired state once.
    #[test]
    fn the_v17_migration_upgrades_an_existing_row() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::embedded_migrations::run_migrations_up_to(&mut conn, 16).unwrap();
        conn.execute(
            "UPDATE system_config SET provider = 'cloudflare' WHERE id = 1",
            [],
        )
        .unwrap();

        crate::embedded_migrations::run_migrations_up_to(&mut conn, 17).unwrap();

        let cfg = get_system_config(&conn).expect("the row survived");
        assert_eq!(cfg.provider, ProviderKey::Cloudflare);
        assert_eq!(cfg.revision, 1);
        assert_eq!(cfg.synced_revision, 0);

        let badbots = get_badbots_config(&conn).expect("the row survived");
        assert_eq!(badbots.revision, 1);
        assert_eq!(badbots.synced_revision, 0);
    }

    /// A write that changes nothing does not move the revision
    /// (issue #273, R7).
    ///
    /// The `updated_at` timestamp and the two counters are not
    /// content: a write that re-states the same configuration leaves
    /// the revision alone, so the dashboard's "has this drifted?"
    /// question is not answered by a no-op write.
    #[test]
    fn a_write_that_changes_nothing_leaves_the_revision_alone() {
        let conn = make_conn();
        let stored = get_system_config(&conn).unwrap();
        let mut same = stored.clone();
        same.updated_at = dt("2026-05-01T00:00:00Z");
        let written = update_system_config(&conn, &same, ConfigWriteSource::Admin).unwrap();
        assert_eq!(
            written.revision, stored.revision,
            "the revision must not move when the content does not change"
        );
        assert_eq!(written.synced_revision, stored.synced_revision);
    }

    /// A local write after a dashboard write leaves the row drifted
    /// (issue #273, R9).
    ///
    /// The dashboard's write marks the row as synchronised; a local
    /// change moves the revision but not the sync counter, so the two
    /// differ and the dashboard can see that it has to push again.
    #[test]
    fn a_local_write_makes_the_row_drift() {
        let conn = make_conn();
        let mut cfg = get_system_config(&conn).unwrap();
        cfg.provider = ProviderKey::Cloudflare;
        let pushed = update_system_config(&conn, &cfg, ConfigWriteSource::Dashboard).unwrap();
        assert_eq!(pushed.revision, pushed.synced_revision);
        assert_eq!(
            pushed.revision, 2,
            "the content changed, so the revision moved"
        );

        let mut local = pushed.clone();
        local.provider = ProviderKey::CustomLb;
        local.updated_at = dt("2026-05-02T00:00:00Z");
        let drifted = update_system_config(&conn, &local, ConfigWriteSource::Admin).unwrap();
        assert_eq!(drifted.revision, 3);
        assert_eq!(
            drifted.synced_revision, pushed.synced_revision,
            "a local write must not move the sync counter"
        );
        assert_ne!(drifted.revision, drifted.synced_revision);
    }

    /// A dashboard write aligns the sync counter even when the content
    /// did not change (issue #273, R8).
    ///
    /// The dashboard's push is the desired state — re-stating it is
    /// still a synchronisation, so the row counts as clean afterwards.
    #[test]
    fn a_dashboard_write_aligns_the_sync_counter_even_without_a_change() {
        let conn = make_conn();
        let mut cfg = get_system_config(&conn).unwrap();
        cfg.provider = ProviderKey::Cloudflare;
        let pushed = update_system_config(&conn, &cfg, ConfigWriteSource::Dashboard).unwrap();
        assert_eq!(pushed.revision, 2);
        assert_eq!(pushed.synced_revision, 2);

        // The same content again — the revision stays, the row is
        // clean.
        let mut same = pushed.clone();
        same.updated_at = dt("2026-05-03T00:00:00Z");
        let again = update_system_config(&conn, &same, ConfigWriteSource::Dashboard).unwrap();
        assert_eq!(again.revision, 2, "the content did not change");
        assert_eq!(again.synced_revision, 2, "the row is synchronised");
        assert_eq!(again.revision, again.synced_revision);
    }

    /// A corrupt row fails the write loudly (issue #273).
    ///
    /// A row the read cannot parse is a corrupt row, not a missing
    /// one: the write must fail instead of resetting the counters to
    /// 1 / 0 and overwriting the evidence. The enum columns carry a
    /// CHECK constraint, so the timestamp is the field a hand-edited
    /// row can break.
    #[test]
    fn a_corrupt_row_fails_the_write_instead_of_resetting_the_counters() {
        let conn = make_conn();
        conn.execute(
            "UPDATE system_config SET updated_at = 'not a timestamp' WHERE id = 1",
            [],
        )
        .unwrap();
        let cfg = SystemConfig {
            provider: ProviderKey::Cloudflare,
            pgl_headers_enabled: true,
            client_ip_header: None,
            client_country_header: None,
            client_region_header: None,
            origin_guard_enabled: false,
            revision: 0,
            synced_revision: 0,
            updated_at: dt("2026-05-06T00:00:00Z"),
        };
        let err = update_system_config(&conn, &cfg, ConfigWriteSource::Admin)
            .expect_err("the corrupt row must fail the write");
        assert!(
            err.to_string().contains("invalid"),
            "the read error must surface: {err}"
        );
        // The row is untouched — the counters did not move.
        let (provider, updated_at): (String, String) = conn
            .query_row(
                "SELECT provider, updated_at FROM system_config WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(provider, "direct", "the corrupt row must survive");
        assert_eq!(updated_at, "not a timestamp");
    }

    /// A row that is gone is written back.
    ///
    /// The operator's recovery path after a manual `DELETE FROM
    /// system_config` is to save the form again — the write has to
    /// land, and the row it re-creates has never been synchronised.
    #[test]
    fn a_deleted_row_is_written_back() {
        let conn = make_conn();
        conn.execute("DELETE FROM system_config WHERE id = 1", [])
            .unwrap();
        let cfg = SystemConfig {
            provider: ProviderKey::Cloudflare,
            pgl_headers_enabled: true,
            client_ip_header: None,
            client_country_header: None,
            client_region_header: None,
            origin_guard_enabled: false,
            revision: 0,
            synced_revision: 0,
            updated_at: dt("2026-05-05T00:00:00Z"),
        };
        let written = update_system_config(&conn, &cfg, ConfigWriteSource::Admin).unwrap();
        assert_eq!(written.revision, 1);
        assert_eq!(written.synced_revision, 0);
        let back = get_system_config(&conn).expect("the row is back");
        assert_eq!(back.provider, ProviderKey::Cloudflare);
        assert_eq!(back, written);
    }

    /// A local credential rotation survives the next dashboard push
    /// (issue #273, R3).
    ///
    /// The credential is the one field the dashboard cannot read back,
    /// so a key the operator rotated locally survives every sync: the
    /// counters go back to "in sync" while the row still holds a key
    /// the dashboard never sent. That is why the wording says "the
    /// fields the dashboard manages".
    #[test]
    fn a_local_credential_rotation_survives_the_next_dashboard_push() {
        let conn = make_conn();
        let mut cfg = get_badbots_config(&conn).unwrap();
        cfg.abuseipdb_api_key = Some("key-1".into());
        let pushed = update_badbots_config(&conn, &cfg, ConfigWriteSource::Dashboard).unwrap();
        assert_eq!(pushed.revision, 2);

        // The operator rotates the key locally.
        let mut local = pushed.clone();
        local.abuseipdb_api_key = Some("key-2".into());
        local.updated_at = dt("2026-05-07T00:00:00Z");
        let drifted = update_badbots_config(&conn, &local, ConfigWriteSource::Admin).unwrap();
        assert_eq!(drifted.revision, 3);
        assert_eq!(
            drifted.synced_revision, 2,
            "the local write did not sync it"
        );

        // The dashboard pushes its desired state again. The body does
        // not mention the key, so the parser kept the stored one —
        // and the write aligns the counters.
        let mut again = drifted.clone();
        again.updated_at = dt("2026-05-08T00:00:00Z");
        let resynced = update_badbots_config(&conn, &again, ConfigWriteSource::Dashboard).unwrap();
        assert_eq!(resynced.revision, 3, "the content did not change");
        assert_eq!(resynced.synced_revision, 3, "the row is in sync again");
        assert_eq!(
            resynced.abuseipdb_api_key.as_deref(),
            Some("key-2"),
            "the operator's key survives the dashboard's push"
        );
    }

    /// The reputation row carries the same counters (issue #273).
    #[test]
    fn the_reputation_row_counts_its_revisions_too() {
        let conn = make_conn();
        let mut cfg = get_badbots_config(&conn).unwrap();
        cfg.evidence_policy = BadbotsEvidencePolicy::Strict;
        let pushed = update_badbots_config(&conn, &cfg, ConfigWriteSource::Dashboard).unwrap();
        assert_eq!(pushed.revision, 2);
        assert_eq!(pushed.synced_revision, 2);

        let mut local = pushed.clone();
        local.enabled = false;
        local.updated_at = dt("2026-05-04T00:00:00Z");
        let drifted = update_badbots_config(&conn, &local, ConfigWriteSource::Admin).unwrap();
        assert_eq!(drifted.revision, 3);
        assert_eq!(drifted.synced_revision, 2);
        assert_ne!(drifted.revision, drifted.synced_revision);
    }

    #[test]
    fn badbots_config_seeded_after_migrate() {
        // V12 must INSERT the default row as part of the migration, so
        // a fresh DB never sees `QueryReturnedNoRows` from
        // `get_badbots_config` — the reputation check is on out of the
        // box and needs no configuration.
        let conn = make_conn();
        let cfg = get_badbots_config(&conn).expect("badbots_config row exists post-V12");
        assert!(
            cfg.enabled,
            "the reputation check must be on by default — the feature needs no configuration"
        );
        assert_eq!(
            cfg.evidence_policy,
            BadbotsEvidencePolicy::Lenient,
            "the gateway asks for a second opinion about a client it already rejected, \
             so the lenient bar is the default"
        );
        assert_eq!(cfg.abuseipdb_api_key, None);
        assert_eq!(cfg.crowdsec_api_key, None);
    }

    #[test]
    fn badbots_config_update_round_trip() {
        let conn = make_conn();
        let mut cfg = get_badbots_config(&conn).unwrap();
        cfg.enabled = false;
        cfg.evidence_policy = BadbotsEvidencePolicy::Strict;
        cfg.abuseipdb_api_key = Some("key-a".into());
        cfg.crowdsec_api_key = Some("key-c".into());
        cfg.updated_at = dt("2026-01-02T03:04:05Z");
        let written = update_badbots_config(&conn, &cfg, ConfigWriteSource::Admin).unwrap();

        let read = get_badbots_config(&conn).unwrap();
        assert!(!read.enabled);
        assert_eq!(read.evidence_policy, BadbotsEvidencePolicy::Strict);
        assert_eq!(read.abuseipdb_api_key.as_deref(), Some("key-a"));
        assert_eq!(read.crowdsec_api_key.as_deref(), Some("key-c"));
        assert_eq!(read.updated_at, dt("2026-01-02T03:04:05Z"));
        assert_eq!(read, written);
    }

    #[test]
    fn badbots_config_check_constraint_blocks_a_bogus_policy() {
        let conn = make_conn();
        let err = conn
            .execute(
                "UPDATE badbots_config SET evidence_policy = 'bogus' WHERE id = 1",
                [],
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("CHECK constraint failed"),
            "the policy column must refuse an unknown value, got: {err}"
        );
    }

    #[test]
    fn system_config_update_round_trip() {
        // Each ProviderKey variant must survive
        // update → get round-trip through the DB.
        let conn = make_conn();
        for provider in [
            ProviderKey::Direct,
            ProviderKey::Cloudflare,
            ProviderKey::CustomLb,
        ] {
            let updated = SystemConfig {
                provider,
                pgl_headers_enabled: provider == ProviderKey::Direct,
                client_ip_header: Some("X-Client-IP".into()),
                client_country_header: Some("X-Client-Country".into()),
                client_region_header: None,
                origin_guard_enabled: true,
                revision: 0,
                synced_revision: 0,
                updated_at: dt("2026-03-15T12:34:56+00:00"),
            };
            let written = update_system_config(&conn, &updated, ConfigWriteSource::Admin).unwrap();
            let back = get_system_config(&conn).unwrap();
            assert_eq!(back, written);
        }
    }

    #[test]
    fn system_config_v8_drops_trusted_headers_column() {
        // R21: the `trusted_headers` column is gone entirely — no
        // fallback to it remains anywhere.
        let conn = make_conn();
        let cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('system_config')")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            !cols.iter().any(|c| c == "trusted_headers"),
            "trusted_headers column still present: {cols:?}"
        );
        for expected in [
            "pgl_headers_enabled",
            "client_ip_header",
            "client_country_header",
            "client_region_header",
            "provider",
            "origin_guard_enabled",
        ] {
            assert!(
                cols.iter().any(|c| c == expected),
                "missing column {expected}: {cols:?}"
            );
        }
    }

    #[test]
    fn system_config_check_constraint_blocks_bogus_mode() {
        // The DB CHECK constraint is the primary defence against an
        // invalid provider — the FromStr parse in
        // `row_to_system_config` is the second line of defence if a
        // future migration accidentally drops it. We assert that
        // the constraint fires, so a reviewer who weakens the
        // schema must also remove this test.
        let conn = make_conn();
        let res = conn.execute(
            "UPDATE system_config SET provider = 'bogus' WHERE id = 1",
            [],
        );
        let err = res.expect_err("CHECK constraint must reject 'bogus'");
        let msg = format!("{err}");
        assert!(
            msg.contains("CHECK constraint failed"),
            "expected CHECK constraint violation, got: {msg}"
        );
    }
}
