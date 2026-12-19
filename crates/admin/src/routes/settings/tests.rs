use super::*;
use http_body_util::BodyExt;

/// A gateway with an empty database.
async fn start() -> (Arc<App>, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app = Arc::new(
        App::new(
            db_path.to_str().expect("utf8"),
            pangolin_core::Config::default(),
            pangolin_core::CertManager::default(),
        )
        .expect("App::new"),
    );
    (app, dir)
}

/// The response of the settings page.
async fn response(app: &Arc<App>, tab: Option<&str>) -> http::Response<Full<Bytes>> {
    handle_render_settings(app, "the-csrf-token", tab, Lang::En)
        .await
        .expect("the page renders")
}

/// The rendered settings page.
async fn page(app: &Arc<App>) -> String {
    body_of(response(app, None).await).await
}

/// The rendered settings page of a tab.
async fn page_of(app: &Arc<App>, tab: Option<&str>) -> String {
    body_of(response(app, tab).await).await
}

/// The body of a response, as text.
async fn body_of(resp: http::Response<Full<Bytes>>) -> String {
    let body = resp
        .into_body()
        .collect()
        .await
        .expect("the body")
        .to_bytes();
    String::from_utf8_lossy(&body).into_owned()
}

/// Whether the panel with the given id carries the `hidden`
/// attribute.
///
/// The attribute is written by the template as
/// `{% if active_tab != "…" %}hidden{% endif %}`, so it is read out
/// of the opening tag rather than by looking for the word "hidden"
/// anywhere on the page.
fn panel_is_hidden(body: &str, panel: &str) -> bool {
    let marker = format!(r#"<section id="settings-panel-{panel}""#);
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("the {panel} panel is on the page"));
    let end = body[start..].find('>').expect("the tag is closed") + start;
    body[start..end].contains("hidden")
}

/// The text of the element with the given `data-testid`.
fn element_text(body: &str, testid: &str) -> String {
    let marker = format!(r#"data-testid="{testid}""#);
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("{testid} is on the page"))
        + marker.len();
    let end = body[start..]
        .find("</p>")
        .unwrap_or_else(|| panic!("{testid} is closed"))
        + start;
    body[start..end].to_string()
}

/// The stored bearer token.
async fn stored_token(app: &Arc<App>) -> String {
    app.with_db_or(|db| {
        pangolin_core::db::get_api_config(db)
            .ok()
            .flatten()
            .map(|row| row.token)
            .unwrap_or_default()
    })
    .await
}

/// Seed the `api_config` singleton — the dashboard form needs a row.
async fn seed_api_config(app: &Arc<App>) {
    app.with_db_res(pangolin_core::db::ensure_api_config)
        .await
        .expect("the row is seeded");
}

// ── The tabs (issue #364) ──────────────────────────────────────────────────

