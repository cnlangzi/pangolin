//! System operation handlers — reload, system config (fix-client-ip).
//!
//! Two families of handlers live here:
//!
//! * [`handle_reload`] — forces an in-process re-read of every
//!   index derived from SQLite (sites, domains, dns_providers,
//!   system_config). Triggered by an operator when they edited
//!   the DB out-of-band (e.g. via `sqlite3` directly).
//!
//! * [`handle_get_system_config`] / [`handle_update_system_config`] —
//!   the fix-client-ip admin API for the `system_config`
//!   singleton. GET returns the current config as JSON; POST
//!   updates it (form-encoded) and reloads the in-process copy.
//!
//! CSRF protection is enforced globally in `lib.rs` for every
//! POST/PUT/PATCH/DELETE route, so this module doesn't need its
//! own CSRF check.

use std::sync::Arc;

use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::Full;
use pangolin_core::{App, ProviderKey, SystemConfig};

use super::helpers::{
    FormField, flash_error, form_field, form_has_param, param_bool, redirect, require_form_param,
    require_param,
};

/// Handle `POST /api/reload` — reload indexes from database.
///
/// See module-level docs for the full rationale.
pub async fn handle_reload(app: &Arc<App>) -> http::Result<Response<Full<Bytes>>> {
    // Reload indexes from database
    app.reload_indexes().await;

    log::info!("Configuration reloaded via POST /api/reload");

    // Return success response
    let body = serde_json::json!({
        "status": "ok",
        "message": "Configuration reloaded successfully. All sites, domains, DNS providers, and system config have been refreshed from the database."
    });

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
}

