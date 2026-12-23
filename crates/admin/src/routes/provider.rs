//! Provider configuration — the shared admin surface of the provider
//! registry (issue #122).
//!
//! Two things live here:
//!
//! * the **status** of every provider's published range list (the
//!   settings page's table) and of the origin-guard rejection
//!   counters;
//! * the **parsing** of the site form's provider fields — the
//!   provider select, the custom header names, the guard tri-state
//!   and the manual allow ranges.
//!
//! The registry itself lives in `pangolin_core::provider`; this module
//! only reads it. That is what keeps "add the next front CDN" a
//! one-place change: the admin UI builds its dropdown from
//! [`ProviderKey::all`] and never hard-codes a provider name.

use std::collections::HashMap;
use std::sync::Arc;

use pangolin_core::cidr::CidrSet;
use pangolin_core::provider::{
    GlobalProviderConfig, ProviderKey, SiteProviderOverride, ranges_for, spec,
};

use crate::App;
use crate::i18n::Lang;

/// How many refresh intervals a range list may be old before the
/// admin UI marks it stale.
///
/// The list stays in force while it is stale — the guard never fails
/// open on staleness, because a false 403 window (a provider adds a
/// range) is worse than a stale list.
pub const STALE_INTERVALS: u32 = 3;

/// The status of one provider's published range list.
#[derive(Debug, Clone)]
pub struct ProviderRangeStatus {
    /// The provider.
    pub key: ProviderKey,
    /// The display label of the provider, in the operator's language.
    pub label: String,
    /// The number of ranges currently in force (the in-memory set).
    pub range_count: usize,
    /// When the list was last fetched, RFC-3339.
    pub fetched_at: Option<String>,
    /// `ok` after a successful fetch, `error` after a failed one.
    /// Empty when the list was never fetched.
    pub status: String,
    /// The error text of the last failed fetch.
    pub last_error: Option<String>,
    /// True when the list is older than [`STALE_INTERVALS`] refresh
    /// intervals.
    pub stale: bool,
    /// The number of origin-guard rejections seen for this provider.
    pub rejections: u64,
}

/// The status of every provider of the registry.
///
/// A provider that publishes no list (or whose list was never
/// fetched) is still listed — the operator has to be able to see that
/// the guard would have nothing to work with.
pub async fn provider_range_statuses(app: &Arc<App>, lang: Lang) -> Vec<ProviderRangeStatus> {
    // The read runs on the blocking pool (issue #254).
    let stored = app
        .with_db_or(|db| pangolin_core::db::list_provider_ip_lists(db).unwrap_or_default())
        .await;

    let stored: HashMap<(ProviderKey, String), pangolin_core::provider::ProviderIpList> = stored
        .into_iter()
        .map(|row| ((row.provider, row.url.clone()), row))
        .collect();

    let in_memory = app.provider_ranges.load_full();
    let now = chrono::Utc::now();
    let interval = app.config.provider.ip_refresh_interval_secs.max(1);
    let rejections = app.guard_rejections.snapshot();

    ProviderKey::all()
        .iter()
        .map(|key| {
            let key = *key;
            let range_count = in_memory.get(&key).map(|s| s.len()).unwrap_or(0);
            // The rows of one provider are merged for the display:
            // the status shown is the worst one (an error on any URL
            // means the list is incomplete).
            let mut status = String::new();
            let mut last_error: Option<String> = None;
            let mut fetched_at: Option<chrono::DateTime<chrono::Utc>> = None;
            let urls: Vec<String> = spec(key)
                .ranges
                .map(|r| r.urls.iter().map(|u| u.url.to_string()).collect())
                .unwrap_or_default();
            for url in &urls {
                let Some(row) = stored.get(&(key, url.clone())) else {
                    continue;
                };
                if row.status == pangolin_core::provider::STATUS_ERROR {
                    status = pangolin_core::provider::STATUS_ERROR.to_string();
                    last_error = row.last_error.clone().or(last_error);
                } else if status.is_empty() {
                    status = row.status.clone();
                }
                if fetched_at.is_none() || row.fetched_at > fetched_at.unwrap() {
                    fetched_at = Some(row.fetched_at);
                }
            }
            let stale = fetched_at
                .map(|t| (now - t).num_seconds() > (interval as i64) * STALE_INTERVALS as i64)
                .unwrap_or(false);
            ProviderRangeStatus {
                key,
                label: provider_label(lang, key),
                range_count,
                fetched_at: fetched_at.map(|t| t.to_rfc3339()),
                status,
                last_error,
                stale,
                rejections: rejections.get(&key).copied().unwrap_or(0),
            }
        })
        .collect()
}

