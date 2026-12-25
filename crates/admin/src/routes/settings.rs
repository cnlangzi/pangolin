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
use crate::templates::settings::{
    BadbotsSettingsView, DashboardApiView, DashboardStatusTemplate, DashboardStatusView,
    LogDirsView, LogRetentionView,
};

/// The tab of the gateway settings.
pub const TAB_GATEWAY: &str = "gateway";
/// The tab of the IP reputation settings.
pub const TAB_REPUTATION: &str = "reputation";
/// The tab of the dashboard channel's settings.
pub const TAB_DASHBOARD: &str = "dashboard";

/// The header a polled fragment marks its own answer with.
///
/// The admin redirects an unauthenticated request to `/login`, and the
/// browser's XHR follows that redirect: htmx would then swap the
/// **login page** into the region it polls. The marker tells the
/// page's `htmx:beforeSwap` guard that the answer is the fragment it
/// asked for.
const FRAGMENT_MARKER_HEADER: &str = "X-Pangolin-Fragment";

/// The value of [`FRAGMENT_MARKER_HEADER`] for the dashboard status
/// fragment.
const DASHBOARD_STATUS_FRAGMENT_MARKER_VALUE: &str = "dashboard-status";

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

/// The dashboard tab, with the notice of the action that brought the
/// operator here.
///
/// The notice travels in the query string: the admin UI has no flash
/// mechanism, and a query string survives the redirect without a
/// cookie (issue #368).
fn dashboard_url(notice: &str) -> String {
    format!("{}&notice={notice}", tab_url(TAB_DASHBOARD))
}

/// The notice a completed action leaves behind.
///
/// The text comes from the catalog, in the operator's language — the
/// panel shows it as it is.
fn notice_of(raw: Option<&str>, lang: Lang) -> Option<String> {
    match raw {
        Some("saved") => Some(lang.t("settings.dashboard.notice_saved").into_owned()),
        Some("rotated") => Some(lang.t("settings.dashboard.notice_rotated").into_owned()),
        Some("reconnect") => Some(lang.t("settings.dashboard.notice_reconnect").into_owned()),
        _ => None,
    }
}

/// The messages the settings page shows.
///
/// A page with three panels needs one slot per panel: a message about
/// the bearer token belongs next to the token field, not in a panel
/// the operator did not submit. The notice is the fourth slot — it
/// belongs to the dashboard panel (issue #368).
#[derive(Debug, Clone, Default)]
struct PanelMessages<'a> {
    /// The gateway panel's error.
    gateway: Option<&'a str>,
    /// The IP reputation panel's error.
    reputation: Option<&'a str>,
    /// The dashboard panel's error.
    dashboard: Option<&'a str>,
    /// The notice of the last action, on the dashboard panel.
    notice: Option<String>,
}

