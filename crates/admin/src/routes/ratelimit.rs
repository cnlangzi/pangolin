//! `/ratelimit` — per-site rate limits and IP rules (issue #117).
//!
//! The page is server-rendered from [`App::ratelimit_snapshot`] (the
//! live counters) plus the `ip_rules` table (the configuration). HTMX
//! polls `/api/ratelimit/kpis` and `/api/ratelimit/sites` (2s) and
//! `/api/ratelimit/rules` (5s).
//!
//! The counters are in-memory only — they are reset when the process
//! restarts. The configuration (the per-site policy and the rules)
//! lives in SQLite and survives restarts.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use askama::Template;
use bytes::Bytes;
use http::Response;
use http_body_util::Full;

use pangolin_core::ratelimit::{
    GLOBAL_SCOPE, IpRule, RateLimitPolicy, RateLimitSnapshot, RuleKind, normalize_cidr,
};

use crate::App;
use crate::i18n::Lang;
use crate::ok_html_with_csrf;
use crate::routes::helpers::{ok_html, parse_form, redirect};
use crate::templates::{
    RateLimitKpisView, RateLimitPageTemplate, RateLimitRulesView, RateLimitSitesView, RuleRow,
    TopOverRow,
};

type Resp = Response<Full<Bytes>>;

/// Upper bound of a request / page limit.
pub const MAX_LIMIT: u32 = 1_000_000;
/// Upper bound of the custom 429 page (raw HTML), in bytes.
pub const MAX_CUSTOM_429_BYTES: usize = pangolin_core::ratelimit::MAX_CUSTOM_PAGE_BYTES;
/// Upper bound of the custom 403 page (raw HTML), in bytes.
///
/// The same limit as the 429 page — the two are siblings.
pub const MAX_CUSTOM_403_BYTES: usize = pangolin_core::ratelimit::MAX_CUSTOM_PAGE_BYTES;
/// Upper bound of a counting window or the block window, in seconds.
pub const MAX_WINDOW_SECS: u64 = 86_400;
/// Upper bound of a ring capacity. Keeps a typo from allocating an
/// unbounded table.
pub const MAX_CAPACITY: u32 = 262_144;

/// `GET /ratelimit` — the full page.
///
/// `error` is the code of a rejected rule submission (see
/// [`add_rule_errors`]); it is rendered as a banner so a typo does not
/// silently drop the rule.
pub async fn render(
    app: &Arc<App>,
    csrf: &str,
    error: Option<&str>,
    lang: Lang,
) -> http::Result<Resp> {
    let snap = (*app.ratelimit_snapshot()).clone();
    let (rules, site_names) = load_rules_and_sites(app).await;
    let tmpl = RateLimitPageTemplate {
        top_over: top_over_rows(&snap, lang),
        snap,
        rules: rules.iter().map(RuleRow::new).collect(),
        site_names,
        error: error.map(|code| add_rule_errors(code, lang)),
        csrf_token: csrf.to_string(),
        active_nav: "ratelimit",
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            log::error!("ratelimit template error: {e}");
            String::new()
        }
    };
    ok_html_with_csrf(html, csrf)
}

/// `GET /api/ratelimit/kpis` — the KPI strip.
pub async fn api_kpis(app: &Arc<App>, lang: Lang) -> http::Result<Resp> {
    let snap = (*app.ratelimit_snapshot()).clone();
    let html = RateLimitKpisView { snap, lang }
        .render()
        .unwrap_or_default();
    ok_html(html)
}

/// `GET /api/ratelimit/sites` — the per-site table and the top
/// over-limit clients.
pub async fn api_sites(app: &Arc<App>, lang: Lang) -> http::Result<Resp> {
    let snap = (*app.ratelimit_snapshot()).clone();
    let html = RateLimitSitesView {
        top_over: top_over_rows(&snap, lang),
        snap,
        lang,
    }
    .render()
    .unwrap_or_default();
    ok_html(html)
}