/// The total number of origin-guard rejections, across every
/// provider.
pub fn total_guard_rejections(app: &Arc<App>) -> u64 {
    app.guard_rejections.snapshot().values().sum()
}

/// A rejected provider field: the operator's message, the API's
/// error code and the field the failure is about.
///
/// The code is part of the **published** `/api/v1` contract (see
/// `docs/apis/dash.md`): a dashboard branches on it, never on the
/// message. It therefore travels with the message instead of being
/// derived from the field the parser happened to look at — which is
/// what lets the two write paths (`PUT /api/v1/site_providers/{site}`
/// and `PUT /api/v1/site_origin_allow/{site}`) answer the **same**
/// code for the same bad input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFieldError {
    /// The message the operator reads.
    pub message: String,
    /// The API's `error.code`.
    pub code: &'static str,
    /// The API's `error.field` — the offending input.
    pub field: &'static str,
}

impl std::fmt::Display for ProviderFieldError {
    /// The message — the code and the field are metadata, not prose.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The outcome of parsing the provider fields of the site form.
///
/// Cloneable because the write path hands it to the database task
/// that runs the site's write off the async worker (issue #254).
#[derive(Clone)]
pub struct ParsedProvider {
    /// The per-site override. `None` → the site inherits every global
    /// default (no row is written).
    pub over: Option<SiteProviderOverride>,
    /// The manual allow ranges, in their canonical text form.
    pub manual_ranges: Vec<String>,
    /// The first error, if any field was malformed.
    pub error: Option<ProviderFieldError>,
    /// False when the form carried no provider field at all — an API
    /// client that predates the feature must keep working, and an
    /// update must not silently reset the provider configuration the
    /// operator set through the UI.
    pub present: bool,
    /// Whether the form carried the `origin_allow` field.
    ///
    /// A form that omits it must not wipe the site's saved manual
    /// ranges: for a `custom_lb` site they are the only thing the
    /// origin guard has.
    pub origin_allow_present: bool,
    /// The raw submitted values, for the error re-render.
    pub submitted: SubmittedProvider,
}

/// The raw provider fields of the site form.
///
/// Kept verbatim (not parsed) so the error re-render can show the
/// operator exactly what they typed — even when a field failed to
/// parse.
#[derive(Debug, Clone, Default)]
pub struct SubmittedProvider {
    /// The selected provider key (empty = inherit).
    pub provider: String,
    /// The visitor-IP header name.
    pub client_ip_header: String,
    /// The country header name.
    pub country_header: String,
    /// The region header name.
    pub region_header: String,
    /// The guard tri-state (`inherit` / `off` / `on`).
    pub origin_guard: String,
    /// The manual allow ranges, one per line.
    pub origin_allow: String,
}

/// Parse the provider fields of the site form.
///
/// * `provider` — the provider select. An empty value means "inherit
///   the global default".
/// * `client_ip_header`, `country_header`, `region_header` — the
///   custom header names. An empty value means "inherit the global
///   name".
/// * `origin_guard` — the guard tri-state: `inherit` / `off` / `on`.
/// * `origin_allow` — the manual allow ranges, one CIDR per line.
///
/// A malformed CIDR is reported with a message naming the offending
/// value; nothing is stored when the parse fails.
pub fn parse_site_provider(params: &HashMap<String, String>, lang: Lang) -> ParsedProvider {
    const FIELDS: [&str; 6] = [
        "provider",
        "client_ip_header",
        "country_header",
        "region_header",
        "origin_guard",
        "origin_allow",
    ];
    let present = FIELDS.iter().any(|f| params.contains_key(*f));
    let origin_allow_present = params.contains_key("origin_allow");

    let provider = match params.get("provider").map(|v| v.trim()) {
        None | Some("") => None,
        Some(raw) => match raw.parse::<ProviderKey>() {
            Ok(k) => Some(k),
            Err(_) => {
                return ParsedProvider {
                    over: None,
                    manual_ranges: Vec::new(),
                    error: Some(ProviderFieldError {
                        message: lang.tf(
                            "sites.error.invalid_provider",
                            [
                                ("provider", raw.to_string()),
                                ("expected", expected_providers()),
                            ],
                        ),
                        code: "provider_invalid",
                        field: "provider",
                    }),
                    present,
                    origin_allow_present,
                    submitted: SubmittedProvider::default(),
                };
            }
        },
    };

    let origin_guard = match params.get("origin_guard").map(|v| v.trim()) {
        None | Some("") | Some("inherit") => None,
        Some("off") | Some("false") | Some("0") => Some(false),
        Some("on") | Some("true") | Some("1") => Some(true),
        Some(other) => {
            return ParsedProvider {
                over: None,
                manual_ranges: Vec::new(),
                error: Some(ProviderFieldError {
                    message: lang.tf(
                        "sites.error.invalid_origin_guard",
                        [("value", other.to_string())],
                    ),
                    code: "provider_invalid",
                    field: "provider",
                }),
                present,
                origin_allow_present,
                submitted: SubmittedProvider::default(),
            };
        }
    };

    let mut manual_ranges = Vec::new();
    let mut error: Option<ProviderFieldError> = None;
    if let Some(raw) = params.get("origin_allow") {
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // A default route matches every address: it is not a
            // range, it is "allow the whole internet". The guard's
            // allowlist is the one place where that must be refused.
            if pangolin_core::cidr::is_default_route(line) {
                if error.is_none() {
                    error = Some(ProviderFieldError {
                        message: lang.tf(
                            "sites.error.default_route_range",
                            [("value", line.to_string())],
                        ),
                        code: "cidr_default_route",
                        field: "origin_allow",
                    });
                }
                continue;
            }
            match pangolin_core::cidr::normalize_cidr(line) {
                Ok(normalized) => manual_ranges.push(normalized),
                Err(e) => {
                    if error.is_none() {
                        error = Some(ProviderFieldError {
                            message: lang.tf(
                                "sites.error.invalid_source_range",
                                [("error", e.to_string())],
                            ),
                            code: "provider_invalid",
                            field: "provider",
                        });
                    }
                }
            }
        }
    }

