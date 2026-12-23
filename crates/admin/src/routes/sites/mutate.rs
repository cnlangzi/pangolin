//! Sites POST / PUT / DELETE handlers.
//!
//! On validation failure each handler rebuilds a prefill `Site` from the
//! submitted form and re-renders the page with an inline error via the
//! helpers in `pages.rs`. On success the response is a 302 to `/sites`.

use std::collections::BTreeSet;
use std::sync::Arc;

use bytes::Bytes;
use http::Response;
use http_body_util::Full;

use crate::App;
use crate::i18n::Lang;
use crate::redirect_response;
use crate::routes::ratelimit::{merge_bot_list, renderable_bot_ids};
use pangolin_core::types::Site;

use super::helpers::{parse_site_form, site_prefill};
use super::pages::{FormContext, render_create_page_with_error, render_edit_page_with_error};
use crate::routes::helpers::{bad_request_page, parse_form};

type Resp = Response<Full<Bytes>>;

pub async fn handle_create(
    app: &Arc<App>,
    body: &[u8],
    csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    let params = parse_form(body);
    let name = params.get("name").cloned().unwrap_or_default();
    // The provider of the global configuration — a site that overrides
    // nothing inherits it, and the origin guard needs an allowlist.
    let global_provider = app.system_config.load().provider;
    // The whole form is validated by one shared parser (issue #185):
    // the JSON API validates through the very same function, so the
    // two surfaces can never drift apart.
    let parsed = match parse_site_form(&params, &name, None, global_provider, lang) {
        Ok(p) => p,
        Err(e) => {
            let submitted_bots = e.rate_limit_bots.clone().unwrap_or_default();
            return render_create_page_with_error(
                app,
                FormContext {
                    site: Some(site_prefill(&params, &name)),
                    rate_limit: e.rate_limit,
                    rate_limit_bots: submitted_bots,
                    provider: Some(&e.provider),
                },
                &e.message,
                e.field,
                csrf,
                lang,
                params.get("tab").map(String::as_str),
            )
            .await;
        }
    };
    // The site's stored list, read before the write: the ids the form
    // cannot show have to survive the save (see `merge_bot_list`).
    //
    // The read runs on the blocking pool (issue #254).
    let key = name.clone();
    let stored_bots: BTreeSet<String> = app
        .with_db_or(move |db| {
            pangolin_core::db::get_site_rate_limit_bots(db, &key).unwrap_or_default()
        })
        .await;

    let site = Site {
        name: parsed.name.clone(),
        backend: parsed.backend.clone(),
        enabled: true,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        host_mode: parsed.host_mode,
        host_custom: parsed.host_custom.clone(),
        domain_count: 0,
    };

    // The page the operator gets when the write failed: the form's
    // own values, so nothing has to be retyped.
    let error_context = FormContext {
        site: Some(site_prefill(&params, &name)),
        rate_limit: parsed.rate_limit.clone().unwrap_or_default(),
        // A submission that carried no list leaves the
        // stored one alone — the re-render has to show
        // it, or the operator would uncheck every box by
        // accident.
        rate_limit_bots: parsed
            .rate_limit_bots
            .clone()
            .unwrap_or_else(|| stored_bots.clone()),
        provider: Some(&parsed.provider),
    };

    // The write runs on the blocking pool, under one connection: the
    // site's row, its policy, its provider and its bot list belong to
    // the same write (issue #254).
    let app_for_db = app.clone();
    let name_for_db = name.clone();
    let rate_limit = parsed.rate_limit.clone();
    let rate_limit_bots = parsed.rate_limit_bots.clone();
    let provider = parsed.provider.clone();
    let stored_bots_for_db = stored_bots.clone();
    let written = app
        .with_db(move |db| {
            let result = pangolin_core::db::upsert_site(db, &site);
            // The policy is only written when the site itself was written —
            // a failed site write must not leave an orphaned policy row.
            let limit_result = match &result {
                Ok(()) => rate_limit
                    .as_ref()
                    .map(|p| pangolin_core::db::upsert_site_rate_limit(db, &name_for_db, p)),
                Err(_) => None,
            };
            let provider_result = match &result {
                Ok(()) => save_provider(db, &name_for_db, &provider),
                Err(_) => None,
            };
            let bots_result = save_bot_list(
                db,
                &app_for_db,
                &name_for_db,
                &result,
                rate_limit_bots.as_ref(),
                &stored_bots_for_db,
            );
            (result, limit_result, provider_result, bots_result)
        })
        .await;
    let (result, limit_result, provider_result, bots_result) = match written {
        Ok(written) => written,
        Err(e) => {
            log::warn!("sites: the write of {name} panicked: {e}");
            return render_create_page_with_error(
                app,
                error_context,
                &format!("Database error: {e}"),
                None,
                csrf,
                lang,
                params.get("tab").map(String::as_str),
            )
            .await;
        }
    };

    match result {
        Ok(()) => {
            if let Some(Err(e)) = limit_result {
                log::warn!("rate limit policy for {name} not saved: {e}");
            }
            if let Some(Err(e)) = provider_result {
                log::warn!("provider configuration for {name} not saved: {e}");
            }
            if let Some(Err(e)) = bots_result {
                log::warn!("rate limit bot list for {name} not saved: {e}");
            }
            app.reload_indexes().await;
            Ok(redirect_response("/sites"))
        }
        Err(e) => {
            render_create_page_with_error(
                app,
                error_context,
                &format!("Database error: {}", e),
                None,
                csrf,
                lang,
                params.get("tab").map(String::as_str),
            )
            .await
        }
    }
}