/// The rows of the "top over-limit clients" table.
///
/// Shared by the page and the HTMX fragment, so both render the same
/// rows. The relative times are taken against one `now`, so every row
/// of a render carries the same clock.
fn top_over_rows(snap: &RateLimitSnapshot, lang: Lang) -> Vec<TopOverRow> {
    let now = chrono::Utc::now();
    snap.top_over
        .iter()
        .map(|client| TopOverRow::new(client, now, lang))
        .collect()
}

/// `GET /api/ratelimit/rules` — the IP rules table.
///
/// The fragment carries the delete buttons, so the CSRF placeholder
/// has to be substituted here too — the page polls this fragment
/// every five seconds, and an unsubstituted `__CSRF__` would make
/// every delete button fail the CSRF check.
pub async fn api_rules(app: &Arc<App>, csrf: &str, lang: Lang) -> http::Result<Resp> {
    let (rules, _site_names) = load_rules_and_sites(app).await;
    let html = RateLimitRulesView {
        rules: rules.iter().map(RuleRow::new).collect(),
        lang,
    }
    .render()
    .unwrap_or_default();
    ok_html_with_csrf(html, csrf)
}

/// `GET /api/ratelimit/blocked` — the live "blocked clients" list of
/// the dashboard.
///
/// The fragment carries no buttons, so it needs no CSRF token.
pub async fn api_blocked(app: &Arc<App>, lang: Lang) -> http::Result<Resp> {
    let rows = crate::routes::dashboard::blocked_rows(app, lang);
    let html = crate::templates::DashboardBlockedView {
        blocked: rows,
        lang,
    }
    .render()
    .unwrap_or_default();
    ok_html(html)
}

/// Why an IP-rule form was rejected.
///
/// The variants mirror the `?error=` codes the HTML form redirects
/// with, so both surfaces answer with the same reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpRuleFormError {
    /// The kind is neither `whitelist` nor `blacklist`.
    InvalidKind,
    /// The address / range could not be parsed.
    InvalidCidr,
    /// The scope is neither `global` nor an existing site.
    UnknownScope,
}

impl IpRuleFormError {
    /// The `?error=` code the HTML form redirects with.
    pub fn code(self) -> &'static str {
        match self {
            IpRuleFormError::InvalidKind => "invalid-kind",
            IpRuleFormError::InvalidCidr => "invalid-cidr",
            IpRuleFormError::UnknownScope => "unknown-scope",
        }
    }

    /// The message the operator sees.
    pub fn message(self, lang: Lang) -> String {
        add_rule_errors(self.code(), lang)
    }
}

/// Parse and validate an IP-rule form.
///
/// The same parser serves the HTML form and the dashboard-facing JSON
/// API (issue #185) — a submission the form rejects is rejected here
/// too, with the same reason.
///
/// * `scope_exists` — whether a scope names an existing site; the
///   global scope always exists.
pub fn parse_ip_rule_form(
    params: &HashMap<String, String>,
    scope_exists: &dyn Fn(&str) -> bool,
) -> Result<IpRule, IpRuleFormError> {
    let scope = params
        .get("scope")
        .cloned()
        .unwrap_or_else(|| GLOBAL_SCOPE.to_string());
    let Some(kind) = params.get("kind").and_then(|k| RuleKind::parse(k)) else {
        return Err(IpRuleFormError::InvalidKind);
    };
    let cidr = params.get("cidr").cloned().unwrap_or_default();
    let note = params.get("note").cloned().filter(|n| !n.is_empty());

    // Normalise the address / range and reject a malformed value.
    let normalized = normalize_cidr(&cidr).map_err(|_| IpRuleFormError::InvalidCidr)?;

    // The scope must be "global" or the name of an existing site — a
    // rule scoped to a site that does not exist would never apply.
    if scope != GLOBAL_SCOPE && !scope_exists(&scope) {
        return Err(IpRuleFormError::UnknownScope);
    }

    Ok(IpRule {
        id: rule_id(&scope, kind, &normalized),
        scope,
        kind,
        cidr: normalized,
        note,
        created_at: chrono::Utc::now(),
    })
}