/// Render the settings page.
///
/// `tab` names the panel that is open; the other two are rendered
/// with the `hidden` attribute.
///
/// The response carries `Cache-Control: no-store`: the page shows
/// the bearer token in cleartext, so a browser (or a proxy) must not
/// keep a copy of it.
async fn render_page(
    app: &Arc<App>,
    csrf: &str,
    tab: &str,
    messages: PanelMessages<'_>,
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
    // The dashboard row is read once for the whole page: the panel
    // shows the settings and the state of the channel, and both come
    // out of the same row.
    let dashboard_row = read_dashboard_row(app).await;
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
        // The log retention (issue #406). The four values live on the
        // `system_config` row; the three directories come from the
        // YAML configuration, and the card names them read-only.
        log_retention: LogRetentionView {
            access_retention_days: cfg.log_access_retention_days,
            bot_retention_days: cfg.log_bot_retention_days,
            referer_retention_days: cfg.log_referer_retention_days,
            cleanup_interval_secs: cfg.log_cleanup_interval_secs,
            max_retention_days: super::system::MAX_RETENTION_DAYS,
            dirs: LogDirsView {
                access: app.config.log.access_log_dir.display().to_string(),
                bot: app.config.log.bot.dir.display().to_string(),
                referer: app.config.log.referer.dir.display().to_string(),
            },
        },
        provider_ranges: provider_range_statuses(app, lang).await,
        guard_rejections: total_guard_rejections(app),
        updated_at: cfg.updated_at.to_rfc3339(),
        revision: cfg.revision,
        synced_revision: cfg.synced_revision,
        badbots,
        dashboard: dashboard_view(dashboard_row.as_ref(), messages.notice),
        dashboard_status: dashboard_status(app.dashboard_status(), dashboard_row.as_ref()),
        active_tab: tab,
        error: messages.gateway,
        badbots_error: messages.reputation,
        dashboard_error: messages.dashboard,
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
/// to the gateway tab. `notice` is the `?notice=` query parameter the
/// redirect of a completed action carries.
pub async fn handle_render_settings(
    app: &Arc<App>,
    csrf: &str,
    tab: Option<&str>,
    notice: Option<&str>,
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    render_page(
        app,
        csrf,
        tab_of(tab),
        PanelMessages {
            notice: notice_of(notice, lang),
            ..PanelMessages::default()
        },
        lang,
    )
    .await
}

/// The dashboard channel's row, read once.
///
/// The panel shows the settings **and** the state of the channel, and
/// both come out of this one row: one read, one round trip.
async fn read_dashboard_row(app: &Arc<App>) -> Option<pangolin_core::db::ApiConfigRow> {
    // The read runs on the blocking pool (issue #254).
    app.with_db_or(|db| pangolin_core::db::get_api_config(db).unwrap_or(None))
        .await
}

/// The dashboard channel's settings as the page shows them.
///
/// A gateway that has never been set up has no row yet — the card
/// then shows the empty state and the operator has to restart the
/// gateway once (the row is seeded on the first boot).
fn dashboard_view(
    row: Option<&pangolin_core::db::ApiConfigRow>,
    notice: Option<String>,
) -> DashboardApiView {
    // The node id is the machine's hostname, read at runtime
    // (issue #364) — it is not stored anywhere.
    let node_id = pangolin_core::node_id();
    // A rotation without a **usable** access token would lock the node
    // out of its own channel (issue #368): the dashboard cannot enrol
    // the new key, and the old one is gone from the database.
    //
    // "Usable" means the token can travel in a request header — the
    // channel refuses to dial with one that cannot, and a row edited
    // by hand may hold one.
    let can_rotate =
        row.is_some_and(|row| pangolin_core::credential::is_valid_token(row.access_token.trim()));
    match row {
        Some(row) => {
            // The effective address is read before the row is moved.
            let effective_dash_api = row.effective_dash_api().to_string();
            let has_node_key = !row.node_key.trim().is_empty();
            DashboardApiView {
                node_id,
                dash_api: row.dash_api.clone(),
                plaintext_remote: pangolin_core::credential::is_plaintext_remote(
                    &effective_dash_api,
                ),
                effective_dash_api,
                node_key: row.node_key.clone(),
                has_node_key,
                access_token: row.access_token.clone(),
                can_rotate,
                // The node's runtime mode (issue #371).
                is_cluster: row.is_cluster,
                notice,
            }
        }
        None => DashboardApiView {
            node_id,
            dash_api: String::new(),
            effective_dash_api: pangolin_core::db::DEFAULT_DASH_API.to_string(),
            plaintext_remote: false,
            node_key: String::new(),
            has_node_key: false,
            access_token: String::new(),
            can_rotate: false,
            is_cluster: false,
            notice,
        },
    }
}

/// The connection status, as the status block shows it.
///
/// The block is polled by htmx, so the same view is rendered into the
/// page and served as the fragment (issue #368).
fn dashboard_status(
    status: pangolin_core::DashboardStatus,
    row: Option<&pangolin_core::db::ApiConfigRow>,
) -> DashboardStatusView {
    // Without a credential the node does not dial at all: the block
    // says so instead of showing a channel that is merely down. A
    // **standalone** node never dials, whatever it has stored
    // (issue #371).
    let configured = row.is_some_and(|row| {
        row.is_cluster && (!row.node_key.trim().is_empty() || !row.access_token.trim().is_empty())
    });
    DashboardStatusView {
        state: status.state,
        last_handshake_at: status.last_handshake_at.unwrap_or_default(),
        last_error: status.last_error.unwrap_or_default(),
        configured,
    }
}

/// Read the access token out of the form.
///
/// `Ok(None)` means "keep the stored value": the field was absent.
/// `Ok(Some(value))` is the value to write — the empty string **clears**
/// the stored token. `Err(())` means the value did not decode or cannot
/// travel in a request header — the caller shows the error.
///
/// The value is read with the **form encoding's own rule** for `+`: a
/// `+` in the body is a space, and a literal plus arrives
/// percent-encoded (`%2B`). That is what a browser sends — the
/// `application/x-www-form-urlencoded` serializer percent-encodes
/// everything but the unreserved characters and writes a space as a
/// `+` — so a credential that carries a plus round-trips byte for
/// byte, and a credential pasted with a stray space is trimmed
/// instead of being silently rewritten into a different one. A client
/// that wants a literal plus in a non-browser body has to write
/// `%2B`, exactly as the content type says.
fn read_access_token(body: &[u8]) -> Result<Option<String>, ()> {
    read_credential(body, "dashboard_access_token")
}

/// Read the node key out of the form.
///
/// The node key is a **credential field** like the access token
/// (issue #371): a value replaces it, an empty field clears it, and
/// an absent field keeps the stored one. The rule is the same, so
/// the same helper reads both.
fn read_node_key(body: &[u8]) -> Result<Option<String>, ()> {
    read_credential(body, "dashboard_node_key")
}

/// Read one credential field.
///
/// `Ok(None)` means "keep the stored value": the field was absent.
/// `Ok(Some(value))` is the value to write — the empty string
/// **clears** the stored credential. `Err(())` means the value did
/// not decode or cannot travel in a request header — the caller
/// shows the error.
///
/// The value is read with the **form encoding's own rule** for `+`: a
/// `+` in the body is a space, and a literal plus arrives
/// percent-encoded (`%2B`). That is what a browser sends — the
/// `application/x-www-form-urlencoded` serializer percent-encodes
/// everything but the unreserved characters and writes a space as a
/// `+` — so a credential that carries a plus round-trips byte for
/// byte, and a credential pasted with a stray space is trimmed
/// instead of being silently rewritten into a different one. A client
/// that wants a literal plus in a non-browser body has to write
/// `%2B`, exactly as the content type says.
fn read_credential(body: &[u8], key: &str) -> Result<Option<String>, ()> {
    match super::helpers::form_field(body, key, /* plus_as_space */ true) {
        super::helpers::FormField::Absent => Ok(None),
        super::helpers::FormField::Undecodable => Err(()),
        super::helpers::FormField::Value(value) => {
            let submitted = value.trim();
            if submitted.is_empty() {
                // An empty field clears the stored credential; an
                // absent field keeps it.
                return Ok(Some(String::new()));
            }
            // The credential travels in an HTTP header on every request,
            // so it has to be a value a header can carry. One that is
            // not would kill the channel on its first request.
            if !pangolin_core::credential::is_valid_token(submitted) {
                return Err(());
            }
            Ok(Some(submitted.to_string()))
        }
    }
}

/// Read the runtime mode out of the form (issue #371).
///
/// `Ok(None)` means "keep the stored mode": the field was absent.
/// `Ok(Some(mode))` is the mode to write.
///
/// The control is a checkbox with a **hidden** companion field that
/// carries an empty value: an unchecked checkbox is not submitted at
/// all, and the hidden field makes the form carry the field either
/// way. The form reader stops at the first occurrence that carries a
/// value — the empty one does not stop it — so "checked" is the `1`
/// the checkbox submits and "unchecked" is the empty hidden field.
fn read_cluster_mode(body: &[u8]) -> Result<Option<bool>, ()> {
    match super::helpers::form_field(body, "dashboard_is_cluster", /* plus_as_space */ true) {
        super::helpers::FormField::Absent => Ok(None),
        super::helpers::FormField::Undecodable => Err(()),
        super::helpers::FormField::Value(value) => {
            let submitted = value.trim();
            Ok(Some(matches!(submitted, "1" | "true" | "on")))
        }
    }
}

/// `POST /settings/dashboard` — the dashboard channel's settings.
///
/// The credentials are rendered **masked** (issue #371): the operator
/// has to be able to read them, but a shoulder surfer must not read
/// them off the screen. The masking is a display concern only — the
/// field carries the true value and submits the true value.
///
/// Both credential fields mean the same (issue #371):
///
/// * a value → the credential is replaced by it;
/// * an empty field → the credential is **cleared**;
/// * no field at all → the stored credential is kept.
///
/// The runtime mode (issue #371) is a checkbox: "checked" is the
/// cluster mode, an empty field is the standalone mode, and a form
/// that does not mention the field keeps the stored mode. A save that
/// switches the node into the cluster mode needs an access token that
/// is in force — without one the node cannot enrol itself and the
/// save is refused.
///
/// A field the form does not mention is **not written at all** — not
/// written back with the value this handler read. The channel may
/// have stored a node key in the meantime, and a form that never
/// mentioned the key must not blank it.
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

    // The access token: present-and-empty clears it, present-and-filled
    // replaces it, absent keeps it.
    let access_token = match read_access_token(body) {
        Ok(value) => value,
        Err(()) => {
            return render_with_dashboard_error(
                app,
                csrf,
                &lang.t("settings.dashboard.bad_token"),
                lang,
            )
            .await;
        }
    };

    // The node key: the same three cases as the access token (issue
    // #371).
    let node_key = match read_node_key(body) {
        Ok(value) => value,
        Err(()) => {
            return render_with_dashboard_error(
                app,
                csrf,
                &lang.t("settings.dashboard.bad_token"),
                lang,
            )
            .await;
        }
    };

    // The runtime mode: absent keeps the stored mode.
    let is_cluster = match read_cluster_mode(body) {
        Ok(value) => value,
        Err(()) => {
            return render_with_dashboard_error(
                app,
                csrf,
                &lang.t("settings.dashboard.bad_mode"),
                lang,
            )
            .await;
        }
    };

    // The cluster mode needs an access token that is in force after the
    // save: the token is the enrolment credential, and a node without
    // one cannot register itself (issue #371, R12).
    if is_cluster == Some(true) {
        let effective = access_token
            .clone()
            .unwrap_or_else(|| row.access_token.clone());
        if effective.trim().is_empty() {
            return render_with_dashboard_error(
                app,
                csrf,
                &lang.t("settings.dashboard.cluster_needs_access_token"),
                lang,
            )
            .await;
        }
    }

    // The dashboard's API base address. An empty field clears it, so
    // the built-in default is in force again; a form that does not
    // mention the field at all keeps the stored one.
    let dash_api = params
        .get("dashboard_dash_api")
        .map(|value| value.trim().to_string());
    // The address has to be one the channel may dial: an http or an
    // https URL. The protocol does not insist on TLS — the address is
    // the operator's to fill in (issue #366) — but a scheme that is
    // neither is a typo, and a typo is refused here rather than at
    // the dial.
    if let Some(value) = dash_api.as_deref()
        && !value.is_empty()
        && let Err(e) = pangolin_core::credential::validate_dash_api(value)
    {
        let message = match e {
            pangolin_core::credential::DashApiError::NotAUrl => {
                lang.t("settings.dashboard.bad_dash_api_url")
            }
            pangolin_core::credential::DashApiError::NoHost => {
                lang.t("settings.dashboard.bad_dash_api_host")
            }
            pangolin_core::credential::DashApiError::UnsupportedScheme => {
                lang.t("settings.dashboard.bad_dash_api_scheme")
            }
        };
        return render_with_dashboard_error(app, csrf, &message, lang).await;
    }

    // Whether the form mentioned the node key at all — the flag has
    // to be read before the value is moved into the write.
    let node_key_absent = node_key.is_none();
    {
        // Only the columns this form carries are written.
        //
        // The write runs on the blocking pool (issue #254).
        let written = app
            .with_db_res(move |db| {
                pangolin_core::db::update_api_settings(
                    db,
                    node_key.as_deref(),
                    access_token.as_deref(),
                    dash_api.as_deref(),
                    is_cluster,
                )
            })
            .await;
        if let Err(e) = written {
            return render_with_dashboard_error(
                app,
                csrf,
                &lang.tf(
                    "settings.dashboard.write_failed",
                    [("error", e.to_string())],
                ),
                lang,
            )
            .await;
        }
    }

    // The node key: the panel has to show one — an operator who
    // cannot read their node's identity cannot tell whether the
    // dashboard knows it.
    //
    // The write is **conditional**: it only fills an empty column, so
    // a key that is already there is never overwritten (issue #368).
    //
    // It runs only when the form did **not** mention the key at all
    // (issue #371): a form that carries an empty key field means
    // "clear it", and a key that is cleared on purpose must not be
    // filled in again behind the operator's back. The channel
    // generates the next key itself when it dials.
    if node_key_absent {
        generate_node_key_if_absent(app).await;
    }

    // The channel may be in this process: wake it, so the new
    // settings take effect at once instead of after the backoff.
    app.notify_dashboard_changed();

    Ok(Response::builder()
        .status(StatusCode::FOUND)
        .header(http::header::LOCATION, dashboard_url("saved"))
        .body(Full::new(Bytes::new()))
        .expect("302 redirect response builder should not fail"))
}

