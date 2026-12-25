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
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};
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
                origin_guard_enabled,
                log_access_retention_days, log_bot_retention_days,
                log_referer_retention_days, log_cleanup_interval_secs,
                revision, synced_revision, updated_at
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
             log_access_retention_days, log_bot_retention_days,
             log_referer_retention_days, log_cleanup_interval_secs,
             revision, synced_revision, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            cfg.provider.to_string(),
            cfg.pgl_headers_enabled as i64,
            cfg.client_ip_header,
            cfg.client_country_header,
            cfg.client_region_header,
            cfg.origin_guard_enabled as i64,
            retention_column(cfg.log_access_retention_days),
            retention_column(cfg.log_bot_retention_days),
            retention_column(cfg.log_referer_retention_days),
            interval_column(cfg.log_cleanup_interval_secs, "log_cleanup_interval_secs")?,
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
        && a.log_access_retention_days == b.log_access_retention_days
        && a.log_bot_retention_days == b.log_bot_retention_days
        && a.log_referer_retention_days == b.log_referer_retention_days
        && a.log_cleanup_interval_secs == b.log_cleanup_interval_secs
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

// ---- api_config (the dashboard channel, issue #185, reworked by #262 and #366) ----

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
///
/// The id this node is known by is **not** here either: since issue
/// #364 it is the machine's hostname, read at runtime — see
/// [`crate::node_id`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiConfigRow {
    /// Always 1 — the table is a singleton.
    pub id: i64,
    /// The node key, **in cleartext**.
    ///
    /// The node key is the node's **own** identity on the channel
    /// (issue #366): the gateway generates it, keeps it and presents
    /// it as the bearer credential of every request. The dashboard
    /// only ever records it — it does not generate it and does not
    /// hand it down.
    ///
    /// The operator does not type it (issue #368): the column is
    /// filled once, when it is empty, and only a **rotation**
    /// changes it afterwards. Empty means "the node has no key yet";
    /// the settings page fills it on the operator's first save, and
    /// the channel fills it as a fallback.
    ///
    /// The key travels in the `Authorization` header of every
    /// request, inside the TLS session — and a database dump carries
    /// it, so the dump is as sensitive as the credential.
    pub node_key: String,
    /// The organisation's **access token** — the enrolment token.
    ///
    /// The dashboard issues it for an organisation and hands it to the
    /// operator, who pastes it into the "Dashboard" card. The node
    /// presents it on the connect request, the dashboard registers
    /// the node key it finds in the `Authorization` header, and the
    /// node key is the credential from then on.
    ///
    /// An already-enrolled node does not depend on it any more: the
    /// access token may be rotated or revoked without affecting the
    /// nodes that are already known.
    pub access_token: String,
    /// The dashboard's API base address. Empty means "use the
    /// built-in default".
    pub dash_api: String,
    /// Whether this node is a **cluster** node (issue #371).
    ///
    /// `false` is the **standalone** mode: the node does not dial the
    /// dashboard at all and issues its certificates locally.
    /// `true` is the **cluster** mode: the node dials the dashboard,
    /// asks for a permit before every issuance and shares the result
    /// with the rest of the fleet.
    ///
    /// The column is an `INTEGER NOT NULL DEFAULT 0` and is read as a
    /// boolean: any non-zero value is `true`. Two states are one bit
    /// — a `mode` enum would put a value check in the storage layer
    /// for no gain.
    pub is_cluster: bool,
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
/// `None` means "never configured" — the node then has neither a node
/// key nor an access token and does not dial at all.
pub fn get_api_config(conn: &Connection) -> rusqlite::Result<Option<ApiConfigRow>> {
    conn.query_row(
        "SELECT id, node_key, access_token, dash_api, is_cluster, updated_at
         FROM api_config WHERE id = 1",
        [],
        |row| {
            let id: i64 = row.get(0)?;
            let node_key: String = row.get(1)?;
            let access_token: String = row.get(2)?;
            let dash_api: String = row.get(3)?;
            // The column is an integer flag: any non-zero value means
            // "cluster" (issue #371).
            let is_cluster: i64 = row.get(4)?;
            let updated_at: String = row.get(5)?;
            Ok(ApiConfigRow {
                id,
                node_key,
                access_token,
                dash_api,
                is_cluster: is_cluster != 0,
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
        "INSERT INTO api_config (id, node_key, access_token, dash_api, is_cluster, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET
            node_key = excluded.node_key,
            access_token = excluded.access_token,
            dash_api = excluded.dash_api,
            is_cluster = excluded.is_cluster,
            updated_at = excluded.updated_at",
        params![
            row.node_key,
            row.access_token,
            row.dash_api,
            row.is_cluster as i64,
            row.updated_at,
        ],
    )?;
    Ok(())
}

/// Create the `api_config` singleton if it does not exist yet, and
/// return the row that is in the table afterwards.
///
/// The first boot of a fresh database has no `api_config` row, so the
/// node has neither a node key nor an access token and does not dial
/// the dashboard until an operator configures one. This helper makes
/// that first boot explicit: it seeds the row with empty credentials
/// and leaves an already-configured row alone.
pub fn ensure_api_config(conn: &Connection) -> rusqlite::Result<ApiConfigRow> {
    if let Some(existing) = get_api_config(conn)? {
        return Ok(existing);
    }
    let row = ApiConfigRow {
        id: 1,
        node_key: String::new(),
        access_token: String::new(),
        dash_api: String::new(),
        // A fresh node is a standalone node: it dials nobody and
        // issues its certificates locally (issue #371).
        is_cluster: false,
        updated_at: Utc::now().to_rfc3339(),
    };
    upsert_api_config(conn, &row)?;
    Ok(row)
}

/// Write the operator's dashboard settings.
///
/// **Only the columns the settings form owns are touched**, and only
/// the ones the form actually carried: `None` leaves a column alone,
/// `Some(value)` writes it. That is what keeps the form's "an absent
/// field keeps the stored value" rule true even when the channel
/// writes the same row in between — a node key the channel generated
/// a moment ago is not blanked by a form that never mentioned it.
///
/// The columns do not read the same way, and the difference is the
/// caller's:
///
/// * the **node key** — `None` keeps it, `Some("")` clears it
///   (issue #371: a credential field means what it says);
/// * the **access token** — `None` keeps it, `Some("")` clears it;
/// * the **dash API** — `None` keeps it, `Some("")` puts the built-in
///   default back in force;
/// * the **runtime mode** — `None` keeps it, `Some(bool)` writes it
///   (issue #371).
pub fn update_api_settings(
    conn: &Connection,
    node_key: Option<&str>,
    access_token: Option<&str>,
    dash_api: Option<&str>,
    is_cluster: Option<bool>,
) -> rusqlite::Result<()> {
    // The values are owned here so the parameter list can borrow them:
    // the statement is built at run time, because every column is
    // optional.
    let node_key = node_key.map(str::to_string);
    let access_token = access_token.map(str::to_string);
    let dash_api = dash_api.map(str::to_string);
    // The mode is stored as an integer flag; the value is owned here
    // so the parameter list can borrow it.
    let is_cluster = is_cluster.map(|value| value as i64);
    let updated_at = Utc::now().to_rfc3339();

    let mut sets: Vec<&str> = Vec::new();
    let mut values: Vec<&dyn rusqlite::ToSql> = Vec::new();
    if let Some(value) = node_key.as_ref() {
        sets.push("node_key = ?");
        values.push(value);
    }
    if let Some(value) = access_token.as_ref() {
        sets.push("access_token = ?");
        values.push(value);
    }
    if let Some(value) = dash_api.as_ref() {
        sets.push("dash_api = ?");
        values.push(value);
    }
    if let Some(value) = is_cluster.as_ref() {
        sets.push("is_cluster = ?");
        values.push(value);
    }
    if sets.is_empty() {
        // Nothing was submitted: the row must not be touched at all,
        // not even its timestamp.
        return Ok(());
    }
    sets.push("updated_at = ?");
    values.push(&updated_at);
    let sql = format!("UPDATE api_config SET {} WHERE id = 1", sets.join(", "));
    conn.execute(&sql, params_from_iter(values))?;
    Ok(())
}

/// Store the node key — but only if the row has none yet.
///
/// `true` when the key was written, `false` when the row already had
/// one. The caller has to use the **stored** key then, not the one it
/// generated: an operator who pasted a key of their own must not lose
/// it to a key the gateway made up in the meantime.
pub fn store_node_key_if_absent(conn: &Connection, node_key: &str) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE api_config
            SET node_key = ?1, updated_at = ?2
          WHERE id = 1 AND TRIM(node_key) = ''",
        params![node_key, Utc::now().to_rfc3339()],
    )?;
    Ok(changed > 0)
}

/// Make sure the row carries a node key, and return the key to use.
///
/// The key is **generated** when the column is empty, and the write is
/// **conditional** — two writers may reach it at once (the admin UI
/// and the outbound channel), and neither may decide the node's
/// identity over the other.
///
/// The key that comes back is the one that is **in the row**: the one
/// that was just written, or the one that was already there. A
/// caller that dials with the key has to use that one — an operator
/// who set a key of their own must not lose it to a key the gateway
/// made up in the meantime.
///
/// `None` when there is no row at all: there is no node to give an
/// identity to.
pub fn ensure_node_key(conn: &Connection) -> rusqlite::Result<Option<String>> {
    let generated = crate::credential::generate_node_key();
    if store_node_key_if_absent(conn, &generated)? {
        return Ok(Some(generated));
    }
    // The row has a key already: read it back rather than using the
    // one just made.
    Ok(get_api_config(conn)?.map(|row| row.node_key))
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
    let log_access_retention_days: i64 = row.get(6)?;
    let log_bot_retention_days: i64 = row.get(7)?;
    let log_referer_retention_days: i64 = row.get(8)?;
    let log_cleanup_interval_secs: i64 = row.get(9)?;
    let revision: i64 = row.get(10)?;
    let synced_revision: i64 = row.get(11)?;
    let updated_at: String = row.get(12)?;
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
        log_access_retention_days: retention_days(
            log_access_retention_days,
            "log_access_retention_days",
        )?,
        log_bot_retention_days: retention_days(log_bot_retention_days, "log_bot_retention_days")?,
        log_referer_retention_days: retention_days(
            log_referer_retention_days,
            "log_referer_retention_days",
        )?,
        log_cleanup_interval_secs: cleanup_interval(
            log_cleanup_interval_secs,
            "log_cleanup_interval_secs",
        )?,
        revision,
        synced_revision,
        updated_at: parse_dt(&updated_at)?,
    })
}