/// `POST /ratelimit/rules` — add an IP rule.
///
/// Form POST (not HTMX): the rule table is re-read from the database
/// on the next poll, so a redirect back to the page is enough.
pub async fn handle_add_rule(
    app: &Arc<App>,
    body: &[u8],
    _csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    let params = parse_form(body);

    let rule = {
        // The parse reads the site names, so it runs on the blocking
        // pool with the connection in hand (issue #254).
        match app
            .with_db(move |db| {
                let known_sites = pangolin_core::db::list_sites(db)
                    .unwrap_or_default()
                    .iter()
                    .map(|s| s.name.clone())
                    .collect::<Vec<_>>();
                parse_ip_rule_form(&params, &|scope| known_sites.iter().any(|s| s == scope))
            })
            .await
        {
            Ok(rule) => rule,
            Err(e) => {
                log::warn!("ratelimit: the rule form could not be parsed: {e}");
                return Ok(redirect("/ratelimit?error=ip_rule_form"));
            }
        }
    };

    let rule = match rule {
        Ok(r) => r,
        Err(e) => {
            log::warn!(
                "ratelimit: ignoring ip rule submission: {}",
                e.message(lang)
            );
            return Ok(redirect(&format!("/ratelimit?error={}", e.code())));
        }
    };

    {
        // The write runs on the blocking pool (issue #254).
        let rule_for_db = rule.clone();
        let _ = app
            .with_db_res(move |db| pangolin_core::db::upsert_ip_rule(db, &rule_for_db))
            .await;
    }
    app.reload_indexes().await;
    Ok(redirect("/ratelimit"))
}

/// `DELETE /api/ratelimit/rules?scope=…&kind=…&cidr=…` — remove an
/// IP rule.
///
/// The rule is identified by its natural key, so the CIDR travels in
/// the query string (a `/` is legal there — no path-encoding games).
pub async fn api_handle_delete_rule(
    app: &Arc<App>,
    scope: String,
    kind: String,
    cidr: String,
    _csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    let Some(kind) = RuleKind::parse(&kind) else {
        return Ok(crate::not_found(lang));
    };
    let Ok(normalized) = normalize_cidr(&cidr) else {
        return Ok(crate::not_found(lang));
    };
    let id = rule_id(&scope, kind, &normalized);
    {
        // The write runs on the blocking pool (issue #254).
        let _ = app
            .with_db_res(move |db| pangolin_core::db::delete_ip_rule(db, &id))
            .await;
    }
    app.reload_indexes().await;
    Ok(Response::builder()
        .status(200)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(Full::new(Bytes::new()))
        .unwrap())
}

/// Read the IP rules and the site names (for the scope picker).
///
/// The two queries run on the blocking pool: they are synchronous
/// SQLite calls, and a worker thread that runs one is a worker
/// thread that is not proxying requests (issue #253).
async fn load_rules_and_sites(app: &Arc<App>) -> (Vec<IpRule>, Vec<String>) {
    match app
        .with_db(|db| {
            (
                pangolin_core::db::list_ip_rules(db).unwrap_or_default(),
                pangolin_core::db::list_sites(db)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|s| s.name)
                    .collect(),
            )
        })
        .await
    {
        Ok(found) => found,
        Err(e) => {
            log::warn!("ratelimit: the rules query failed: {e}");
            (Vec::new(), Vec::new())
        }
    }
}

/// The natural key of a rule.
pub fn rule_id(scope: &str, kind: RuleKind, cidr: &str) -> String {
    format!("{}|{}|{}", scope, kind.as_str(), cidr)
}

/// The outcome of parsing the rate-limit fields of the site form.
pub struct ParsedPolicy {
    /// The policy. Always filled — a field that could not be parsed
    /// falls back to its default so the operator does not have to
    /// re-type the whole form after fixing one value.
    pub policy: RateLimitPolicy,
    /// The first error, if any field was malformed.
    pub error: Option<String>,
    /// False when the form carried no rate-limit field at all — an
    /// API client that predates the feature must keep working, and an
    /// update must not silently reset a policy the operator set
    /// through the UI.
    pub present: bool,
}

