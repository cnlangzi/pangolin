use super::*;
use http_body_util::BodyExt;
/// The stored retention of the row.
async fn stored_retention(app: &Arc<App>) -> (u32, u32, u32, u64) {
    let cfg = app.system_config.load_full();
    (
        cfg.log_access_retention_days,
        cfg.log_bot_retention_days,
        cfg.log_referer_retention_days,
        cfg.log_cleanup_interval_secs,
    )
}

/// The value of the number input named `name`.
///
/// The input is written over two lines, so the tag is read as a
/// whole and the value is looked up inside it.
fn input_value(body: &str, name: &str) -> Option<String> {
    let marker = format!(r#"name="{name}""#);
    let start = body.find(&marker)?;
    // The tag opens before the name attribute and ends at the first
    // ">" after it.
    let tag_start = body[..start].rfind('<').unwrap_or(start);
    let tag_end = body[start..].find('>')? + start;
    let tag = &body[tag_start..tag_end];
    let value_start = tag.find(r#"value=""#)? + r#"value=""#.len();
    let value_end = tag[value_start..].find('"')? + value_start;
    Some(tag[value_start..value_end].to_string())
}

/// The gateway panel carries the four log-retention inputs, and they
/// show the stored values (issue #406, R8).
#[tokio::test]
async fn the_settings_page_shows_the_log_retention_values() {
    let (app, _dir) = start().await;

    let body = page(&app).await;

    for (name, value) in [
        ("log_access_retention_days", "7"),
        ("log_bot_retention_days", "30"),
        ("log_referer_retention_days", "30"),
        ("log_cleanup_interval_secs", "3600"),
    ] {
        assert!(
            body.contains(&format!(r#"name="{name}""#)),
            "the {name} input must be on the page"
        );
        assert_eq!(
            input_value(&body, name).as_deref(),
            Some(value),
            "the {name} input must carry the stored value {value}"
        );
    }
}

/// The card names the three directories it affects, read from the
/// YAML configuration (issue #406, R8).
#[tokio::test]
async fn the_log_retention_card_names_the_three_directories() {
    let (app, _dir) = start().await;

    let body = page(&app).await;

    for dir in ["./logs/access", "./logs/bots", "./logs/referers"] {
        assert!(body.contains(dir), "the card must name the {dir} directory");
    }
}

/// A POST with new values stores them and answers 302 back to the
/// settings page (issue #406, R8).
#[tokio::test]
async fn saving_the_log_retention_stores_the_new_values() {
    let (app, _dir) = start().await;

    let resp = handle_update_settings(
        &app,
        "csrf",
        b"provider=direct&log_access_retention_days=14&log_bot_retention_days=21\
          &log_referer_retention_days=60&log_cleanup_interval_secs=120",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        resp.headers()
            .get(http::header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/settings?tab=gateway"),
        "the operator stays on the gateway tab"
    );

    assert_eq!(
        stored_retention(&app).await,
        (14, 21, 60, 120),
        "the four values are stored"
    );
}

/// A POST with an invalid value re-renders the panel with an inline
/// error and leaves the stored row alone (issue #406, R15).
#[tokio::test]
async fn an_invalid_log_retention_re_renders_the_panel_and_leaves_the_row_alone() {
    let (app, _dir) = start().await;
    let before = stored_retention(&app).await;

    let resp = handle_update_settings(
        &app,
        "csrf",
        b"provider=direct&log_access_retention_days=abc",
        Lang::En,
    )
    .await
    .expect("the form is handled");

    assert_eq!(resp.status().as_u16(), 200, "the panel is re-rendered");
    let body = body_of(resp).await;
    assert!(
        body.contains(r#"data-testid="settings-error""#),
        "the error is shown in the panel"
    );
    assert!(
        body.contains("log_access_retention_days"),
        "the error names the field the operator has to fix"
    );
    assert_eq!(
        stored_retention(&app).await,
        before,
        "a rejected form leaves the stored row alone"
    );
}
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
    handle_render_settings(app, "the-csrf-token", tab, None, Lang::En)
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

/// The end of the element that opens at `start`.
///
/// A tiny tag counter: the settings page is a fixed template, and the
/// only thing a test needs is where the polled block ends — the
/// reconnect button must not be **inside** it.
fn element_end(body: &str, start: usize) -> usize {
    // The opening tag is the last `<div` before the marker.
    let mut cursor = body[..start].rfind("<div").expect("the element opens");
    let mut depth = 0i32;
    while cursor < body.len() {
        let rest = &body[cursor..];
        let open = rest.find("<div");
        let close = rest.find("</div>");
        // Whichever tag comes **first** is the next one: a closing tag
        // that sits before the next opening tag still closes an
        // element.
        match (open, close) {
            (Some(o), Some(c)) if o < c => {
                cursor += o + 4;
                depth += 1;
            }
            (_, Some(c)) => {
                cursor += c + 6;
                depth -= 1;
                if depth == 0 {
                    return cursor;
                }
            }
            (Some(o), None) => {
                cursor += o + 4;
                depth += 1;
            }
            (None, None) => break,
        }
    }
    panic!("the element does not close");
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

/// The stored node key.
async fn stored_node_key(app: &Arc<App>) -> String {
    app.with_db_or(|db| {
        pangolin_core::db::get_api_config(db)
            .ok()
            .flatten()
            .map(|row| row.node_key)
            .unwrap_or_default()
    })
    .await
}

/// The stored access token.
async fn stored_access_token(app: &Arc<App>) -> String {
    app.with_db_or(|db| {
        pangolin_core::db::get_api_config(db)
            .ok()
            .flatten()
            .map(|row| row.access_token)
            .unwrap_or_default()
    })
    .await
}

/// The stored runtime mode (issue #371).
async fn stored_is_cluster(app: &Arc<App>) -> bool {
    app.with_db_or(|db| {
        pangolin_core::db::get_api_config(db)
            .ok()
            .flatten()
            .map(|row| row.is_cluster)
            .unwrap_or(false)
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
///
/// The tabs are asked for by their **constant**, not by a literal:
/// the template spells the same values out, and a rename that left
/// the two apart would hide every panel — a blank page with no
/// error.
#[tokio::test]
async fn the_tab_decides_which_panel_is_open() {
    let (app, _dir) = start().await;

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        !panel_is_hidden(&body, TAB_DASHBOARD),
        "the dashboard panel must be open"
    );
    assert!(
        panel_is_hidden(&body, TAB_GATEWAY),
        "the gateway panel must be hidden"
    );
    assert!(
        panel_is_hidden(&body, TAB_REPUTATION),
        "the reputation panel must be hidden"
    );

    let body = page_of(&app, Some(TAB_REPUTATION)).await;
    assert!(!panel_is_hidden(&body, TAB_REPUTATION));
    assert!(panel_is_hidden(&body, TAB_GATEWAY));
    assert!(panel_is_hidden(&body, TAB_DASHBOARD));

    let body = page_of(&app, Some(TAB_GATEWAY)).await;
    assert!(!panel_is_hidden(&body, TAB_GATEWAY));
    assert!(panel_is_hidden(&body, TAB_REPUTATION));
    assert!(panel_is_hidden(&body, TAB_DASHBOARD));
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
        "the page carries the credentials in cleartext"
    );
}

// ── The dashboard panel (issue #364, reworked by issue #366) ───────────────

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

/// The two credentials are on the page: the operator has to be able
/// to read the node key the gateway generated and the access token
/// the dashboard handed them.
///
/// The credentials are **masked** (issue #371): the field carries the
/// true value and submits the true value, but the browser does not
/// show it until the operator asks for it.
#[tokio::test]
async fn the_dashboard_panel_shows_the_credentials() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-operator-node-key"),
            Some("the-operator-access-token"),
            Some("https://dash.example.com/"),
            None,
        )
    })
    .await
    .expect("the row is written");

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        body.contains(r#"id="dashboard-node-key""#),
        "the node key must be on the page: {body}"
    );
    assert!(
        body.contains("the-operator-node-key"),
        "the node key must be rendered in cleartext: {body}"
    );
    assert!(
        body.contains(r#"id="dashboard-access-token""#),
        "the access token field must be on the page: {body}"
    );
    assert!(
        body.contains(r#"value="the-operator-access-token""#),
        "the access token must be rendered in cleartext: {body}"
    );
}

/// The node key is a **masked** field (issue #371).
///
/// The operator has to be able to read the node's identity — and to
/// replace it when the dashboard does not know it any more. The field
/// is masked like every other credential and carries a button that
/// reveals it.
#[tokio::test]
async fn the_dashboard_panel_has_a_masked_node_key_field() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        body.contains(r#"name="dashboard_node_key""#),
        "the node key must be a form field: {body}"
    );
    assert!(
        body.contains(r#"type="password" name="dashboard_node_key""#),
        "the node key field must be masked: {body}"
    );
    assert!(
        body.contains(r#"data-mask-toggle="dashboard-node-key""#),
        "the node key must carry a reveal toggle: {body}"
    );
    assert!(
        body.contains(r#"id="dashboard-rotate-form""#),
        "the page must carry the rotate form: {body}"
    );
    assert!(
        body.contains(r#"form="dashboard-rotate-form""#),
        "the rotate button must point at its own form: {body}"
    );
}

/// Both credentials are masked, and the mask is a **display** concern:
/// the field carries the true value and submits the true value
/// (issue #371, R14).
#[tokio::test]
async fn the_dashboard_panel_masks_both_credentials() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-operator-node-key"),
            Some("the-operator-access-token"),
            Some("https://dash.example.com/"),
            None,
        )
    })
    .await
    .expect("the row is written");

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        body.contains(r#"type="password" name="dashboard_node_key""#),
        "the node key must be masked: {body}"
    );
    assert!(
        body.contains(r#"type="password" name="dashboard_access_token""#),
        "the access token must be masked: {body}"
    );
    // The masking does not change the value: the field carries the
    // truth and submits the truth.
    assert!(
        body.contains(r#"value="the-operator-access-token""#),
        "the access token must be submitted unchanged: {body}"
    );
    assert!(
        body.contains(r#"value="the-operator-node-key""#),
        "the node key must be submitted unchanged: {body}"
    );
}

/// The node id is the hostname, read at runtime — it is not a field
/// and never was. An input that looks editable but is not is a bug.
#[tokio::test]
async fn the_node_id_is_not_an_editable_field() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    let start = body
        .find(r#"id="dashboard-node-id""#)
        .expect("the node id is on the page");
    // The element that carries the id must not be an input.
    let open = body[..start].rfind('<').expect("the tag opens");
    let tag = &body[open..start];
    assert!(
        !tag.contains("<input"),
        "the node id must not be an input: {tag}"
    );
    assert!(
        body.contains(r#"data-testid="dashboard-node-id-readonly""#),
        "the node id must carry a read-only badge: {body}"
    );
}

/// The connection status lives in the **left** column, and the right
/// column does not repeat it (issue #368).
#[tokio::test]
async fn the_connection_status_lives_in_the_left_column() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    let side = body
        .find(r#"data-testid="dashboard-side""#)
        .expect("the left column is on the page");
    let status = body
        .find(r#"data-testid="dashboard-status""#)
        .expect("the status block is on the page");
    let right = body
        .find(r#"data-testid="dashboard-right""#)
        .expect("the right column is on the page");
    assert!(
        side < status && status < right,
        "the status block must live in the left column: {body}"
    );
}

/// The status block polls itself, so the operator does not have to
/// reload the page to see the channel come up (issue #368).
#[tokio::test]
async fn the_status_block_polls_itself() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        body.contains(r#"hx-get="/api/settings/dashboard/status""#),
        "the status block must poll itself: {body}"
    );
    assert!(
        body.contains(r#"hx-trigger="every 3s""#),
        "the status block must poll every three seconds: {body}"
    );
}

/// The polled fragment is a snapshot of a moment: a cached one would
/// be stale by definition.
#[tokio::test]
async fn the_status_fragment_is_not_cached() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let resp = handle_status_fragment(&app, Lang::En)
        .await
        .expect("the fragment renders");
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers()
            .get(http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "the fragment must not be cached"
    );
    let body = body_of(resp).await;
    assert!(
        body.contains(r#"data-testid="dashboard-status""#),
        "the fragment is the status block: {body}"
    );
}

/// The credentials are rendered only on the tab that shows them.
///
/// The three panels share one HTML document, so a credential would
/// ride along in the response of a tab that does not display it — in
/// the page source, in the browser's history, in a screenshot of the
/// gateway tab. The panel is always there; the **value** is not.
#[tokio::test]
async fn the_credentials_are_not_rendered_on_the_other_tabs() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-operator-node-key"),
            Some("the-operator-access-token"),
            Some("https://dash.example.com/"),
            None,
        )
    })
    .await
    .expect("the row is written");

    for tab in [None, Some(TAB_GATEWAY), Some(TAB_REPUTATION)] {
        let body = page_of(&app, tab).await;
        assert!(
            !body.contains("the-operator-node-key"),
            "the node key must not be rendered on the {tab:?} tab: {body}"
        );
        assert!(
            !body.contains("the-operator-access-token"),
            "the access token must not be rendered on the {tab:?} tab: {body}"
        );
    }
}

/// An empty access token field **clears** the stored access token.
#[tokio::test]
async fn an_empty_access_token_field_clears_the_stored_access_token() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-operator-node-key"),
            Some("the-operator-access-token"),
            Some("https://dash.example.com/"),
            None,
        )
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_access_token=", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        resp.headers()
            .get(http::header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/settings?tab=dashboard&notice=saved"),
        "the operator stays on the dashboard tab"
    );

    assert_eq!(
        stored_access_token(&app).await,
        "",
        "an empty access token field must clear the stored access token"
    );
    assert_eq!(
        stored_node_key(&app).await,
        "the-operator-node-key",
        "the access token field must not touch the node key"
    );
}

/// A form that does not mention the credentials at all keeps them.
#[tokio::test]
async fn a_form_without_a_credential_field_keeps_the_stored_credentials() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-operator-node-key"),
            Some("the-operator-access-token"),
            Some("https://dash.example.com/"),
            None,
        )
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_dash_api=", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        stored_node_key(&app).await,
        "the-operator-node-key",
        "a form that does not mention the node key must keep it"
    );
    assert_eq!(
        stored_access_token(&app).await,
        "the-operator-access-token",
        "a form that does not mention the access token must keep it"
    );
}

/// A `+` in the access token survives the round trip byte for byte.
///
/// The form's own encoding is what a browser sends: the
/// `application/x-www-form-urlencoded` serializer percent-encodes
/// everything but the unreserved characters, so a literal plus
/// arrives as `%2B` and a space arrives as `+`.
#[tokio::test]
async fn an_access_token_with_a_plus_survives_the_round_trip() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    // What a browser sends for the value "ab+cd".
    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_access_token=ab%2Bcd", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        stored_access_token(&app).await,
        "ab+cd",
        "the `+` must survive the round trip"
    );
}