/// Handle `GET /api/system/config` — return the current singleton.
///
/// Response body (JSON):
/// ```json
/// {
///   "provider": "direct|cloudflare|fastly|cloudfront|bunny|akamai|azure_front_door|cdn77|aliyun|aliyun_esa|tencent_cdn|edgeone|custom_lb",
///   "pgl_headers_enabled": true,
///   "client_ip_header": null,
///   "client_country_header": null,
///   "client_region_header": null,
///   "origin_guard_enabled": false,
///   "updated_at": "2026-…Z"
/// }
/// ```
pub async fn handle_get_system_config(app: &Arc<App>) -> http::Result<Response<Full<Bytes>>> {
    let cfg = app.system_config.load_full();
    let body = serde_json::json!({
        "provider": cfg.provider.to_string(),
        "pgl_headers_enabled": cfg.pgl_headers_enabled,
        "client_ip_header": cfg.client_ip_header,
        "client_country_header": cfg.client_country_header,
        "client_region_header": cfg.client_region_header,
        "origin_guard_enabled": cfg.origin_guard_enabled,
        "updated_at": cfg.updated_at.to_rfc3339(),
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
}

/// Handle `POST /api/system/config` — update the singleton config.
///
/// Form body:
/// * `provider` — one of the registry's provider keys (`direct`,
///   `cloudflare`, `fastly`, `cloudfront`, `bunny`, `akamai`,
///   `azure_front_door`, `cdn77`, `aliyun`, `aliyun_esa`,
///   `tencent_cdn`, `edgeone`, `custom_lb`) (required).
/// * `pgl_headers_enabled` — `true` / `false`; master switch for
///   the four `P-*` gateway headers. Absent means the default
///   (`true`).
/// * `client_ip_header`, `client_country_header`,
///   `client_region_header` — the first-level header names used in
///   `custom_lb` mode. An empty value means "not configured".
/// * `origin_guard_enabled` — `true` / `false`; the global default of
///   the origin guard. Absent means the default (`false`).
///
/// On success: 302 redirect to `/` so the operator sees the
/// dashboard. On validation failure: 400 with a plain-text reason.
///
/// The HTML form (`/settings`) reuses the same validation +
/// persistence via [`parse_system_config_form`] and
/// [`save_system_config`]; only the success/failure rendering
/// differs between the two endpoints.
pub async fn handle_update_system_config(
    app: &Arc<App>,
    body: &[u8],
) -> http::Result<Response<Full<Bytes>>> {
    let parsed = match parse_system_config_form_merged(app, body).await {
        Ok(c) => c,
        Err(msg) => return flash_error(&msg),
    };
    if let Err(msg) = save_system_config(app, parsed).await {
        return flash_error(&msg);
    }
    Ok(redirect("/"))
}

/// The largest retention the gateway accepts, in days.
///
/// Ten years: a longer retention is a typo, not a policy, and a typo
/// that silently keeps every file forever is the mistake this
/// refuses (issue #406).
pub const MAX_RETENTION_DAYS: u32 = 3650;

/// The smallest cleanup interval the gateway accepts, in seconds.
///
/// Below a minute the worker would sweep the three log directories
/// faster than a disk wants to be swept. `0` is the one exception:
/// it turns the periodic sweep off (issue #406).
pub const MIN_CLEANUP_INTERVAL_SECS: u64 = 60;

/// The largest cleanup interval the gateway accepts, in seconds.
///
/// A year: the sweep is a handful of stat calls, so an interval
/// longer than that is a typo, not a policy. The bound also keeps
/// the value inside the `INTEGER` the row stores it in — a value
/// that does not fit would wrap into a negative number and make the
/// row unreadable, which stops the gateway from booting (issue #406).
pub const MAX_CLEANUP_INTERVAL_SECS: u64 = 31_536_000;

/// The fallback values of the four log-retention fields.
///
/// The two flavours of the parser differ here: the **merge** flavour
/// (the admin form) falls back to the **stored** values, so a form
/// that does not carry a field keeps it; the **replace** flavour
/// (the dashboard) falls back to the **documented defaults**, so a
/// body that does not mention a field resets it (issue #406, R10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogRetentionFallbacks {
    /// The access log's retention, in days.
    pub access_retention_days: u32,
    /// The bot log's retention, in days.
    pub bot_retention_days: u32,
    /// The referer log's retention, in days.
    pub referer_retention_days: u32,
    /// The cleanup interval, in seconds.
    pub cleanup_interval_secs: u64,
}

impl LogRetentionFallbacks {
    /// The documented defaults (issue #406, R1).
    pub fn defaults() -> Self {
        LogRetentionFallbacks {
            access_retention_days: pangolin_core::log_retention::DEFAULT_LOG_ACCESS_RETENTION_DAYS,
            bot_retention_days: pangolin_core::log_retention::DEFAULT_LOG_BOT_RETENTION_DAYS,
            referer_retention_days:
                pangolin_core::log_retention::DEFAULT_LOG_REFERER_RETENTION_DAYS,
            cleanup_interval_secs: pangolin_core::log_retention::DEFAULT_LOG_CLEANUP_INTERVAL_SECS,
        }
    }

    /// The values the `system_config` row holds (issue #406, R6).
    pub fn from_config(cfg: &SystemConfig) -> Self {
        LogRetentionFallbacks {
            access_retention_days: cfg.log_access_retention_days,
            bot_retention_days: cfg.log_bot_retention_days,
            referer_retention_days: cfg.log_referer_retention_days,
            cleanup_interval_secs: cfg.log_cleanup_interval_secs,
        }
    }
}

/// Parse the form-encoded body for the system config endpoint.
///
/// Returns the parsed [`SystemConfig`] (with `updated_at` set to the
/// current UTC time) on success, or a human-readable error message
/// on failure. Shared between the JSON API handler and the HTML
/// `/settings` page so both endpoints enforce identical validation.
///
/// `retention` carries the fallback values of the four log-retention
/// fields: the two flavours of the write disagree on what an absent
/// field means (issue #406, R10), so the caller decides.
///
/// The two version counters are left at zero: they are the **write
/// layer's** business — `db::update_system_config` decides them and
/// ignores whatever the parser put here (issue #273).
pub fn parse_system_config_form(
    body: &[u8],
    retention: LogRetentionFallbacks,
) -> Result<SystemConfig, String> {
    let provider_str = require_param(body, "provider").unwrap_or_default();
    let provider: ProviderKey = provider_str.parse().map_err(|e: String| {
        format!(
            "Invalid provider '{provider_str}': {e}. Expected one of: {}.",
            super::provider::expected_providers()
        )
    })?;

    // The three first-level header keys are independent: each one
    // names the single header the load balancer sets for that
    // value. An empty field means "not configured" — the value is
    // then empty, never inferred from another field.
    let client_ip_header = header_key(body, "client_ip_header")?;
    let client_country_header = header_key(body, "client_country_header")?;
    let client_region_header = header_key(body, "client_region_header")?;

    Ok(SystemConfig {
        provider,
        // Absent → the documented default (`true`); the settings
        // form always sends it explicitly.
        pgl_headers_enabled: param_bool(body, "pgl_headers_enabled", true),
        client_ip_header,
        client_country_header,
        client_region_header,
        // Absent → the documented default (`false`); the settings
        // form always sends it explicitly.
        origin_guard_enabled: param_bool(body, "origin_guard_enabled", false),
        // The four log-retention fields (issue #406). The names are
        // the column names, so the form, the dashboard's body and
        // the row all name them the same way.
        log_access_retention_days: retention_days(
            body,
            "log_access_retention_days",
            retention.access_retention_days,
        )?,
        log_bot_retention_days: retention_days(
            body,
            "log_bot_retention_days",
            retention.bot_retention_days,
        )?,
        log_referer_retention_days: retention_days(
            body,
            "log_referer_retention_days",
            retention.referer_retention_days,
        )?,
        log_cleanup_interval_secs: cleanup_interval_secs(
            body,
            "log_cleanup_interval_secs",
            retention.cleanup_interval_secs,
        )?,
        revision: 0,
        synced_revision: 0,
        updated_at: chrono::Utc::now(),
    })
}

/// Parse the system-config form and merge it with the stored
/// configuration.
///
/// Two rules the raw parser cannot apply on its own:
///
/// * a field the form does not carry **keeps its stored value** — an
///   API client that predates the origin guard must not silently
///   switch the global guard off, and a form that does not carry the
///   log-retention fields must not reset them (issue #406, R10);
/// * the global origin guard cannot be *switched on* for a provider
///   that publishes no source-IP ranges: the guard fails open on an
///   empty allowlist, so the operator would get a false sense of
///   protection. A site that protects itself with manual ranges
///   turns the guard on at the site level instead.
pub async fn parse_system_config_form_merged(
    app: &Arc<App>,
    body: &[u8],
) -> Result<SystemConfig, String> {
    let current = app.system_config.load_full();
    let mut cfg = parse_system_config_form(body, LogRetentionFallbacks::from_config(&current))?;
    if !form_has_param(body, "origin_guard_enabled") {
        cfg.origin_guard_enabled = current.origin_guard_enabled;
    } else if let Some(msg) = origin_guard_conflict(
        cfg.provider,
        cfg.origin_guard_enabled && !current.origin_guard_enabled,
    ) {
        return Err(msg);
    }
    Ok(cfg)
}

/// Parse the system-config form the way the **dashboard** writes it:
/// the body is the desired state (issue #273).
///
/// A field the body does not mention is cleared or falls back to its
/// default — the three first-level header names become "not
/// configured", `pgl_headers_enabled` becomes `true`,
/// `origin_guard_enabled` becomes `false` and the four log-retention
/// fields become 7 / 30 / 30 / 3600 (issue #406, R10). The
/// `provider` is the one field with no default: the enum has no
/// "unset" member, so a body without one is refused.
///
/// The origin guard is checked the way the admin form checks it: the
/// desired state may not enable the guard for a provider that
/// publishes no source-IP ranges.
pub fn parse_system_config_form_replaced(body: &[u8]) -> Result<SystemConfig, String> {
    let cfg = parse_system_config_form(body, LogRetentionFallbacks::defaults())?;
    if let Some(msg) = origin_guard_conflict(cfg.provider, cfg.origin_guard_enabled) {
        return Err(msg);
    }
    Ok(cfg)
}

/// The value of a log-retention form field, if the body carries it.
///
/// `None` means the body does not carry the field at all — the
/// caller applies its fallback. An **empty** value is a different
/// thing: the field was there and it said nothing, so the operator
/// cleared the box and expects to hear about it. Falling back to the
/// stored value would drop the edit silently (issue #406, R15).
fn retention_field(body: &[u8], key: &str) -> Result<Option<String>, String> {
    match form_field(body, key, /* plus_as_space */ true) {
        FormField::Absent => Ok(None),
        FormField::Undecodable => Err(format!("{key} could not be read from the request body.")),
        FormField::Value(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(format!("{key} must not be empty."))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
    }
}

/// Read one retention out of the form body.
///
/// A field the body does not carry keeps `fallback`; a field it
/// carries has to be a whole number of days in range. A retention of
/// `0` is valid and means "keep the files forever" (issue #406, R2).
fn retention_days(body: &[u8], key: &str, fallback: u32) -> Result<u32, String> {
    let Some(raw) = retention_field(body, key)? else {
        return Ok(fallback);
    };
    let value: u32 = raw
        .parse()
        .map_err(|_| format!("{key} must be a whole number of days (0 or more), got '{raw}'."))?;
    if value > MAX_RETENTION_DAYS {
        return Err(format!(
            "{key} must not be more than {MAX_RETENTION_DAYS} days, got {value}."
        ));
    }
    Ok(value)
}

/// Read the cleanup interval out of the form body.
///
/// A field the body does not carry keeps `fallback`. The interval is
/// either `0` — the periodic sweep is off — or at least
/// [`MIN_CLEANUP_INTERVAL_SECS`] seconds, and never more than
/// [`MAX_CLEANUP_INTERVAL_SECS`] (issue #406, R15).
fn cleanup_interval_secs(body: &[u8], key: &str, fallback: u64) -> Result<u64, String> {
    let Some(raw) = retention_field(body, key)? else {
        return Ok(fallback);
    };
    let value: u64 = raw.parse().map_err(|_| {
        format!("{key} must be a whole number of seconds (0 or more), got '{raw}'.")
    })?;
    if value != 0 && value < MIN_CLEANUP_INTERVAL_SECS {
        return Err(format!(
            "{key} must be 0 (the periodic cleanup is off) or at least {MIN_CLEANUP_INTERVAL_SECS} seconds, got {value}."
        ));
    }
    if value > MAX_CLEANUP_INTERVAL_SECS {
        return Err(format!(
            "{key} must not be more than {MAX_CLEANUP_INTERVAL_SECS} seconds, got {value}."
        ));
    }
    Ok(value)
}

/// The global origin guard may not be switched on for a provider that
/// publishes no source-IP ranges.
///
/// The guard rejects a request whose peer is outside the allowlist;
/// with an empty allowlist it fails open, so switching it on would
/// give the operator a false sense of protection. A site that
/// protects itself with manual ranges turns the guard on at the site
/// level instead.
///
/// The answer is the message both flavours give, so the HTML form and
/// the API refuse the same input with the same words.
fn origin_guard_conflict(provider: ProviderKey, switches_on: bool) -> Option<String> {
    if !switches_on || pangolin_core::provider::spec(provider).ranges.is_some() {
        return None;
    }
    Some(format!(
        "The global origin guard cannot be enabled: the provider '{}' publishes no \
         source-IP ranges, so the guard would not reject anything. Protect the \
         individual sites with their manual ranges instead.",
        provider
    ))
}

/// Read + validate one first-level header name from the form body.
///
/// An empty value means "not configured" (`None`). A non-empty
/// value must be a valid HTTP header name (RFC 9110 token) —
/// anything else is rejected with a message naming the field, so
/// the operator knows which input to fix.
fn header_key(body: &[u8], field: &str) -> Result<Option<String>, String> {
    let Some(value) = require_form_param(body, field) else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if http::HeaderName::from_bytes(trimmed.as_bytes()).is_err() {
        return Err(format!(
            "{field} must be a valid HTTP header name, got '{trimmed}'."
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// Persist a parsed [`SystemConfig`] and hot-reload the in-memory
/// `Arc<RwLock<SystemConfig>>` on the [`App`] so the next proxied
/// request picks up the new mode without a process restart.
///
/// The write is a **local** one: the write layer leaves the sync
/// counter alone, so the row counts as drifted from what the
/// dashboard last pushed (issue #273).
///
/// Returns `Ok(())` on success, or a human-readable error message
/// on DB failure (the only failure mode — validation has already
/// happened upstream via [`parse_system_config_form`]).
pub async fn save_system_config(app: &Arc<App>, cfg: SystemConfig) -> Result<(), String> {
    // The write runs on the blocking pool (issue #254).
    app.with_db_res(move |db| {
        pangolin_core::db::update_system_config(db, &cfg, pangolin_core::ConfigWriteSource::Admin)
    })
    .await
    .map_err(|e| format!("Database error: {e}"))?;
    app.reload_indexes().await;
    // The cleanup worker reads the retention from the in-memory
    // configuration, so the reload above is enough for it to see the
    // new values — but it is waiting on its interval. The poke makes
    // them apply at once instead of after up to one interval (issue
    // #406, R7).
    app.signal_log_retention();
    Ok(())
}

#[cfg(test)]
mod tests;
