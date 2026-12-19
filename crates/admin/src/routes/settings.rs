//! Settings page — `/settings` (GET + POST).
//!
//! Operator-facing HTML form for the system_config singleton
//! (fix-client-ip). Renders on GET; on POST validates via
//! [`super::system::parse_system_config_form`] (shared with the
//! JSON API at `/api/system/config`), persists via
//! [`super::system::save_system_config`], and either 302s back to
//! `/settings` on success or re-renders the form with an inline
//! error on failure (so the operator can fix the input without
//! losing what they typed).
//!
//! The page carries three panels — the gateway settings, the IP
//! reputation settings and the dashboard channel's — and shows one of
//! them at a time (issue #364). The tab is a **link**:
//! `/settings?tab=gateway`, `/settings?tab=reputation`,
//! `/settings?tab=dashboard`. The three panels are all rendered into
//! the same HTML; the ones that are not the active tab carry the
//! `hidden` attribute.
//!
//! CSRF is enforced globally in `lib.rs` for every POST.

use std::sync::Arc;

use askama::Template;

use crate::i18n::Lang;
use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::Full;
use pangolin_core::{App, SystemConfig};

use super::helpers::ok_html_no_store;
use super::provider::{provider_options, provider_range_statuses, total_guard_rejections};
use super::system::{parse_system_config_form_merged, save_system_config};
use crate::render_with_assets_and_csrf;
use crate::templates::SettingsTemplate;
use crate::templates::settings::{BadbotsSettingsView, DashboardApiView};

/// The tab of the gateway settings.
pub const TAB_GATEWAY: &str = "gateway";
/// The tab of the IP reputation settings.
pub const TAB_REPUTATION: &str = "reputation";
/// The tab of the dashboard channel's settings.
pub const TAB_DASHBOARD: &str = "dashboard";

/// The tab a request asks for.
///
/// An unknown or missing value falls back to the gateway tab: the
/// page has to render something, and the gateway settings are the
/// ones an operator opens the page for.
fn tab_of(raw: Option<&str>) -> &'static str {
    match raw {
        Some(TAB_REPUTATION) => TAB_REPUTATION,
        Some(TAB_DASHBOARD) => TAB_DASHBOARD,
        _ => TAB_GATEWAY,
    }
}

/// The URL of a tab — where a POST redirects to and where the tab
/// bar links to.
fn tab_url(tab: &str) -> String {
    format!("/settings?tab={tab}")
}

/// Render the settings page.
///
/// `tab` names the panel that is open; the other two are rendered
/// with the `hidden` attribute. The three error slots are one per
/// panel: a message about the bearer token belongs next to the token
/// field, not in a panel the operator did not submit.
///
/// The response carries `Cache-Control: no-store`: the page shows
/// the bearer token in cleartext, so a browser (or a proxy) must not
/// keep a copy of it.
async fn render_page(
    app: &Arc<App>,
    csrf: &str,
    tab: &str,
    error: Option<&str>,
    badbots_error: Option<&str>,
    dashboard_error: Option<&str>,
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let cfg = app.system_config.load_full();
    // The provider radio group is generated from the registry, so a
    // provider added to it appears without touching the template.
    let providers = provider_options(lang);
    // The IP reputation settings (issue #141) live in the database.
    // A read failure must not take the whole settings page down — the
    // card falls back to the documented defaults.
    let badbots = match app.badbots_settings().await {
        Ok(s) => BadbotsSettingsView {
            enabled: s.enabled,
            evidence_policy: s.evidence_policy.as_str(),
            abuseipdb_key_configured: s.abuseipdb_api_key.is_some(),
            crowdsec_key_configured: s.crowdsec_api_key.is_some(),
            updated_at: s.updated_at.to_rfc3339(),
            revision: s.revision,
            synced_revision: s.synced_revision,
        },
        Err(e) => {
            log::warn!("settings: reading the badbots configuration failed: {e}");
            BadbotsSettingsView {
                enabled: true,
                evidence_policy: "lenient",
                abuseipdb_key_configured: false,
                crowdsec_key_configured: false,
                updated_at: String::new(),
                revision: 0,
                synced_revision: 0,
            }
        }
    };
    let template = SettingsTemplate {
        provider: cfg.provider.as_str(),
        providers,
        pgl_headers_enabled: cfg.pgl_headers_enabled,
        // The header keys are rendered as plain text inputs; an
        // unset key renders as an empty field ("not configured").
        client_ip_header: cfg.client_ip_header.as_deref().unwrap_or(""),
        client_country_header: cfg.client_country_header.as_deref().unwrap_or(""),
        client_region_header: cfg.client_region_header.as_deref().unwrap_or(""),
        origin_guard_enabled: cfg.origin_guard_enabled,
        provider_ranges: provider_range_statuses(app, lang).await,
        guard_rejections: total_guard_rejections(app),
        updated_at: cfg.updated_at.to_rfc3339(),
        revision: cfg.revision,
        synced_revision: cfg.synced_revision,
        badbots,
        dashboard: dashboard_view(app).await,
        active_tab: tab,
        error,
        badbots_error,
        dashboard_error,
        active_nav: "settings",
        lang,
    };
    ok_html_no_store(render_with_assets_and_csrf(
        template.render().unwrap(),
        csrf,
    ))
}