/// A credential pasted with a stray space is trimmed, not rewritten
/// into a different one.
///
/// The browser sends the trailing space as a `+`, and the form
/// encoding's rule turns it back into a space — which the trim drops.
/// A credential that keeps a space would be refused by
/// `is_valid_token`, so a trim that did not happen would either
/// refuse a good credential or store a broken one.
#[tokio::test]
async fn an_access_token_pasted_with_a_trailing_space_is_trimmed() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    // What a browser sends for the value "ab+cd ".
    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_access_token=ab%2Bcd+", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        stored_access_token(&app).await,
        "ab+cd",
        "the trailing space must be trimmed, not stored as a `+`"
    );
}

/// A value that does not decode is refused — it is not an empty
/// field, and treating it as one would wipe the stored credential
/// over a malformed body.
#[tokio::test]
async fn an_access_token_that_does_not_decode_is_refused() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-operator-node-key"),
            Some("the-operator-access-token"),
            Some("https://dash.example.com/"),
            None,
        )
    })
    .await
    .expect("the row is written");

    // `%FF` is not valid UTF-8, so the value does not decode.
    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_access_token=%FF", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 200, "the page is re-rendered");
    let body = body_of(resp).await;
    assert!(
        body.contains(r#"data-testid="dashboard-error""#),
        "the error must be shown in the dashboard panel: {body}"
    );
    assert_eq!(
        stored_access_token(&app).await,
        "the-operator-access-token",
        "a value that does not decode must not clear the stored access token"
    );
}