pub async fn handle_update(
    app: &Arc<App>,
    name: Option<String>,
    body: &[u8],
    csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    let name = match name {
        Some(n) if !n.is_empty() => n,
        _ => {
            return Ok(bad_request_page(
                lang,
                &lang.t("sites.error.missing_name"),
                "/sites",
                &lang.t("common.back_to_sites"),
            ));
        }
    };
    let params = parse_form(body);

    // The site's stored state, read before the write: the rate-limit
    // policy supplies the custom error pages the submission did not
    // mention, and the bot list supplies the ids the form cannot show
    // (see `merge_bot_list`).
    let (stored_policy, stored_bots) = {
        // The reads run on the blocking pool, under one connection
        // (issue #254).
        let key = name.clone();
        app.with_db_or(move |db| {
            let policy = pangolin_core::db::get_site_rate_limit(db, &key)
                .ok()
                .flatten();
            let bots = pangolin_core::db::get_site_rate_limit_bots(db, &key).unwrap_or_default();
            (policy, bots)
        })
        .await
    };
    // For edit mode, fetch the existing site once so we can fall back to
    // its backend when the submission was empty (better UX than a
    // blanked-out form on the error path).
    let existing_backend: Option<String> = {
        // The read runs on the blocking pool (issue #254).
        let key = name.clone();
        app.with_db_or(move |db| {
            pangolin_core::db::get_site(db, &key)
                .ok()
                .flatten()
                .map(|s| s.backend)
        })
        .await
    };
    let global_provider = app.system_config.load().provider;
    let parsed = match parse_site_form(
        &params,
        &name,
        stored_policy.as_ref(),
        global_provider,
        lang,
    ) {
        Ok(p) => p,
        Err(e) => {
            // The bot ids the re-rendered form shows as checked: the
            // submitted ones, or the stored ones when the submission
            // carried no list.
            let submitted_bots = e
                .rate_limit_bots
                .clone()
                .unwrap_or_else(|| stored_bots.clone());
            let mut prefill = site_prefill(&params, &name);
            if prefill.backend.is_empty()
                && let Some(backend) = existing_backend.clone()
            {
                prefill.backend = backend;
            }
            return render_edit_page_with_error(
                app,
                FormContext {
                    site: Some(prefill),
                    rate_limit: e.rate_limit,
                    rate_limit_bots: submitted_bots,
                    provider: Some(&e.provider),
                },
                &e.message,
                e.field,
                csrf,
                lang,
                params.get("tab").map(String::as_str),
            )
            .await;
        }
    };

    let site = Site {
        name: parsed.name.clone(),
        backend: parsed.backend.clone(),
        enabled: true,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        host_mode: parsed.host_mode,
        host_custom: parsed.host_custom.clone(),
        domain_count: 0,
    };

    // The page the operator gets when the write failed: the form's
    // own values, so nothing has to be retyped.
    let error_context = FormContext {
        site: Some({
            let mut prefill = site_prefill(&params, &name);
            if prefill.backend.is_empty()
                && let Some(backend) = existing_backend.clone()
            {
                prefill.backend = backend;
            }
            prefill
        }),
        rate_limit: parsed.rate_limit.clone().unwrap_or_default(),
        // A submission that carried no list leaves the
        // stored one alone — the re-render has to show
        // it, or the operator would uncheck every box by
        // accident.
        rate_limit_bots: parsed
            .rate_limit_bots
            .clone()
            .unwrap_or_else(|| stored_bots.clone()),
        provider: Some(&parsed.provider),
    };

    // The write runs on the blocking pool, under one connection: the
    // site's row, its policy, its provider and its bot list belong to
    // the same write (issue #254).
    let app_for_db = app.clone();
    let name_for_db = name.clone();
    let rate_limit = parsed.rate_limit.clone();
    let rate_limit_bots = parsed.rate_limit_bots.clone();
    let provider = parsed.provider.clone();
    let stored_bots_for_db = stored_bots.clone();
    let written = app
        .with_db(move |db| {
            let result = pangolin_core::db::upsert_site(db, &site);
            // The policy is only written when the site itself was written —
            // a failed site write must not leave an orphaned policy row.
            let limit_result = match &result {
                Ok(()) => rate_limit
                    .as_ref()
                    .map(|p| pangolin_core::db::upsert_site_rate_limit(db, &name_for_db, p)),
                Err(_) => None,
            };
            let provider_result = match &result {
                Ok(()) => save_provider(db, &name_for_db, &provider),
                Err(_) => None,
            };
            let bots_result = save_bot_list(
                db,
                &app_for_db,
                &name_for_db,
                &result,
                rate_limit_bots.as_ref(),
                &stored_bots_for_db,
            );
            (result, limit_result, provider_result, bots_result)
        })
        .await;
    let (result, limit_result, provider_result, bots_result) = match written {
        Ok(written) => written,
        Err(e) => {
            log::warn!("sites: the write of {name} panicked: {e}");
            return render_edit_page_with_error(
                app,
                error_context,
                &format!("Database error: {e}"),
                None,
                csrf,
                lang,
                params.get("tab").map(String::as_str),
            )
            .await;
        }
    };

    match result {
        Ok(()) => {
            if let Some(Err(e)) = limit_result {
                log::warn!("rate limit policy for {name} not saved: {e}");
            }
            if let Some(Err(e)) = provider_result {
                log::warn!("provider configuration for {name} not saved: {e}");
            }
            if let Some(Err(e)) = bots_result {
                log::warn!("rate limit bot list for {name} not saved: {e}");
            }
            app.reload_indexes().await;
            Ok(redirect_response("/sites"))
        }
        Err(e) => {
            render_edit_page_with_error(
                app,
                error_context,
                &format!("Database error: {}", e),
                None,
                csrf,
                lang,
                params.get("tab").map(String::as_str),
            )
            .await
        }
    }
}