/// `GET /settings` — render the form with the current values.
///
/// `tab` is the `?tab=` query parameter. An unknown value falls back
/// to the gateway tab.
pub async fn handle_render_settings(
    app: &Arc<App>,
    csrf: &str,
    tab: Option<&str>,
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    render_page(app, csrf, tab_of(tab), None, None, None, lang).await
}

/// The dashboard channel's settings as the page shows them.
///
/// A gateway that has never been set up has no row yet — the card
/// then shows the empty state and the operator has to restart the
/// gateway once (the row is seeded on the first boot).
async fn dashboard_view(app: &Arc<App>) -> DashboardApiView {
    // The read runs on the blocking pool (issue #254).
    let row = app
        .with_db_or(|db| pangolin_core::db::get_api_config(db).unwrap_or(None))
        .await;
    // The channel's state is in-memory (issue #262): the node dials
    // **out**, so the subscription is not visible from the socket
    // table and the node publishes it here.
    let status = app.dashboard_status();
    // The node id is the machine's hostname, read at runtime
    // (issue #364) — it is not stored anywhere.
    let node_id = pangolin_core::node_id();
    match row {
        Some(row) => {
            // The effective address is read before the row is moved.
            let effective_dash_api = row.effective_dash_api().to_string();
            let has_token = !row.token.is_empty();
            DashboardApiView {
                node_id,
                dash_api: row.dash_api,
                effective_dash_api,
                token: row.token,
                has_token,
                online: status.online,
                last_handshake_at: status.last_handshake_at.unwrap_or_default(),
                last_error: status.last_error.unwrap_or_default(),
            }
        }
        None => DashboardApiView {
            node_id,
            dash_api: String::new(),
            effective_dash_api: pangolin_core::db::DEFAULT_DASH_API.to_string(),
            token: String::new(),
            has_token: false,
            online: false,
            last_handshake_at: String::new(),
            last_error: String::new(),
        },
    }
}