/// The page carries all three panels — the tab decides which one is
/// open, it does not decide which ones exist.
#[tokio::test]
async fn the_settings_page_renders_every_panel() {
    let (app, _dir) = start().await;
    let body = page(&app).await;
    for action in ["/settings", "/settings/badbots", "/settings/dashboard"] {
        assert!(
            body.contains(&format!(r#"action="{action}""#)),
            "the {action} form must be on the page"
        );
    }
    for href in [
        "/settings?tab=gateway",
        "/settings?tab=reputation",
        "/settings?tab=dashboard",
    ] {
        assert!(
            body.contains(&format!(r#"href="{href}""#)),
            "the {href} tab must be on the page"
        );
    }
}

/// The tab is decided on the server: the panel that is not the active
/// one carries the `hidden` attribute.
#[tokio::test]
async fn the_tab_decides_which_panel_is_open() {
    let (app, _dir) = start().await;

    let body = page_of(&app, Some("dashboard")).await;
    assert!(
        !panel_is_hidden(&body, "dashboard"),
        "the dashboard panel must be open"
    );
    assert!(
        panel_is_hidden(&body, "gateway"),
        "the gateway panel must be hidden"
    );
    assert!(
        panel_is_hidden(&body, "reputation"),
        "the reputation panel must be hidden"
    );

    let body = page_of(&app, Some("reputation")).await;
    assert!(!panel_is_hidden(&body, "reputation"));
    assert!(panel_is_hidden(&body, "gateway"));
    assert!(panel_is_hidden(&body, "dashboard"));
}

/// An unknown tab falls back to the gateway panel: the page has to
/// render something, and the gateway settings are the ones an
/// operator opens the page for.
#[tokio::test]
async fn an_unknown_tab_falls_back_to_the_gateway_panel() {
    let (app, _dir) = start().await;

    let body = page_of(&app, Some("not-a-tab")).await;
    assert!(!panel_is_hidden(&body, "gateway"));
    assert!(panel_is_hidden(&body, "reputation"));
    assert!(panel_is_hidden(&body, "dashboard"));

    let body = page_of(&app, None).await;
    assert!(!panel_is_hidden(&body, "gateway"));
}

/// The page shows the bearer token in cleartext, so it must not be
/// cached.
#[tokio::test]
async fn the_settings_page_is_not_cached() {
    let (app, _dir) = start().await;
    let resp = response(&app, None).await;
    let cache_control = resp
        .headers()
        .get(http::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert_eq!(
        cache_control, "no-store",
        "the page carries the bearer token in cleartext"
    );
}

// ── The dashboard panel (issue #364) ───────────────────────────────────────

/// The panel shows the node id — the hostname — and no longer the
/// fingerprint of the dashboard key.
#[tokio::test]
async fn the_dashboard_panel_shows_the_node_id_and_no_fingerprint() {
    let (app, _dir) = start().await;
    let body = page_of(&app, Some("dashboard")).await;
    assert!(
        body.contains(r#"id="dashboard-node-id""#),
        "the node id must be shown: {body}"
    );
    assert!(
        !body.contains(r#"id="dashboard-key-fingerprint""#),
        "the key fingerprint is gone from the page: {body}"
    );
    assert!(
        !body.contains("dashboard_token_clear"),
        "the token no longer has a 'remove' checkbox: {body}"
    );
}

/// The token is rendered in cleartext: the operator has to be able to
/// read the credential the dashboard handed them.
#[tokio::test]
async fn the_dashboard_panel_shows_the_token_in_cleartext() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            "the-operator-token",
            "https://dash.example.com/",
        )
    })
    .await
    .expect("the row is written");

    let body = page_of(&app, Some("dashboard")).await;
    assert!(
        body.contains(r#"id="dashboard-token""#),
        "the token field must be on the page: {body}"
    );
    assert!(
        body.contains(r#"value="the-operator-token""#),
        "the token must be rendered in cleartext: {body}"
    );
}

/// An empty token field **clears** the stored token.
#[tokio::test]
async fn an_empty_token_field_clears_the_stored_token() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            "the-operator-token",
            "https://dash.example.com/",
        )
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_token=", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        resp.headers()
            .get(http::header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/settings?tab=dashboard"),
        "the operator stays on the dashboard tab"
    );

    assert_eq!(
        stored_token(&app).await,
        "",
        "an empty token field must clear the stored token"
    );
}

/// A form that does not mention the token at all keeps it.
#[tokio::test]
async fn a_form_without_a_token_field_keeps_the_stored_token() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            "the-operator-token",
            "https://dash.example.com/",
        )
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_dash_api=", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        stored_token(&app).await,
        "the-operator-token",
        "a form that does not mention the token must keep it"
    );
}

/// A `+` in the token is a character of the token, not the form
/// encoding's "space".
#[tokio::test]
async fn a_token_with_a_plus_survives_the_round_trip() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    // The body carries a **literal** `+` — the browser's own encoding
    // would send `%2B`, but a hand-written form (or a proxy that
    // rewrites the body) sends the raw character.
    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_token=ab+cd", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        stored_token(&app).await,
        "ab+cd",
        "the `+` must not be turned into a space"
    );
}

// ── The error slots (issue #364) ───────────────────────────────────────────