/// Parse the rate-limit fields of the site form.
///
/// A field that is present but malformed is reported in
/// [`ParsedPolicy::error`]; the other fields are still parsed, so the
/// re-rendered form keeps the operator's input.
pub fn parse_policy(params: &HashMap<String, String>) -> ParsedPolicy {
    const FIELDS: [&str; 10] = [
        "rate_limit_enabled",
        "rate_limit_req_limit",
        "rate_limit_req_window_secs",
        "rate_limit_page_limit",
        "rate_limit_page_window_secs",
        "rate_limit_ip_capacity",
        "rate_limit_throttle_capacity",
        "rate_limit_throttle_secs",
        CUSTOM_429_FIELD,
        CUSTOM_403_FIELD,
    ];
    if !FIELDS.iter().any(|f| params.contains_key(*f)) {
        return ParsedPolicy {
            policy: RateLimitPolicy::default(),
            error: None,
            present: false,
        };
    }
    let mut error: Option<String> = None;
    let defaults = RateLimitPolicy::default();

    let enabled = match parse_enabled(params) {
        Ok(v) => v,
        Err(e) => {
            error = Some(e);
            false
        }
    };
    let req_limit = parse_bounded(
        params,
        "rate_limit_req_limit",
        defaults.req_limit,
        0,
        MAX_LIMIT,
        &mut error,
    );
    let req_window_secs = parse_bounded(
        params,
        "rate_limit_req_window_secs",
        defaults.req_window_secs,
        1,
        MAX_WINDOW_SECS,
        &mut error,
    );
    let page_limit = parse_bounded(
        params,
        "rate_limit_page_limit",
        defaults.page_limit,
        0,
        MAX_LIMIT,
        &mut error,
    );
    let page_window_secs = parse_bounded(
        params,
        "rate_limit_page_window_secs",
        defaults.page_window_secs,
        1,
        MAX_WINDOW_SECS,
        &mut error,
    );
    let ip_capacity = parse_bounded(
        params,
        "rate_limit_ip_capacity",
        defaults.ip_capacity,
        1,
        MAX_CAPACITY,
        &mut error,
    );
    let throttle_capacity = parse_bounded(
        params,
        "rate_limit_throttle_capacity",
        defaults.throttle_capacity,
        1,
        MAX_CAPACITY,
        &mut error,
    );
    let throttle_secs = parse_bounded(
        params,
        "rate_limit_throttle_secs",
        defaults.throttle_secs,
        1,
        MAX_WINDOW_SECS,
        &mut error,
    );
    let custom_429_body = match parse_custom_429(params) {
        Ok(v) => v,
        Err(e) => {
            if error.is_none() {
                error = Some(e);
            }
            None
        }
    };
    let custom_403_body = match parse_custom_403(params) {
        Ok(v) => v,
        Err(e) => {
            if error.is_none() {
                error = Some(e);
            }
            None
        }
    };

    ParsedPolicy {
        policy: RateLimitPolicy {
            enabled,
            req_limit,
            req_window_secs,
            page_limit,
            page_window_secs,
            ip_capacity,
            throttle_capacity,
            throttle_secs,
            custom_429_body,
            custom_403_body,
        },
        error,
        present: true,
    }
}

/// The prefix of the per-bot form fields of the site's bot-limited
/// list (issue #131).
///
/// One field per bot, because the admin's form parser keeps a single
/// value per key — a group of checkboxes sharing one name would lose
/// all but the last value.
pub const BOT_LIMIT_FIELD_PREFIX: &str = "rate_limit_bot_";

/// The hidden marker that says "this submission carries the bot list".
///
/// An unchecked checkbox sends nothing, so "no bot field at all" would
/// be ambiguous between "the operator un-checked everything" and "the
/// submission did not carry the list". The marker resolves it: when it
/// is present the submitted ids replace the site's list — an empty set
/// included; when it is absent the stored list is kept, exactly like
/// the custom 429 / 403 page bodies behave today.
///
/// The name deliberately does **not** start with
/// [`BOT_LIMIT_FIELD_PREFIX`], so the marker is never mistaken for a
/// bot id.
pub const BOT_LIMIT_APPLIED_FIELD: &str = "rate_limit_bots_applied";