    let client_ip_header = non_empty(params.get("client_ip_header"));
    let country_header = non_empty(params.get("country_header"));
    let region_header = non_empty(params.get("region_header"));

    // A site that overrides nothing at all inherits everything: no
    // row is written, so a later change of the global default is
    // picked up.
    let over = if provider.is_none()
        && origin_guard.is_none()
        && client_ip_header.is_none()
        && country_header.is_none()
        && region_header.is_none()
    {
        None
    } else {
        Some(SiteProviderOverride {
            provider,
            client_ip_header,
            country_header,
            region_header,
            origin_guard_enabled: origin_guard,
        })
    };

    ParsedProvider {
        over,
        manual_ranges,
        error,
        present,
        origin_allow_present,
        submitted: SubmittedProvider {
            provider: params
                .get("provider")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            client_ip_header: params.get("client_ip_header").cloned().unwrap_or_default(),
            country_header: params.get("country_header").cloned().unwrap_or_default(),
            region_header: params.get("region_header").cloned().unwrap_or_default(),
            origin_guard: params.get("origin_guard").cloned().unwrap_or_default(),
            origin_allow: params.get("origin_allow").cloned().unwrap_or_default(),
        },
    }
}

/// Check that the origin guard can actually be switched on.
///
/// A provider that publishes no range list (a customer-owned load
/// balancer) and a site with no manual ranges would have an empty
/// allowlist — the guard would then either reject every request or
/// fail open, depending on the implementation. The admin UI refuses
/// the submission instead, so the operator is told what to do.
///
/// A provider that *does* publish ranges is allowed even when the
/// list has not been fetched yet: the guard fails open until the
/// first successful fetch, and the operator can see the list's state
/// on the settings page.
pub fn guard_can_be_enabled(provider: ProviderKey, manual_ranges: &[String]) -> Result<(), String> {
    let publishes = spec(provider).ranges.is_some();
    if publishes || !manual_ranges.is_empty() {
        return Ok(());
    }
    Err(
        "The origin guard cannot be enabled: the provider publishes no source-IP ranges and the \
         site has no manual ranges. Add the load balancer's ranges first."
            .to_string(),
    )
}