/// A form that carries a node key field replaces the node key.
///
/// The node key is a **credential field** like the access token
/// (issue #371, R13): a value replaces it, an empty field clears it
/// and an absent field keeps it.
#[tokio::test]
async fn a_form_that_mentions_a_node_key_replaces_it() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-operator-node-key"),
            Some("the-operator-access-token"),
            Some("https://dash.example.com/"),
            None,
        )
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(
        &app,
        "csrf",
        b"dashboard_node_key=the-new-node-key",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        stored_node_key(&app).await,
        "the-new-node-key",
        "the node key field must write the node key"
    );
}

/// An empty node key field **clears** the stored key (issue #371, R13).
///
/// The rule is the same as the access token's: what the form says is
/// what is stored. A cleared key is not filled in again behind the
/// operator's back — the channel generates the next one when it dials.
#[tokio::test]
async fn an_empty_node_key_field_clears_the_stored_key() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-operator-node-key"),
            Some("the-operator-access-token"),
            None,
            None,
        )
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_node_key=", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        stored_node_key(&app).await,
        "",
        "an empty node key field must clear the stored key"
    );
}

/// A plain-HTTP dashboard address is accepted (issue #366).
///
/// The address is the operator's to fill in: a self-hosted deployment
/// or a test environment has no certificate. The cost of a clear-text
/// link is documented, not forbidden.
#[tokio::test]
async fn a_plain_http_dashboard_address_is_accepted() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let resp = handle_update_dashboard(
        &app,
        "csrf",
        b"dashboard_dash_api=http%3A%2F%2Fdash.example.com%2Fapi%2Fv1%2F",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302, "the address is accepted");
    let body = body_of(response(&app, Some(TAB_DASHBOARD)).await).await;
    assert!(
        body.contains("http://dash.example.com/api/v1/"),
        "the address must be stored: {body}"
    );
}