/// `POST /settings/dashboard` — the dashboard channel's settings.
///
/// The bearer token is rendered **in cleartext** (issue #364): the
/// operator has to be able to read the credential the dashboard handed
/// them. The field's meaning is:
///
/// * a value → the token is replaced by it;
/// * an empty field → the token is **cleared**;
/// * no field at all → the stored token is kept.
///
/// The token is read with the **form encoding's own rule** for `+`:
/// a `+` in the body is a space, and a literal plus arrives
/// percent-encoded (`%2B`). That is what a browser sends — the
/// `application/x-www-form-urlencoded` serializer percent-encodes
/// everything but the unreserved characters and writes a space as a
/// `+` — so a token that carries a plus round-trips byte for byte,
/// and a token pasted with a stray space is trimmed instead of being
/// silently rewritten into a different credential. A client that
/// wants a literal plus in a non-browser body has to write `%2B`,
/// exactly as the content type says.
pub async fn handle_update_dashboard(
    app: &Arc<App>,
    csrf: &str,
    body: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let params = super::helpers::parse_form(body);

    let row = app
        .with_db_or(|db| pangolin_core::db::get_api_config(db).unwrap_or(None))
        .await;
    let Some(row) = row else {
        return render_with_dashboard_error(
            app,
            csrf,
            &lang.t("settings.dashboard.not_set_up"),
            lang,
        )
        .await;
    };

    // The token: present-and-empty clears it, present-and-filled
    // replaces it, absent keeps it. A value that does not decode is
    // refused — it is not an empty field, and treating it as one
    // would wipe the stored credential over a malformed body.
    let token =
        match super::helpers::form_field(body, "dashboard_token", /* plus_as_space */ true) {
            super::helpers::FormField::Absent => row.token.clone(),
            super::helpers::FormField::Undecodable => {
                return render_with_dashboard_error(
                    app,
                    csrf,
                    &lang.t("settings.dashboard.bad_token"),
                    lang,
                )
                .await;
            }
            super::helpers::FormField::Value(value) => {
                let submitted = value.trim();
                if submitted.is_empty() {
                    String::new()
                } else {
                    // The token travels in an HTTP header on every request, so it
                    // has to be a value a header can carry. A token that is not
                    // would kill the channel on its first request.
                    if !pangolin_core::credential::is_valid_token(submitted) {
                        return render_with_dashboard_error(
                            app,
                            csrf,
                            &lang.t("settings.dashboard.bad_token"),
                            lang,
                        )
                        .await;
                    }
                    submitted.to_string()
                }
            }
        };

    // The dashboard's API base address. An empty field clears it, so
    // the built-in default is in force again; a form that does not
    // mention the field at all keeps the stored one.
    let dash_api = match params.get("dashboard_dash_api") {
        Some(value) => value.trim().to_string(),
        None => row.dash_api.clone(),
    };
    // The channel carries the token, so the address has to be one the
    // token may travel to: https, or plain HTTP on the loopback.
    if !dash_api.is_empty()
        && let Err(e) = pangolin_core::credential::validate_dash_api(&dash_api)
    {
        let message = match e {
            pangolin_core::credential::DashApiError::NotAUrl => {
                lang.t("settings.dashboard.bad_dash_api_url")
            }
            pangolin_core::credential::DashApiError::NoHost => {
                lang.t("settings.dashboard.bad_dash_api_host")
            }
            pangolin_core::credential::DashApiError::NotSecure => {
                lang.t("settings.dashboard.bad_dash_api_scheme")
            }
        };
        return render_with_dashboard_error(app, csrf, &message, lang).await;
    }

    {
        // Only the two columns this form owns are written.
        //
        // The write runs on the blocking pool (issue #254).
        let written = app
            .with_db_res(move |db| pangolin_core::db::update_api_settings(db, &token, &dash_api))
            .await;
        if let Err(e) = written {
            return render_with_dashboard_error(
                app,
                csrf,
                &format!("Writing the dashboard settings failed: {e}"),
                lang,
            )
            .await;
        }
    }
    Ok(Response::builder()
        .status(StatusCode::FOUND)
        .header(http::header::LOCATION, tab_url(TAB_DASHBOARD))
        .body(Full::new(Bytes::new()))
        .expect("302 redirect response builder should not fail"))
}

/// `POST /settings` — validate, persist, redirect; or re-render
/// with the error message inline.
pub async fn handle_update_settings(
    app: &Arc<App>,
    csrf: &str,
    body: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    match parse_system_config_form_merged(app, body).await {
        Ok(parsed) => {
            // Take ownership so we can move into save_system_config
            // without re-cloning the SystemConfig.
            let cfg: SystemConfig = parsed;
            if let Err(msg) = save_system_config(app, cfg).await {
                return render_page(app, csrf, TAB_GATEWAY, Some(&msg), None, None, lang).await;
            }
            // Success: PRG (Post-Redirect-Get) so a refresh
            // doesn't re-submit the form.
            Ok(Response::builder()
                .status(StatusCode::FOUND)
                .header(http::header::LOCATION, tab_url(TAB_GATEWAY))
                .body(Full::new(Bytes::new()))
                .expect("302 redirect response builder should not fail"))
        }
        Err(msg) => render_page(app, csrf, TAB_GATEWAY, Some(&msg), None, None, lang).await,
    }
}

/// Render the settings page with an error message in the **IP
/// reputation** panel.
///
/// Used by the IP reputation form (`POST /settings/badbots`), which is
/// a form of its own on the page: a failure re-renders the page with
/// the message where the operator was, instead of a standalone error
/// page.
///
/// The page is rendered from the **stored** row, so the values that
/// were typed but not saved are lost — the operator retypes them.
pub async fn render_with_badbots_error(
    app: &Arc<App>,
    csrf: &str,
    error: &str,
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    render_page(app, csrf, TAB_REPUTATION, None, Some(error), None, lang).await
}

/// Render the settings page with an error message in the **dashboard**
/// panel.
///
/// The dashboard form has a slot of its own: a message about the
/// bearer token belongs next to the token field, not in a panel the
/// operator did not submit.
pub async fn render_with_dashboard_error(
    app: &Arc<App>,
    csrf: &str,
    error: &str,
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    render_page(app, csrf, TAB_DASHBOARD, None, None, Some(error), lang).await
}

#[cfg(test)]
mod tests;