/// The trimmed value of a form field, or `None` when it is absent or
/// blank.
fn non_empty(value: Option<&String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// The comma-separated list of the registry's provider keys — used in
/// the "expected one of" error messages.
pub fn expected_providers() -> String {
    ProviderKey::all()
        .iter()
        .map(|k| k.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The number of ranges currently in force for a provider.
pub fn provider_range_count(app: &Arc<App>, key: ProviderKey) -> usize {
    app.provider_ranges
        .load_full()
        .get(&key)
        .map(|s: &Arc<CidrSet>| s.len())
        .unwrap_or(0)
}

/// The label of a provider, in the operator's language.
///
/// The match is exhaustive over [`ProviderKey`], so a provider added
/// to the registry has to get a label in the catalog and the compiler
/// says so right here — instead of the operator seeing a raw registry
/// key in the dropdown.
pub fn provider_label(lang: Lang, key: ProviderKey) -> String {
    match key {
        ProviderKey::Direct => lang.t("common.provider.direct.label").into_owned(),
        ProviderKey::Cloudflare => lang.t("common.provider.cloudflare.label").into_owned(),
        ProviderKey::Fastly => lang.t("common.provider.fastly.label").into_owned(),
        ProviderKey::CloudFront => lang.t("common.provider.cloudfront.label").into_owned(),
        ProviderKey::Bunny => lang.t("common.provider.bunny.label").into_owned(),
        ProviderKey::Akamai => lang.t("common.provider.akamai.label").into_owned(),
        ProviderKey::AzureFrontDoor => lang
            .t("common.provider.azure_front_door.label")
            .into_owned(),
        ProviderKey::Cdn77 => lang.t("common.provider.cdn77.label").into_owned(),
        ProviderKey::Aliyun => lang.t("common.provider.aliyun.label").into_owned(),
        ProviderKey::AliyunEsa => lang.t("common.provider.aliyun_esa.label").into_owned(),
        ProviderKey::TencentCdn => lang.t("common.provider.tencent_cdn.label").into_owned(),
        ProviderKey::EdgeOne => lang.t("common.provider.edgeone.label").into_owned(),
        ProviderKey::CustomLb => lang.t("common.provider.custom_lb.label").into_owned(),
    }
}

/// The description of a provider, in the operator's language.
///
/// The wording is the admin UI's own, so it comes from the catalog
/// rather than from the provider registry — the registry speaks for
/// the gateway, the catalog for the operator.
///
/// The match is exhaustive over [`ProviderKey`], for the same reason
/// as [`provider_label`]: a provider without a description would show
/// an empty box in the dropdown.
pub fn provider_description(lang: Lang, key: ProviderKey) -> String {
    match key {
        ProviderKey::Direct => lang.t("common.provider.direct.description").into_owned(),
        ProviderKey::Cloudflare => lang
            .t("common.provider.cloudflare.description")
            .into_owned(),
        ProviderKey::Fastly => lang.t("common.provider.fastly.description").into_owned(),
        ProviderKey::CloudFront => lang
            .t("common.provider.cloudfront.description")
            .into_owned(),
        ProviderKey::Bunny => lang.t("common.provider.bunny.description").into_owned(),
        ProviderKey::Akamai => lang.t("common.provider.akamai.description").into_owned(),
        ProviderKey::AzureFrontDoor => lang
            .t("common.provider.azure_front_door.description")
            .into_owned(),
        ProviderKey::Cdn77 => lang.t("common.provider.cdn77.description").into_owned(),
        ProviderKey::Aliyun => lang.t("common.provider.aliyun.description").into_owned(),
        ProviderKey::AliyunEsa => lang
            .t("common.provider.aliyun_esa.description")
            .into_owned(),
        ProviderKey::TencentCdn => lang
            .t("common.provider.tencent_cdn.description")
            .into_owned(),
        ProviderKey::EdgeOne => lang.t("common.provider.edgeone.description").into_owned(),
        ProviderKey::CustomLb => lang.t("common.provider.custom_lb.description").into_owned(),
    }
}

/// Every provider of the registry, as the site form's dropdown shows
/// them.
pub fn provider_options(lang: Lang) -> Vec<crate::templates::ProviderOption> {
    ProviderKey::all()
        .iter()
        .map(|key| {
            let key = *key;
            crate::templates::ProviderOption {
                key: key.as_str(),
                label: provider_label(lang, key),
                description: provider_description(lang, key),
            }
        })
        .collect()
}

/// The provider configuration of one site, as the site form shows it.
///
/// `site_name` is `None` for a site that does not exist yet — the
/// form then shows the global defaults.
pub async fn site_provider_view(
    app: &Arc<App>,
    site_name: Option<&str>,
) -> crate::templates::sites::SiteProviderView {
    let global_cfg = app.system_config.load_full();
    let global = GlobalProviderConfig::from_system_config(&global_cfg);

    let (over, ranges) = match site_name {
        None => (SiteProviderOverride::default(), Vec::new()),
        Some(name) => {
            // The reads run on the blocking pool (issue #254).
            let key = name.to_string();
            let (over, ranges) = app
                .with_db_or(move |db| {
                    let over = pangolin_core::db::get_site_provider(db, &key)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let ranges = pangolin_core::db::list_site_origin_allow(db)
                        .ok()
                        .unwrap_or_default()
                        .remove(&key)
                        .unwrap_or_default();
                    (over, ranges)
                })
                .await;
            (over, ranges)
        }
    };

    provider_view_for(app, global, over, ranges).await
}

/// The provider view of a site, built from an explicit override and
/// the manual ranges.
///
/// The submitted values are used as-is, so the error re-render can
/// show the operator what they typed instead of the stored state.
async fn provider_view_for(
    app: &Arc<App>,
    global: GlobalProviderConfig,
    over: SiteProviderOverride,
    ranges: Vec<String>,
) -> crate::templates::sites::SiteProviderView {
    let effective = global.resolve(&over);
    let (range_count, last_fetch) = provider_range_state(app, effective.provider).await;
    // The published table, read once — a provider without ranges
    // answers with the shared empty set (issue #331).
    let published = app.provider_ranges.load_full();
    let provider_ranges = ranges_for(&published, effective.provider);

    crate::templates::sites::SiteProviderView {
        provider: over
            .provider
            .map(|k| k.as_str().to_string())
            .unwrap_or_default(),
        global_provider: global.provider.as_str().to_string(),
        client_ip_header: over.client_ip_header.clone().unwrap_or_default(),
        country_header: over.country_header.clone().unwrap_or_default(),
        region_header: over.region_header.clone().unwrap_or_default(),
        origin_guard: match over.origin_guard_enabled {
            None => "inherit".to_string(),
            Some(false) => "off".to_string(),
            Some(true) => "on".to_string(),
        },
        origin_allow: ranges.join("\n"),
        effective_provider: effective.provider.as_str().to_string(),
        effective_range_count: range_count,
        effective_last_fetch: last_fetch.unwrap_or_default(),
        // The effective guard state and whether the effective
        // allowlist has anything in it — the guard fails open on an
        // empty allowlist, so the operator has to see that.
        effective_guard_enabled: effective.origin_guard_enabled,
        allowlist_empty: effective.has_empty_allowlist(provider_ranges),
        manual_range_count: ranges.len(),
    }
}

/// The provider view of a site, built from the **submitted** form.
///
/// Used by the error re-render: the operator's typed values must
/// survive a validation error, exactly like the rate-limit fields.
///
/// The raw submitted strings are used verbatim — even when the parse
/// failed, so the operator sees what they typed rather than a blank
/// field.
pub async fn provider_view_from_submitted(
    app: &Arc<App>,
    site_name: Option<&str>,
    parsed: &ParsedProvider,
) -> crate::templates::sites::SiteProviderView {
    if !parsed.present {
        return site_provider_view(app, site_name).await;
    }
    let mut view = site_provider_view(app, site_name).await;
    view.provider = parsed.submitted.provider.clone();
    view.client_ip_header = parsed.submitted.client_ip_header.clone();
    view.country_header = parsed.submitted.country_header.clone();
    view.region_header = parsed.submitted.region_header.clone();
    view.origin_guard = parsed.submitted.origin_guard.clone();
    view.origin_allow = parsed.submitted.origin_allow.clone();

    // The effective state is recomputed from the parsed override —
    // but only when the parse succeeded. Otherwise the stored view's
    // effective state is the honest answer.
    if let Some(over) = &parsed.over {
        let global_cfg = app.system_config.load_full();
        let global = GlobalProviderConfig::from_system_config(&global_cfg);
        let effective = global.resolve(over);
        let (range_count, last_fetch) = provider_range_state(app, effective.provider).await;
        let published = app.provider_ranges.load_full();
        let provider_ranges = ranges_for(&published, effective.provider);
        view.effective_provider = effective.provider.as_str().to_string();
        view.effective_range_count = range_count;
        view.effective_last_fetch = last_fetch.unwrap_or_default();
        view.effective_guard_enabled = effective.origin_guard_enabled;
        view.allowlist_empty = effective.has_empty_allowlist(provider_ranges);
        view.manual_range_count = parsed.manual_ranges.len();
    }
    view
}

/// The state of one provider's published range list: the number of
/// ranges in force and when the list was last fetched.
///
/// The count comes from the in-memory set (what the guard actually
/// uses); the timestamp comes from the persisted row.
pub async fn provider_range_state(app: &Arc<App>, key: ProviderKey) -> (usize, Option<String>) {
    let count = provider_range_count(app, key);
    // The read runs on the blocking pool (issue #254).
    let rows = app
        .with_db_or(|db| pangolin_core::db::list_provider_ip_lists(db).unwrap_or_default())
        .await;
    let fetched_at = rows
        .iter()
        .filter(|r| r.provider == key)
        .map(|r| r.fetched_at)
        .max()
        .map(|t| t.to_rfc3339());
    (count, fetched_at)
}

#[cfg(test)]
mod tests;
