//! Sites full-page renders.
//!
//! GET handlers for `/sites`, `/sites/new`, `/sites/edit`. Error-path
//! re-renders (called from `mutate.rs`) live here too because they
//! produce a full page response, even though they're not themselves
//! registered in the dispatch table.

use askama::Template;
use std::collections::BTreeSet;
use std::sync::Arc;

use bytes::Bytes;
use http::Response;
use http_body_util::Full;

use crate::App;
use crate::i18n::Lang;
use crate::routes::helpers::{bad_request_page, tab_of};
use crate::routes::provider::{
    ParsedProvider, provider_options, provider_view_from_submitted, site_provider_view,
};
use crate::routes::ratelimit::known_bot_options;
use crate::templates::{SitesEditTemplate, SitesListTemplate, SitesNewTemplate};
use pangolin_core::ratelimit::RateLimitPolicy;

type Resp = Response<Full<Bytes>>;

/// The tabs of the site form, in the order the strip shows them
/// (issue #386).
const SITE_TABS: &[&str] = &["basic", "limiter", "cdn", "bots", "pages"];

/// The tab of the site's name and backend address.
const TAB_BASIC: &str = "basic";

/// The tab of the rate-limit policy.
const TAB_LIMITER: &str = "limiter";

/// The tab of the front CDN and the origin guard.
const TAB_CDN: &str = "cdn";

/// The tab a failed submission comes back to.
///
/// The panel that holds the offending field is the one the operator has
/// to see: the name and the backend live in the first panel, the
/// rate-limit numbers in the second, the provider and the origin guard
/// in the third. A failure that belongs to no field (a database error)
/// keeps the tab the operator was on.
pub(super) fn error_tab(field_error: Option<&str>, submitted: Option<&str>) -> &'static str {
    match field_error {
        Some("name") | Some("backend") => TAB_BASIC,
        Some("rate_limit") => TAB_LIMITER,
        Some("provider") | Some("origin_allow") => TAB_CDN,
        _ => tab_of(submitted, SITE_TABS),
    }
}

fn ok_html(body: String) -> http::Result<Resp> {
    Ok(Response::builder()
        .status(200)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(Full::new(Bytes::from(body)))
        .unwrap())
}

fn bad_request(lang: Lang, message: &str) -> Resp {
    bad_request_page(lang, message, "/sites", &lang.t("common.back_to_sites"))
}

pub async fn render(app: &Arc<App>, csrf: &str, lang: Lang) -> http::Result<Resp> {
    // The read runs on the blocking pool (issue #254).
    let sites = app
        .with_db_or(|db| pangolin_core::db::list_sites(db).unwrap_or_default())
        .await;
    let html = SitesListTemplate {
        sites,
        active_nav: "sites",
        lang,
    }
    .render()
    .unwrap();
    ok_html(crate::render_with_assets_and_csrf(html, csrf))
}

/// Render the New site page.
pub async fn render_create_page(
    app: &Arc<App>,
    csrf: &str,
    lang: Lang,
    tab: Option<&str>,
) -> http::Result<Resp> {
    // The read runs on the blocking pool (issue #254).
    let tunnels = app
        .with_db_or(|db| pangolin_core::db::list_tuns(db).unwrap_or_default())
        .await;
    let html = SitesNewTemplate {
        site: None,
        error: None,
        field_error: None,
        active_nav: "sites",
        tunnels,
        action: "create",
        rate_limit: RateLimitPolicy::default(),
        known_bots: known_bot_options(app),
        rate_limit_bots: BTreeSet::new(),
        provider_view: site_provider_view(app, None).await,
        providers: provider_options(lang),
        active_tab: tab_of(tab, SITE_TABS),
        lang,
    }
    .render()
    .unwrap();
    ok_html(crate::render_with_assets_and_csrf(html, csrf))
}