/// An address that does not speak http or https is still refused.
#[tokio::test]
async fn a_dashboard_address_with_an_unsupported_scheme_is_refused() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let resp = handle_update_dashboard(
        &app,
        "csrf",
        b"dashboard_dash_api=ftp%3A%2F%2Fdash.example.com%2Fapi%2Fv1%2F",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 200, "the page is re-rendered");
    let body = body_of(resp).await;
    assert!(
        body.contains(r#"data-testid="dashboard-error""#),
        "the error must be shown in the dashboard panel: {body}"
    );
}

/// A plain-HTTP address that leaves the machine is warned about on
/// the card.
///
/// The address is allowed (issue #366), but the operator has to be
/// told what it costs: the credentials and the command stream travel
/// in clear text on such a link.
#[tokio::test]
async fn the_dashboard_card_warns_about_a_plaintext_remote_address() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            None,
            None,
            Some("http://dash.example.com/api/v1/"),
            None,
        )
    })
    .await
    .expect("the row is written");

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        body.contains(r#"data-testid="dashboard-plaintext-warning""#),
        "the card must warn about a clear-text link: {body}"
    );
}

/// A loopback plain-HTTP address is not warned about: nothing else
/// can be on that link.
#[tokio::test]
async fn the_dashboard_card_does_not_warn_about_a_loopback_address() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            None,
            None,
            Some("http://127.0.0.1:8080/api/v1/"),
            None,
        )
    })
    .await
    .expect("the row is written");

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        !body.contains(r#"data-testid="dashboard-plaintext-warning""#),
        "a loopback address must not be warned about: {body}"
    );
}