/// One log-retention column as the integer the row stores it in.
///
/// A retention in days is a `u32`, so it always fits an `INTEGER` —
/// the conversion is infallible (issue #406).
fn retention_column(value: u32) -> i64 {
    i64::from(value)
}

/// The cleanup interval as the integer the row stores it in.
///
/// The interval counts seconds and is a `u64`, so it can be wider
/// than SQLite's `INTEGER`. A value that does not fit is **refused**
/// here: a silent cast would store a wrapped negative, and the next
/// read of the row would fail — which stops the gateway from
/// booting until somebody repairs the row by hand (issue #406).
fn interval_column(value: u64, column: &str) -> rusqlite::Result<i64> {
    i64::try_from(value).map_err(|_| {
        rusqlite::Error::InvalidParameterName(format!("{column} does not fit an integer: {value}"))
    })
}

/// Read one of the log-retention columns (issue #406).
///
/// A negative value is a hand-edited row, and it fails **loudly**:
/// a silent wrap would turn it into a retention of billions of days
/// — "keep the files forever" — and the operator would never learn
/// that the row is broken.
fn retention_days(raw: i64, column: &str) -> rusqlite::Result<u32> {
    u32::try_from(raw).map_err(|_| {
        rusqlite::Error::InvalidParameterName(format!("{column} must not be negative: {raw}"))
    })
}

/// Read the cleanup interval (issue #406).
///
/// The interval counts seconds, so it is wider than a retention in
/// days — but a negative value is still a broken row.
fn cleanup_interval(raw: i64, column: &str) -> rusqlite::Result<u64> {
    u64::try_from(raw).map_err(|_| {
        rusqlite::Error::InvalidParameterName(format!("{column} must not be negative: {raw}"))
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
mod tests;