/// The known bots the site form offers as checkboxes (issue #131).
///
/// Only the bots whose registry id is safe as a form field name are
/// offered: an id from a hand-written YAML could otherwise produce a
/// field name the browser would not submit back under the same key.
pub fn known_bot_options(app: &Arc<App>) -> Vec<pangolin_core::bot::BotInfo> {
    pangolin_core::bot::registry(app.bot_verifier.as_deref())
        .into_iter()
        .filter(|b| pangolin_core::bot::is_safe_bot_id(&b.name))
        .collect()
}

/// The registry ids the site form offers as checkboxes.
///
/// The set the form can show — and therefore the set the operator can
/// manage through it. A stored id outside it survives a save (see
/// [`merge_bot_list`]): the operator cannot tick or untick it, so
/// saving must not silently drop it.
pub fn renderable_bot_ids(app: &Arc<App>) -> BTreeSet<String> {
    known_bot_options(app).into_iter().map(|b| b.name).collect()
}

/// Merge a submitted bot list with the stored one.
///
/// The submitted ids replace the stored list — except for the stored
/// ids the form could not show: a bot whose registry id is not safe
/// as a form field name is never rendered, so the operator has no way
/// to manage it through the form, and an unrelated save (changing the
/// request limit, say) must not silently drop it.
///
/// The stored ids the form *can* show follow the form: unticking a
/// box removes the bot.
pub fn merge_bot_list(
    submitted: &BTreeSet<String>,
    stored: &BTreeSet<String>,
    renderable: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut out = submitted.clone();
    for id in stored {
        if !renderable.contains(id) {
            out.insert(id.clone());
        }
    }
    out
}

/// Whether a form value means "on".
///
/// The same table the "enable the limits" checkbox uses: a browser
/// sends `on`, an API client may send `true`, `1` or `yes`, and an
/// empty value counts as "the field was there" (a checkbox that
/// carries no value is still a checked checkbox).
fn is_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "on" | "true" | "1" | "yes"
    )
}

/// Parse the site's bot-limited list out of the submitted form.
///
/// `None` means the form carried no list at all — the stored list is
/// then left untouched. `Some(set)` means the submitted ids replace
/// the site's list; an empty set empties it.
///
/// The marker field's **value** decides, not its mere presence: a
/// client that sends `rate_limit_bots_applied=0` meant "not applied",
/// and reading it as "applied" would empty the site's list. The same
/// goes for a per-bot field — `rate_limit_bot_gptbot=0` means "not
/// checked", not "checked".
///
/// An id that is not safe as a form field name is dropped: only
/// `A-Z`, `a-z`, `0-9`, `-` and `_` are accepted. An id the registry
/// does not know is kept — it can never match a request, because only
/// a bot the verifier knows can produce a verified bot.
pub fn parse_bot_limits(params: &HashMap<String, String>) -> Option<BTreeSet<String>> {
    if !params
        .get(BOT_LIMIT_APPLIED_FIELD)
        .is_some_and(|v| is_truthy(v))
    {
        return None;
    }
    let mut bots = BTreeSet::new();
    for (key, value) in params {
        let Some(id) = key.strip_prefix(BOT_LIMIT_FIELD_PREFIX) else {
            continue;
        };
        if !is_truthy(value) {
            continue;
        }
        if !pangolin_core::bot::is_safe_bot_id(id) {
            continue;
        }
        bots.insert(id.to_string());
    }
    Some(bots)
}