/// Render the Edit site page, prefilled with the named site.
pub async fn render_edit_page(
    app: &Arc<App>,
    name: Option<String>,
    csrf: &str,
    lang: Lang,
    tab: Option<&str>,
) -> http::Result<Resp> {
    let name = match name {
        Some(n) if !n.is_empty() => n,
        _ => {
            return Ok(bad_request(lang, &lang.t("sites.error.missing_name")));
        }
    };
    // The reads run on the blocking pool, under one connection
    // (issue #254).
    let key = name.clone();
    let (sites, tunnels, rate_limit, rate_limit_bots) = app
        .with_db_or(move |db| {
            let sites = pangolin_core::db::list_sites(db).unwrap_or_default();
            let tunnels = pangolin_core::db::list_tuns(db).unwrap_or_default();
            // Issue #117: the per-site rate-limit policy.
            let rate_limit = pangolin_core::db::get_site_rate_limit(db, &key)
                .ok()
                .flatten()
                .unwrap_or_default();
            // Issue #131: the site's bot-limited list — the boxes that are
            // pre-checked on the form.
            let rate_limit_bots =
                pangolin_core::db::get_site_rate_limit_bots(db, &key).unwrap_or_default();
            (sites, tunnels, rate_limit, rate_limit_bots)
        })
        .await;
    let site = sites.into_iter().find(|s| s.name == name);
    let html = SitesEditTemplate {
        site,
        error: None,
        field_error: None,
        active_nav: "sites",
        tunnels,
        action: "update",
        rate_limit,
        known_bots: known_bot_options(app),
        rate_limit_bots,
        provider_view: site_provider_view(app, Some(&name)).await,
        providers: provider_options(lang),
        active_tab: tab_of(tab, SITE_TABS),
        lang,
    }
    .render()
    .unwrap();
    ok_html(crate::render_with_assets_and_csrf(html, csrf))
}

/// The site-form values a re-render shows.
///
/// Grouped into one value because the form carries four independent
/// pieces of state (the site, the policy, the bot list and the
/// provider fields) that always travel together.
pub(super) struct FormContext<'a> {
    /// The prefill site — the operator's submitted input.
    pub site: Option<pangolin_core::types::Site>,
    /// The rate-limit policy to show.
    pub rate_limit: RateLimitPolicy,
    /// The site's bot-limited list — the boxes that are pre-checked
    /// (issue #131).
    pub rate_limit_bots: BTreeSet<String>,
    /// The provider fields the operator submitted, if any.
    pub provider: Option<&'a ParsedProvider>,
}

/// Re-render the New site page with an inline error and prefilled user
/// input. Called from `mutate::handle_create` on validation failure so
/// the user doesn't lose their input.
pub(super) async fn render_create_page_with_error(
    app: &Arc<App>,
    ctx: FormContext<'_>,
    error: &str,
    field_error: Option<&'static str>,
    csrf: &str,
    lang: Lang,
    tab: Option<&str>,
) -> http::Result<Resp> {
    // The read runs on the blocking pool (issue #254).
    let tunnels = app
        .with_db_or(|db| pangolin_core::db::list_tuns(db).unwrap_or_default())
        .await;
    // The operator's typed provider fields are kept, exactly like the
    // rate-limit fields: they only have to fix the one that was
    // wrong.
    let provider_view = match ctx.provider {
        Some(parsed) => provider_view_from_submitted(app, None, parsed).await,
        None => site_provider_view(app, None).await,
    };
    let html = SitesNewTemplate {
        site: ctx.site,
        error: Some(error),
        field_error,
        active_nav: "sites",
        tunnels,
        action: "create",
        rate_limit: ctx.rate_limit,
        known_bots: known_bot_options(app),
        rate_limit_bots: ctx.rate_limit_bots,
        provider_view,
        providers: provider_options(lang),
        active_tab: error_tab(field_error, tab),
        lang,
    }
    .render()
    .unwrap();
    ok_html(crate::render_with_assets_and_csrf(html, csrf))
}

/// Re-render the Edit site page with an inline error and prefilled user
/// input. Called from `mutate::handle_update` on validation failure.
pub(super) async fn render_edit_page_with_error(
    app: &Arc<App>,
    ctx: FormContext<'_>,
    error: &str,
    field_error: Option<&'static str>,
    csrf: &str,
    lang: Lang,
    tab: Option<&str>,
) -> http::Result<Resp> {
    // The read runs on the blocking pool (issue #254).
    let tunnels = app
        .with_db_or(|db| pangolin_core::db::list_tuns(db).unwrap_or_default())
        .await;
    let site_name = ctx
        .site
        .as_ref()
        .map(|s| s.name.clone())
        .unwrap_or_default();
    // The operator's typed provider fields are kept, exactly like the
    // rate-limit fields: they only have to fix the one that was
    // wrong.
    let provider_view = match ctx.provider {
        Some(parsed) => provider_view_from_submitted(app, Some(&site_name), parsed).await,
        None => site_provider_view(app, Some(&site_name)).await,
    };
    let html = SitesEditTemplate {
        site: ctx.site,
        error: Some(error),
        field_error,
        active_nav: "sites",
        tunnels,
        action: "update",
        rate_limit: ctx.rate_limit,
        known_bots: known_bot_options(app),
        rate_limit_bots: ctx.rate_limit_bots,
        provider_view,
        providers: provider_options(lang),
        active_tab: error_tab(field_error, tab),
        lang,
    }
    .render()
    .unwrap();
    ok_html(crate::render_with_assets_and_csrf(html, csrf))
}

// (No re-exports needed — `mutate` imports its own helpers via
// `super::helpers::parse_form`.)