/// Make sure the row carries a node key (issue #368).
///
/// The key is **generated** — the operator cannot type one any more
/// (issue #368), and a node without a key has no identity on the
/// channel.
///
/// The write is **conditional**: it fills the column only when it is
/// empty. A key that is already there is the node's identity, and
/// neither a save nor the channel's own fallback may overwrite it.
async fn generate_node_key_if_absent(app: &Arc<App>) {
    let written = app.with_db_res(pangolin_core::db::ensure_node_key).await;
    match written {
        Ok(Some(_)) => log::info!("settings: the dashboard channel has a node key"),
        Ok(None) => log::warn!("settings: the dashboard channel has no row — no node key yet"),
        Err(e) => log::warn!("settings: the node key could not be stored: {e}"),
    }
}

/// `POST /settings/dashboard/rotate` — a new node key (issue #368).
///
/// The node key is the node's identity on the channel. The operator
/// cannot type one any more — the gateway generates it — but the
/// operator may **rotate** it: the old key stops working and the
/// dashboard enrols the new one with the access token.
///
/// A rotation **without a usable access token** is refused: the
/// dashboard would not know the new key, so it would refuse it — and
/// the node would be locked out of its own channel with no way back,
/// because the old key is gone from the database and the panel cannot
/// show it any more.
///
/// "Usable" means the token can travel in a request header: the
/// channel refuses to dial with one that cannot, and a row edited by
/// hand may hold one.
pub async fn handle_rotate_node_key(
    app: &Arc<App>,
    csrf: &str,
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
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
    if !pangolin_core::credential::is_valid_token(row.access_token.trim()) {
        return render_with_dashboard_error(
            app,
            csrf,
            &lang.t("settings.dashboard.rotate_needs_token"),
            lang,
        )
        .await;
    }
    let key = pangolin_core::credential::generate_node_key();
    // The write runs on the blocking pool (issue #254).
    let written = app
        .with_db_res(move |db| {
            pangolin_core::db::update_api_settings(db, Some(&key), None, None, None)
        })
        .await;
    if let Err(e) = written {
        return render_with_dashboard_error(
            app,
            csrf,
            &lang.tf(
                "settings.dashboard.node_key_write_failed",
                [("error", e.to_string())],
            ),
            lang,
        )
        .await;
    }
    // The channel runs with the old key: wake it, so it picks the new
    // one up at once.
    app.notify_dashboard_changed();
    Ok(Response::builder()
        .status(StatusCode::FOUND)
        .header(http::header::LOCATION, dashboard_url("rotated"))
        .body(Full::new(Bytes::new()))
        .expect("302 redirect response builder should not fail"))
}