/// Read the "enable the limits" flag.
///
/// A browser checkbox submits `on`; an API client may send `true`,
/// `1` or `yes`. Anything else is an error — treating the mere
/// presence of the key as "true" would silently *enable* the limits
/// for a client that meant to disable them.
fn parse_enabled(params: &HashMap<String, String>) -> Result<bool, String> {
    let Some(raw) = params.get("rate_limit_enabled") else {
        return Ok(false);
    };
    let value = raw.trim().to_ascii_lowercase();
    if is_truthy(&value) {
        return Ok(true);
    }
    match value.as_str() {
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!(
            "rate_limit_enabled must be a boolean, got {other:?}"
        )),
    }
}

/// The form field that carries the site's custom 429 page.
pub const CUSTOM_429_FIELD: &str = "rate_limit_custom_429_body";

/// The form field that carries the site's custom 403 page.
pub const CUSTOM_403_FIELD: &str = "custom_403_body";

/// The custom page exactly as the operator typed it — used to refill
/// the textarea when the submission is rejected for another reason.
pub fn submitted_custom_429(params: &HashMap<String, String>) -> Option<String> {
    params
        .get(CUSTOM_429_FIELD)
        .map(|raw| raw.trim().to_string())
        .filter(|body| !body.is_empty())
}

/// Read the custom 429 page out of the form.
///
/// The body is raw HTML written by the operator — it is served
/// verbatim, exactly like the error page of a plain reverse proxy.
/// An empty (or whitespace-only) body means "use the built-in
/// default page".
fn parse_custom_429(params: &HashMap<String, String>) -> Result<Option<String>, String> {
    let Some(raw) = params.get(CUSTOM_429_FIELD) else {
        return Ok(None);
    };
    let body = raw.trim();
    if body.is_empty() {
        return Ok(None);
    }
    if body.len() > MAX_CUSTOM_429_BYTES {
        return Err(format!(
            "{CUSTOM_429_FIELD} must be at most {MAX_CUSTOM_429_BYTES} bytes"
        ));
    }
    Ok(Some(body.to_string()))
}

/// Read the custom 403 page out of the form.
///
/// The body is raw HTML written by the operator — it is served
/// verbatim for every `403` the gateway itself produces (the origin
/// guard and the IP-blacklist rule). An empty (or whitespace-only)
/// body means "use the built-in default page".
fn parse_custom_403(params: &HashMap<String, String>) -> Result<Option<String>, String> {
    let Some(raw) = params.get(CUSTOM_403_FIELD) else {
        return Ok(None);
    };
    let body = raw.trim();
    if body.is_empty() {
        return Ok(None);
    }
    if body.len() > MAX_CUSTOM_403_BYTES {
        return Err(format!(
            "{CUSTOM_403_FIELD} must be at most {MAX_CUSTOM_403_BYTES} bytes"
        ));
    }
    Ok(Some(body.to_string()))
}

/// Read a numeric form field and bound it.
///
/// A missing (or empty) field falls back to `default`; a field that
/// is present but out of range is reported in `error` and falls back
/// to `default` as well.
fn parse_bounded<T>(
    params: &HashMap<String, String>,
    key: &str,
    default: T,
    min: T,
    max: T,
    error: &mut Option<String>,
) -> T
where
    T: std::str::FromStr + PartialOrd + std::fmt::Display + Copy,
{
    let Some(raw) = params.get(key) else {
        return default;
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return default;
    }
    let Ok(value) = raw.parse::<T>() else {
        if error.is_none() {
            *error = Some(format!("{key} must be a number between {min} and {max}"));
        }
        return default;
    };
    if value < min || value > max {
        if error.is_none() {
            *error = Some(format!("{key} must be between {min} and {max}"));
        }
        return default;
    }
    value
}

/// The messages behind the `?error=` codes of the "add rule" form.
fn add_rule_errors(code: &str, lang: Lang) -> String {
    match code {
        "invalid-cidr" => lang.t("ratelimit.error.invalid_cidr").into_owned(),
        "invalid-kind" => lang.t("ratelimit.error.invalid_kind").into_owned(),
        "unknown-scope" => lang.t("ratelimit.error.unknown_scope").into_owned(),
        _ => lang.t("ratelimit.error.generic").into_owned(),
    }
}

#[cfg(test)]
mod tests;