/// Each panel has its own error slot: a message about the bearer
/// token belongs next to the token field, not in a panel the operator
/// did not submit.
#[tokio::test]
async fn the_dashboard_error_lands_in_the_dashboard_panel() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    // A token with a space cannot travel in a request header, so it
    // is refused at the door.
    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_token=the%20token", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 200, "the page is re-rendered");
    let body = body_of(resp).await;
    assert!(
        body.contains(r#"data-testid="dashboard-error""#),
        "the error must be shown in the dashboard panel: {body}"
    );
    assert!(
        !body.contains(r#"data-testid="settings-error""#),
        "the gateway panel must have no error: {body}"
    );
    assert!(
        !body.contains(r#"data-testid="badbots-error""#),
        "the reputation panel must have no error: {body}"
    );
    assert!(
        !panel_is_hidden(&body, "dashboard"),
        "the operator stays on the dashboard panel: {body}"
    );
}

// ── The two version counters (issue #273, R15) ─────────────────────────────

/// The page shows the two version counters of the global
/// configuration (issue #273, R15).
#[tokio::test]
async fn the_settings_page_shows_the_two_versions() {
    let (app, _dir) = start().await;
    let body = page(&app).await;
    assert!(
        body.contains(r#"data-testid="system-config-revision""#),
        "the page must show the version counters: {body}"
    );
    assert!(
        body.contains(r#"data-testid="badbots-revision""#),
        "the page must show the reputation counters: {body}"
    );
}

/// A node that never synchronised with the dashboard says so: the
/// two counters differ, and the dashboard's next sync will
/// overwrite the local configuration (issue #273, R15).
#[tokio::test]
async fn a_drifted_configuration_says_that_the_dashboard_overwrites_it() {
    let (app, _dir) = start().await;
    let body = page(&app).await;
    // The seeded row reads revision 1 and synced_revision 0.
    assert!(
        body.contains(r#"data-testid="system-config-drift""#),
        "a node that never synchronised must warn the operator: {body}"
    );
    assert!(
        body.contains(r#"data-testid="badbots-drift""#),
        "the reputation card must warn the operator too: {body}"
    );
}

/// The reputation card names the exception (issue #273, R3).
///
/// The dashboard cannot read a credential back, so a key the
/// operator rotated locally survives every sync — promising that
/// the change will be overwritten would be a lie on that card.
#[tokio::test]
async fn the_reputation_card_names_the_credential_exception() {
    let (app, _dir) = start().await;
    let body = page(&app).await;
    let system = element_text(&body, "system-config-drift");
    assert!(
        system.contains("overwrites the changes made here"),
        "the global card warns that the sync overwrites the change: {system}"
    );
    assert!(
        !system.contains("except the API keys"),
        "every field of the global configuration is dashboard-managed: {system}"
    );
    let badbots = element_text(&body, "badbots-drift");
    assert!(
        badbots.contains("except the API keys"),
        "the reputation card must say the keys are the exception: {badbots}"
    );
}

/// A configuration the dashboard pushed is clean: the two counters
/// are equal and the page says nothing about an overwrite.
#[tokio::test]
async fn a_synchronised_configuration_shows_no_overwrite_notice() {
    let (app, _dir) = start().await;
    // The write runs on the blocking pool (issue #254) — a route
    // never takes the database lock on an async worker.
    app.with_db_res(|db| {
        let mut cfg = pangolin_core::db::get_system_config(db)?;
        cfg.provider = pangolin_core::ProviderKey::Cloudflare;
        pangolin_core::db::update_system_config(
            db,
            &cfg,
            pangolin_core::ConfigWriteSource::Dashboard,
        )?;
        let mut badbots = pangolin_core::db::get_badbots_config(db)?;
        badbots.evidence_policy = pangolin_core::BadbotsEvidencePolicy::Strict;
        pangolin_core::db::update_badbots_config(
            db,
            &badbots,
            pangolin_core::ConfigWriteSource::Dashboard,
        )
    })
    .await
    .expect("the dashboard writes land");
    app.reload_indexes().await;

    let body = page(&app).await;
    assert!(
        body.contains(r#"data-testid="system-config-revision""#),
        "the page must still show the counters: {body}"
    );
    assert!(
        !body.contains(r#"data-testid="system-config-drift""#),
        "a synchronised configuration must not warn about an overwrite: {body}"
    );
    assert!(
        !body.contains(r#"data-testid="badbots-drift""#),
        "a synchronised reputation configuration must not warn either: {body}"
    );
}