/// `POST /settings/dashboard/reconnect` — the channel dials again now.
///
/// The channel reconnects on its own, but the operator may not want
/// to wait out a backoff — so the request wakes the channel and tells
/// it to reconnect (issue #368).
pub async fn handle_reconnect(app: &Arc<App>) -> http::Result<Response<Full<Bytes>>> {
    app.request_dashboard_reconnect();
    Ok(Response::builder()
        .status(StatusCode::FOUND)
        .header(http::header::LOCATION, dashboard_url("reconnect"))
        .body(Full::new(Bytes::new()))
        .expect("302 redirect response builder should not fail"))
}

/// `GET /api/settings/dashboard/status` — the connection status.
///
/// The fragment the panel polls: the operator must not have to reload
/// the page to see the channel come up (issue #368).
///
/// The response carries `Cache-Control: no-store`: it is a snapshot
/// of a moment, and a cached one would be stale by definition.
///
/// The fragment marks its own answer with
/// [`FRAGMENT_MARKER_HEADER`]: an expired session makes the admin
/// redirect to `/login`, the browser's XHR follows that redirect, and
/// htmx would swap the **login page** into the status card — taking
/// the element that carries the poll with it. The page's
/// `htmx:beforeSwap` guard skips the swap when the marker is missing.
pub async fn handle_status_fragment(
    app: &Arc<App>,
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let row = read_dashboard_row(app).await;
    let template = DashboardStatusTemplate {
        dashboard_status: dashboard_status(app.dashboard_status(), row.as_ref()),
        lang,
    };
    let html = match template.render() {
        Ok(html) => html,
        Err(e) => {
            // A failed render answers 5xx, not an empty 200: htmx
            // swaps a 200 body unconditionally, so an empty one would
            // take the status block — and the poll that re-arms it —
            // out of the page. htmx leaves the DOM alone on a 5xx, so
            // the last good markup survives until the next poll.
            log::error!("dashboard status fragment error: {e}");
            return super::helpers::internal_error_html(
                "The dashboard connection status could not be rendered.",
            );
        }
    };
    let mut resp = ok_html_no_store(html)?;
    resp.headers_mut().insert(
        FRAGMENT_MARKER_HEADER,
        http::HeaderValue::from_static(DASHBOARD_STATUS_FRAGMENT_MARKER_VALUE),
    );
    Ok(resp)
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
                return render_page(
                    app,
                    csrf,
                    TAB_GATEWAY,
                    PanelMessages {
                        gateway: Some(&msg),
                        ..PanelMessages::default()
                    },
                    lang,
                )
                .await;
            }
            // Success: PRG (Post-Redirect-Get) so a refresh
            // doesn't re-submit the form.
            Ok(Response::builder()
                .status(StatusCode::FOUND)
                .header(http::header::LOCATION, tab_url(TAB_GATEWAY))
                .body(Full::new(Bytes::new()))
                .expect("302 redirect response builder should not fail"))
        }
        Err(msg) => {
            render_page(
                app,
                csrf,
                TAB_GATEWAY,
                PanelMessages {
                    gateway: Some(&msg),
                    ..PanelMessages::default()
                },
                lang,
            )
            .await
        }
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
    render_page(
        app,
        csrf,
        TAB_REPUTATION,
        PanelMessages {
            reputation: Some(error),
            ..PanelMessages::default()
        },
        lang,
    )
    .await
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
    render_page(
        app,
        csrf,
        TAB_DASHBOARD,
        PanelMessages {
            dashboard: Some(error),
            ..PanelMessages::default()
        },
        lang,
    )
    .await
}

#[cfg(test)]
mod tests;