/// A save that does not mention the node key must not blank a key
/// the channel generated in the meantime.
///
/// The "keep" rule is "do not write the column at all" — not "write
/// back what was read" (issue #366).
#[tokio::test]
async fn a_save_without_a_node_key_field_keeps_a_generated_node_key() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    // The channel generated a key and stored it.
    app.with_db_res(|db| pangolin_core::db::store_node_key_if_absent(db, "the-generated-node-key"))
        .await
        .expect("the key is stored");

    // A form that mentions only the access token.
    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_access_token=the-token", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);

    assert_eq!(
        stored_node_key(&app).await,
        "the-generated-node-key",
        "a form that does not mention the node key must not blank it"
    );
}

// ── The node key (issue #368) ─────────────────────────────────────────────

/// A save generates the node key when the row has none.
///
/// The panel has to show the node's identity — and the identity is
/// the gateway's own business: the operator cannot type a key any
/// more. The generation does **not** depend on an access token: a
/// node that only has a node key needs one just as much.
#[tokio::test]
async fn saving_the_dashboard_settings_generates_a_node_key_when_there_is_none() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_dash_api=", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);

    let key = stored_node_key(&app).await;
    assert_eq!(
        key.len(),
        43,
        "the generated node key is 43 base64url characters: {key}"
    );
    assert!(
        key.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        "the generated node key is base64url: {key}"
    );
}