/// Persist the provider configuration of a site.
///
/// A site that overrides nothing at all has its row removed, so it
/// keeps following the global defaults. A form that carried no
/// provider field is left alone entirely — an API client that
/// predates the feature must not wipe the operator's configuration.
fn save_provider(
    db: &rusqlite::Connection,
    site_name: &str,
    parsed: &crate::routes::provider::ParsedProvider,
) -> Option<rusqlite::Result<()>> {
    if !parsed.present {
        return None;
    }
    let result = match &parsed.over {
        Some(over) => pangolin_core::db::upsert_site_provider(db, site_name, over),
        None => pangolin_core::db::delete_site_provider(db, site_name).map(|_| ()),
    };
    let result = match result {
        Ok(()) => {
            // The manual ranges are the whole set of the site, so
            // replacing them is right — but only when the form
            // actually carried the field. An API client that posts
            // only the provider must not wipe the saved ranges (for
            // a `custom_lb` site they are the only thing the guard
            // has).
            if parsed.origin_allow_present {
                pangolin_core::db::replace_site_origin_allow(db, site_name, &parsed.manual_ranges)
            } else {
                Ok(())
            }
        }
        Err(e) => Err(e),
    };
    Some(result)
}

/// Persist the site's bot-limited list (issue #131).
///
/// The list is written only after the site row itself was written —
/// a failed site write must not leave an orphaned list. A submission
/// that carried no list at all leaves the stored list untouched.
///
/// The stored ids the form cannot show survive the save (see
/// [`merge_bot_list`]): the operator has no way to manage them
/// through the form, so an unrelated save must not silently drop
/// them.
fn save_bot_list(
    db: &rusqlite::Connection,
    app: &Arc<App>,
    site_name: &str,
    site_result: &rusqlite::Result<()>,
    submitted: Option<&BTreeSet<String>>,
    stored: &BTreeSet<String>,
) -> Option<rusqlite::Result<()>> {
    if site_result.is_err() {
        return None;
    }
    let submitted = submitted?;
    let bots = merge_bot_list(submitted, stored, &renderable_bot_ids(app));
    Some(pangolin_core::db::set_site_rate_limit_bots(
        db, site_name, &bots,
    ))
}

// NOTE: `handle_delete` is the legacy form-POST endpoint. It will be removed
// once all admin UIs migrate to the HTMX `hx-delete` button (see
// `api_handle_delete` below and the `templates/components/_hx_delete_button.html`
// partial). Tracked by issue #48.
pub async fn handle_delete(
    app: &Arc<App>,
    name: Option<String>,
    _csrf: &str,
    _lang: Lang,
) -> http::Result<Resp> {
    if let Some(n) = name
        && !n.is_empty()
    {
        let _ = app
            .with_db_res(move |db| pangolin_core::db::delete_site(db, &n))
            .await;
        app.reload_indexes().await;
    }
    Ok(redirect_response("/sites"))
}

/// HTMX `DELETE /api/sites/{name}` — returns an empty 200 body so HTMX
/// (with `hx-swap="delete"`) can drop the row without a full page reload.
///
/// This is the unified delete endpoint for sites; the form-POST
/// `/sites/delete` route above is kept for now as a fallback during the
/// migration window (issue #48).
pub async fn api_handle_delete(
    app: &Arc<App>,
    name: String,
    _csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    if name.is_empty() {
        return Ok(crate::not_found(lang));
    }
    let _ = app
        .with_db_res(move |db| pangolin_core::db::delete_site(db, &name))
        .await;
    app.reload_indexes().await;
    Ok(Response::builder()
        .status(200)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(Full::new(Bytes::new()))
        .unwrap())
}

#[cfg(test)]
mod tests;