/// A save leaves a stored node key alone.
///
/// The node key is the node's **identity** on the channel. Silently
/// replacing it would make the dashboard see a stranger — and a node
/// without an access token would lock itself out (issue #368).
#[tokio::test]
async fn saving_the_dashboard_settings_leaves_a_stored_node_key_alone() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(db, Some("the-stored-node-key"), None, None, None)
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_access_token=the-token", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);

    assert_eq!(
        stored_node_key(&app).await,
        "the-stored-node-key",
        "a save must not replace the stored node key"
    );
}

/// A rotation replaces the stored node key.
///
/// The rotation is the **only** way the node key changes: the
/// operator asks for a new identity and the channel picks it up.
#[tokio::test]
async fn rotating_the_node_key_replaces_the_stored_one() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-stored-node-key"),
            Some("the-access-token"),
            None,
            None,
        )
    })
    .await
    .expect("the row is written");

    let resp = handle_rotate_node_key(&app, "csrf", Lang::En)
        .await
        .expect("the rotation is handled");
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        resp.headers()
            .get(http::header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/settings?tab=dashboard&notice=rotated"),
        "the operator stays on the dashboard tab"
    );

    let key = stored_node_key(&app).await;
    assert_eq!(
        key.len(),
        43,
        "the rotated node key is 43 base64url characters: {key}"
    );
    assert_ne!(
        key, "the-stored-node-key",
        "the rotation must replace the stored node key"
    );
}

/// A rotation without an access token is refused.
///
/// The dashboard would not know the new key, and the old one is gone
/// from the database for good: the node would be locked out of its
/// own channel with no way back (issue #368).
#[tokio::test]
async fn rotating_the_node_key_without_an_access_token_is_refused() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(db, Some("the-stored-node-key"), None, None, None)
    })
    .await
    .expect("the row is written");

    let resp = handle_rotate_node_key(&app, "csrf", Lang::En)
        .await
        .expect("the rotation is handled");
    assert_eq!(resp.status().as_u16(), 200, "the page is re-rendered");
    let body = body_of(resp).await;
    assert!(
        body.contains(r#"data-testid="dashboard-error""#),
        "the error must be shown in the dashboard panel: {body}"
    );
    assert_eq!(
        stored_node_key(&app).await,
        "the-stored-node-key",
        "a refused rotation must not touch the stored node key"
    );
}

/// A save wakes the channel: the new settings take effect at once
/// instead of after the backoff (issue #368).
#[tokio::test]
async fn saving_the_dashboard_settings_wakes_the_channel() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_access_token=the-token", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302);

    let woken = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        app.dashboard_signal.notified(),
    )
    .await;
    assert!(woken.is_ok(), "the save must wake the channel");
}

/// A rotation wakes the channel too: it has to reconnect with the new
/// key (issue #368).
#[tokio::test]
async fn rotating_the_node_key_wakes_the_channel() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(db, None, Some("the-access-token"), None, None)
    })
    .await
    .expect("the row is written");

    let resp = handle_rotate_node_key(&app, "csrf", Lang::En)
        .await
        .expect("the rotation is handled");
    assert_eq!(resp.status().as_u16(), 302);

    let woken = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        app.dashboard_signal.notified(),
    )
    .await;
    assert!(woken.is_ok(), "the rotation must wake the channel");
}

/// The polled fragment marks its own answer.
///
/// An expired session makes the admin redirect to `/login`; the XHR
/// follows it and htmx would swap the login page into the status card
/// — taking the element that carries the poll with it. The marker is
/// what tells the page's guard that the answer is the fragment
/// (issue #368).
#[tokio::test]
async fn the_status_fragment_marks_its_own_answer() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let resp = handle_status_fragment(&app, Lang::En)
        .await
        .expect("the fragment renders");
    assert_eq!(
        resp.headers()
            .get("X-Pangolin-Fragment")
            .and_then(|v| v.to_str().ok()),
        Some("dashboard-status"),
        "the fragment must mark its own answer"
    );
}

/// The status block polls only on the dashboard tab.
///
/// The panels share one page, and a live element on a hidden panel
/// would poll for nothing (issue #368).
#[tokio::test]
async fn the_status_block_is_only_polled_on_the_dashboard_tab() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        body.contains(r#"hx-get="/api/settings/dashboard/status""#),
        "the dashboard tab must poll the status: {body}"
    );

    for tab in [None, Some(TAB_GATEWAY), Some(TAB_REPUTATION)] {
        let body = page_of(&app, tab).await;
        assert!(
            !body.contains(r#"hx-get="/api/settings/dashboard/status""#),
            "the {tab:?} tab must not poll the dashboard status: {body}"
        );
    }
}

/// The reconnect button is not part of the polled block.
///
/// The block is destroyed and recreated every three seconds: a button
/// that vanishes under the pointer swallows the click — and a
/// keyboard user's focus is lost with it (issue #368).
#[tokio::test]
async fn the_reconnect_button_lives_outside_the_polled_block() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    let block = body
        .find(r#"id="dashboard-status""#)
        .expect("the status block is on the page");
    let button = body
        .find(r#"data-testid="dashboard-reconnect""#)
        .expect("the reconnect button is on the page");
    let end = element_end(&body, block);
    assert!(
        button > end,
        "the reconnect button must not be inside the polled block: {body}"
    );
}

/// The panel says why the rotation is not available.
///
/// The button is disabled without a usable access token — a dead
/// control with no explanation is not help (issue #368).
#[tokio::test]
async fn the_panel_explains_why_the_rotation_is_not_available() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        body.contains(r#"data-testid="dashboard-rotate-needs-token""#),
        "the panel must say why the rotation is not available: {body}"
    );
}

/// A rotation is refused when the access token cannot travel in a
/// request header.
///
/// The channel refuses to dial with such a token, so the dashboard
/// would never enrol the new key — and the old key is gone for good
/// (issue #368). A row edited by hand can hold one.
#[tokio::test]
async fn rotating_the_node_key_is_refused_when_the_access_token_is_unusable() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(
            db,
            Some("the-stored-node-key"),
            Some("a token with a space"),
            None,
            None,
        )
    })
    .await
    .expect("the row is written");

    let resp = handle_rotate_node_key(&app, "csrf", Lang::En)
        .await
        .expect("the rotation is handled");
    assert_eq!(resp.status().as_u16(), 200, "the page is re-rendered");
    let body = body_of(resp).await;
    assert!(
        body.contains(r#"data-testid="dashboard-error""#),
        "the error must be shown in the dashboard panel: {body}"
    );
    assert_eq!(
        stored_node_key(&app).await,
        "the-stored-node-key",
        "a refused rotation must not touch the stored node key"
    );
}

// ── The error slots (issue #364) ───────────────────────────────────────────

/// Each panel has its own error slot: a message about a credential
/// belongs next to the credential field, not in a panel the operator
/// did not submit.
#[tokio::test]
async fn the_dashboard_error_lands_in_the_dashboard_panel() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    // A credential with a space cannot travel in a request header, so
    // it is refused at the door.
    let resp = handle_update_dashboard(
        &app,
        "csrf",
        b"dashboard_access_token=the%20token",
        Lang::En,
    )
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
        system.contains(Lang::En.t("settings.dashboard_overwrites_local").as_ref()),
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

// ── The runtime mode (issue #371) ─────────────────────────────────────────

/// The settings page offers the runtime mode.
///
/// The mode is a property of the node, not a configuration key: it
/// belongs to the settings page, not to `ngx.yml`.
#[tokio::test]
async fn the_dashboard_panel_offers_the_runtime_mode() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let body = page_of(&app, Some(TAB_DASHBOARD)).await;
    assert!(
        body.contains(r#"name="dashboard_is_cluster""#),
        "the mode must be a form field: {body}"
    );
    assert!(
        body.contains(r#"data-testid="dashboard-mode""#),
        "the mode must carry a label: {body}"
    );
}

/// The mode is stored when the operator switches the node into the
/// cluster mode.
#[tokio::test]
async fn the_cluster_mode_is_saved() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(db, None, Some("the-access-token"), None, None)
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(
        &app,
        "csrf",
        b"dashboard_is_cluster=1&dashboard_access_token=the-access-token",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302, "the save is accepted");
    assert!(
        stored_is_cluster(&app).await,
        "the cluster mode must be stored"
    );
}

/// An unchecked mode box means the standalone mode.
///
/// The hidden companion field carries an **empty** value, so the form
/// reader sees the empty occurrence and the "1" of the checkbox.
#[tokio::test]
async fn an_unchecked_mode_box_means_the_standalone_mode() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(db, None, Some("the-access-token"), None, Some(true))
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(
        &app,
        "csrf",
        b"dashboard_is_cluster=&dashboard_access_token=the-access-token",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302, "the save is accepted");
    assert!(
        !stored_is_cluster(&app).await,
        "an unchecked mode box must switch the node back to the standalone mode"
    );
}

/// A form that does not mention the mode keeps the stored one.
#[tokio::test]
async fn a_form_without_a_mode_field_keeps_the_stored_mode() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(db, None, Some("the-access-token"), None, Some(true))
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(
        &app,
        "csrf",
        b"dashboard_access_token=the-access-token",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302, "the save is accepted");
    assert!(
        stored_is_cluster(&app).await,
        "a form that does not mention the mode must keep it"
    );
}

/// The cluster mode needs an access token (issue #371, R12).
///
/// The token is the enrolment credential: without one the node cannot
/// register itself, and the save is refused — the mode does not move
/// either.
#[tokio::test]
async fn the_cluster_mode_needs_an_access_token() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;

    let resp = handle_update_dashboard(
        &app,
        "csrf",
        b"dashboard_is_cluster=1&dashboard_access_token=",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 200, "the page is re-rendered");
    let body = body_of(resp).await;
    assert!(
        body.contains(r#"data-testid="dashboard-error""#),
        "the error must be shown in the dashboard panel: {body}"
    );
    assert!(
        !stored_is_cluster(&app).await,
        "a refused save must not change the mode"
    );
}

/// A cluster node with a stored token saves the mode even when the
/// form does not mention the token (issue #371, R12).
#[tokio::test]
async fn a_cluster_node_with_a_stored_token_saves_the_mode() {
    let (app, _dir) = start().await;
    seed_api_config(&app).await;
    app.with_db_res(|db| {
        pangolin_core::db::update_api_settings(db, None, Some("the-access-token"), None, None)
    })
    .await
    .expect("the row is written");

    let resp = handle_update_dashboard(&app, "csrf", b"dashboard_is_cluster=1", Lang::En)
        .await
        .expect("the form is handled");
    assert_eq!(resp.status().as_u16(), 302, "the save is accepted");
    assert!(
        stored_is_cluster(&app).await,
        "the cluster mode must be stored"
    );
}
