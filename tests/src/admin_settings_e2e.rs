//! Admin /settings e2e tests — HTML form for the system_config
//! singleton (fix-client-ip).
//!
//! Covers:
//! - GET /settings requires auth (302 → /login)
//! - GET /settings renders the form with current values + CSRF
//! - POST /settings with valid input → 302 to /settings; row updated
//! - POST /settings with custom_lb + no header key → accepted
//! - POST /settings with an invalid header name → re-render with
//!   inline error; row unchanged
//! - POST /settings with bad mode → re-render with inline error
//! - POST without CSRF → 403
//!
//! Prerequisite: `make build` (or `cargo build --release -p ngx -p tun`).

use crate::admin_harness::AdminClient;
use crate::harness::{NgxProcess, init_pangolin_db};
use scraper::{Html, Selector};

async fn start_ngx() -> NgxProcess {
    NgxProcess::start(init_pangolin_db).await
}

/// Whether the settings panel with the given id is hidden.
///
/// The panel that is not the active tab carries the `hidden`
/// attribute, so the operator sees one panel at a time.
fn panel_is_hidden(body: &str, panel: &str) -> bool {
    let doc = Html::parse_document(body);
    let selector = Selector::parse(&format!("#settings-panel-{panel}")).expect("the selector");
    let element = doc
        .select(&selector)
        .next()
        .unwrap_or_else(|| panic!("the {panel} panel is on the page"));
    element.value().attr("hidden").is_some()
}

// ── §1 — Unauthenticated GET redirects to /login ────────────────────────────

#[tokio::test]
async fn settings_unauth_redirects_to_login() {
    let ngx = start_ngx().await;
    let client = AdminClient::build_http_client();
    let resp = client
        .get(&ngx.admin_url("/settings"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        302,
        "unauthenticated GET /settings should redirect"
    );
    let loc = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        loc.contains("/login"),
        "redirect should point to /login, got {loc}"
    );
}

// ── §2 — GET renders form with current values ──────────────────────────────

#[tokio::test]
async fn settings_get_renders_with_defaults() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let resp = client.get("/settings").await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body = resp.text().await.unwrap();

    // Form targets /settings (POST).
    assert!(
        body.contains(r#"action="/settings""#),
        "form action missing"
    );
    // CSRF token present.
    assert!(body.contains(r#"name="_csrf""#), "CSRF input missing");
    // Direct mode is the seeded default — radio button pre-selected.
    assert!(
        body.contains(r#"value="direct" checked"#),
        "direct mode should be pre-selected; \
         the seeded default is direct"
    );
    // Cloudflare + custom_lb radio buttons present but unchecked.
    assert!(body.contains(r#"value="cloudflare""#));
    assert!(body.contains(r#"value="custom_lb""#));
    // The gateway-header switch and the three first-level header
    // inputs are always visible (issue #115).
    assert!(
        body.contains(r#"name="pgl_headers_enabled""#),
        "pgl_headers_enabled input missing"
    );
    for field in [
        "client_ip_header",
        "client_country_header",
        "client_region_header",
    ] {
        assert!(
            body.contains(&format!(r#"name="{field}""#)),
            "{field} input missing"
        );
    }
    // The old trusted_headers textarea is gone.
    assert!(
        !body.contains(r#"name="trusted_headers""#),
        "trusted_headers textarea must be removed"
    );
}

// ── §3 — POST with cloudflare succeeds and round-trips ─────────────────────

#[tokio::test]
async fn settings_post_cloudflare_round_trip() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form("/settings", &[("provider", "cloudflare"), ("_csrf", &csrf)])
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        302,
        "successful POST should redirect to /settings"
    );

    // GET reflects the change.
    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains(r#"value="cloudflare" checked"#),
        "cloudflare should be pre-selected after POST; got body: {}",
        body
    );
}

// ── §4 — POST custom_lb without a header key is accepted ────────────────────
#[tokio::test]
async fn settings_post_custom_lb_without_headers_accepted() {
    // An unconfigured first-level header key is valid — the matching
    // value is simply empty (issue #115). The old `trusted_headers`
    // list was mandatory in this mode.
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .unwrap();

    let resp = client
        .post_form("/settings", &[("provider", "custom_lb"), ("_csrf", &csrf)])
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        302,
        "custom_lb without a header key must be accepted"
    );

    // GET reflects the change.
    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains(r#"value="custom_lb" checked"#),
        "custom_lb should be pre-selected after POST; got body: {}",
        body
    );
}

// ── §4b — POST with an invalid header name is rejected ──────────────────────
#[tokio::test]
async fn settings_post_invalid_header_name_rejected() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .unwrap();

    let resp = client
        .post_form(
            "/settings",
            &[
                ("provider", "custom_lb"),
                ("client_ip_header", "bad header"),
                ("_csrf", &csrf),
            ],
        )
        .await
        .unwrap();
    // Validation error re-renders the form. flash_error would be 200
    // OK with an error fragment; we just check the error is surfaced
    // and names the offending field.
    let status = resp.status().as_u16();
    assert!(
        (400..500).contains(&status) || status == 200,
        "an invalid header name should be rejected, got {status}"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("client_ip_header"),
        "the error must name the offending field, got: {body}"
    );

    // GET still shows the prior mode (defaults) — the update was not applied.
    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains(r#"value="direct" checked"#),
        "direct mode should remain after rejected POST; \
         body shows otherwise: {}",
        body
    );
}

// ── §5 — POST invalid mode is rejected ─────────────────────────────────────

#[tokio::test]
async fn settings_post_invalid_mode_rejected() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .unwrap();

    let resp = client
        .post_form(
            "/settings",
            &[("provider", "not-a-real-mode"), ("_csrf", &csrf)],
        )
        .await
        .unwrap();
    let status = resp.status().as_u16();
    assert!(
        (400..500).contains(&status) || status == 200,
        "invalid mode should be rejected, got {status}"
    );

    // Defaults preserved.
    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains(r#"value="direct" checked"#),
        "direct mode should remain after invalid-mode POST"
    );
}

// ── §6 — POST without CSRF is forbidden ────────────────────────────────────

#[tokio::test]
async fn settings_post_no_csrf_forbidden() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let resp = client
        .post_form(
            "/settings",
            &[
                ("provider", "direct"),
                // no _csrf
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        403,
        "missing CSRF should be forbidden"
    );
}

// ── §7 — The IP reputation settings (issue #141) ───────────────────────────
//
// The reputation configuration lives in the database, not in
// `ngx.yml`, and is edited from its own form on the settings page.

#[tokio::test]
async fn settings_page_renders_the_reputation_form() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains(r#"action="/settings/badbots""#),
        "the reputation form must be present"
    );
    for field in [
        "badbots_enabled",
        "badbots_evidence_policy",
        "badbots_abuseipdb_api_key",
        "badbots_crowdsec_api_key",
    ] {
        assert!(
            body.contains(&format!(r#"name="{field}""#)),
            "{field} input missing"
        );
    }
    // The check is on by default (the feature needs no configuration)
    // — but the e2e harness turns it off, so the page renders it
    // unchecked. The seeded default itself is pinned by the
    // `badbots_config_seeded_after_migrate` unit test.
    assert!(
        body.contains(r#"name="badbots_enabled" value="true""#),
        "the reputation switch must be present"
    );
    assert!(
        !body.contains(r#"name="badbots_enabled" value="true" checked"#),
        "the e2e harness turns the reputation check off"
    );
    // The list-refresh-interval setting is gone (issue #151): the
    // library owns the refresh cadence now, so the page offers no
    // interval — it only tells the operator where the cadence comes
    // from.
    assert!(
        !body.contains("badbots_feed_refresh_interval_secs"),
        "the removed setting must not be on the page"
    );
    assert!(
        !body.contains("List refresh interval"),
        "the removed setting must not be on the page"
    );
    assert!(
        body.contains("at most once a day"),
        "the page must say where the refresh cadence comes from: {body}"
    );
}

#[tokio::test]
async fn settings_post_reputation_saves_the_row_without_echoing_the_key() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form(
            "/settings/badbots",
            &[
                ("_csrf", &csrf),
                ("badbots_enabled", "true"),
                ("badbots_evidence_policy", "strict"),
                ("badbots_abuseipdb_api_key", "secret-key"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        302,
        "a successful save redirects back to the settings page"
    );

    // The row carries the new settings.
    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let enabled: i64 = conn
        .query_row("SELECT enabled FROM badbots_config WHERE id = 1", [], |r| {
            r.get(0)
        })
        .expect("the row exists");
    assert_eq!(enabled, 1, "the check must stay on");
    let policy: String = conn
        .query_row(
            "SELECT evidence_policy FROM badbots_config WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .expect("the row exists");
    assert_eq!(policy, "strict", "the policy must be stored");
    let key: Option<String> = conn
        .query_row(
            "SELECT abuseipdb_api_key FROM badbots_config WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .expect("the row exists");
    assert_eq!(key.as_deref(), Some("secret-key"), "the key must be stored");

    // The key is never rendered back into the page.
    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        !body.contains("secret-key"),
        "the stored key must never be rendered back into the page"
    );
    assert!(
        body.contains("configured"),
        "the page must say that a key is configured"
    );
}

#[tokio::test]
async fn settings_post_reputation_rejects_a_bad_policy_inline() {
    // A failure re-renders the settings page with the message inline
    // — not a standalone error page — so the operator sees it where
    // they were.
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form(
            "/settings/badbots",
            &[
                ("_csrf", &csrf),
                ("badbots_enabled", "true"),
                ("badbots_evidence_policy", "bogus"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the page is re-rendered");
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("bogus"),
        "the error must name the offending value: {body}"
    );
    assert!(
        body.contains(r#"action="/settings/badbots""#),
        "the reputation form must still be on the page: {body}"
    );
    // The message belongs to the reputation panel and to no other
    // panel (issue #364).
    assert!(
        body.contains(r#"data-testid="badbots-error""#),
        "the error must be shown in the reputation panel: {body}"
    );
    assert!(
        !body.contains(r#"data-testid="settings-error""#),
        "the gateway panel must have no error: {body}"
    );
    assert!(
        !body.contains(r#"data-testid="dashboard-error""#),
        "the dashboard panel must have no error: {body}"
    );
    assert!(
        !panel_is_hidden(&body, "reputation"),
        "the operator stays on the reputation panel: {body}"
    );

    // The row is unchanged — a rejected form never writes.
    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let policy: String = conn
        .query_row(
            "SELECT evidence_policy FROM badbots_config WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .expect("the row exists");
    assert_eq!(policy, "lenient", "a rejected form must not write");
}

// ── The dashboard card (issue #185, reworked by issue #262) ───────────────
//
// The dashboard channel's settings live in the database, not in
// `ngx.yml`: the operator sets the bearer token and the dash API from
// this card, and the change takes effect without a restart.

/// The settings page shows the dashboard card: the node id (the
/// hostname), the dash API and the token — and no longer the
/// fingerprint of the dashboard key (issue #364).
#[tokio::test]
async fn settings_page_renders_the_dashboard_card() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains(r#"action="/settings/dashboard""#),
        "the dashboard form must be present"
    );
    for field in ["dashboard_dash_api", "dashboard_access_token"] {
        assert!(
            body.contains(&format!(r#"name="{field}""#)),
            "{field} input missing"
        );
    }
    // The node key is a **masked** credential field (issue #371): the
    // operator has to be able to read the node's identity, and to
    // replace it when the dashboard does not know it any more.
    assert!(
        body.contains(r#"name="dashboard_node_key""#),
        "the node key must be a form field"
    );
    assert!(
        body.contains(r#"type="password" name="dashboard_node_key""#),
        "the node key field must be masked"
    );
    assert!(
        body.contains(r#"type="password" name="dashboard_access_token""#),
        "the access token field must be masked"
    );
    // The runtime mode is a field of its own (issue #371).
    assert!(
        body.contains(r#"name="dashboard_is_cluster""#),
        "the runtime mode must be a form field"
    );
    // The node id is shown — it is how the dashboard knows the node,
    // and it is the machine's hostname.
    assert!(
        body.contains(r#"id="dashboard-node-id""#),
        "the node id must be shown"
    );
    assert!(
        body.contains(&pangolin_core::node_id()),
        "the node id must be the hostname: {body}"
    );
    // The fingerprint of the key the node trusts is gone from the page.
    assert!(
        !body.contains(r#"id="dashboard-key-fingerprint""#),
        "the key fingerprint must not be shown"
    );
    // Neither credential has a "remove" checkbox: an empty access
    // token field clears it, an empty node key field keeps it.
    assert!(
        !body.contains("dashboard_token_clear"),
        "the access token must not have a 'remove' checkbox"
    );
}

/// The node id is shown as **text**, not as an input.
///
/// It is the hostname, read at runtime — it never was a form field,
/// and an input that cannot be edited still looks like one that can
/// (issue #368).
#[tokio::test]
async fn the_node_id_is_not_an_editable_field() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let body = client
        .get("/settings?tab=dashboard")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let doc = Html::parse_document(&body);
    let selector = Selector::parse("#dashboard-node-id").expect("the selector");
    let element = doc
        .select(&selector)
        .next()
        .expect("the node id is on the page");
    assert!(
        element.value().name() != "input",
        "the node id must not be an input: {element:?}"
    );
    assert!(
        body.contains(r#"data-testid="dashboard-node-id-readonly""#),
        "the node id must carry a read-only badge: {body}"
    );
}

/// The polled fragment marks its own answer.
///
/// An expired session makes the admin redirect to `/login`; the XHR
/// follows it and htmx would swap the login page into the status card
/// — taking the element that carries the poll with it. The marker is
/// what tells the page's guard that the answer is the fragment
/// (issue #368).
#[tokio::test]
async fn the_dashboard_status_fragment_marks_its_own_answer() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let resp = client.get("/api/settings/dashboard/status").await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers()
            .get("X-Pangolin-Fragment")
            .and_then(|v| v.to_str().ok()),
        Some("dashboard-status"),
        "the fragment must mark its own answer"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.contains(r#"data-testid="dashboard-status""#),
        "the fragment is the status block: {body}"
    );
}

/// The connection status lives in the **left** column, and the right
/// column does not repeat it (issue #368).
#[tokio::test]
async fn the_connection_status_lives_in_the_left_column() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let body = client
        .get("/settings?tab=dashboard")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let doc = Html::parse_document(&body);
    let status = Selector::parse("[data-testid=dashboard-status]").expect("the selector");
    let status = doc
        .select(&status)
        .next()
        .expect("the status block is on the page");
    // The status block is a descendant of the left column.
    let mut ancestor = status.parent();
    let mut in_the_left_column = false;
    while let Some(node) = ancestor {
        if node
            .value()
            .as_element()
            .and_then(|e| e.attr("data-testid"))
            == Some("dashboard-side")
        {
            in_the_left_column = true;
            break;
        }
        ancestor = node.parent();
    }
    assert!(
        in_the_left_column,
        "the status block must live inside the left column"
    );
}

/// The panel shows the node key the gateway generated (issue #368).
///
/// The key is the node's identity on the channel: the operator has to
/// be able to read it, and it is shown as text — the panel has no
/// field for it.
#[tokio::test]
async fn the_dashboard_panel_shows_the_generated_node_key() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");
    let resp = client
        .post_form(
            "/settings/dashboard",
            &[
                ("_csrf", &csrf),
                ("dashboard_access_token", "the-operator-access-token"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let node_key: String = conn
        .query_row("SELECT node_key FROM api_config WHERE id = 1", [], |r| {
            r.get(0)
        })
        .expect("the row exists");
    assert_eq!(
        node_key.len(),
        43,
        "the generated node key is 43 base64url characters: {node_key}"
    );

    let body = client
        .get("/settings?tab=dashboard")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let doc = Html::parse_document(&body);
    let selector = Selector::parse("#dashboard-node-key").expect("the selector");
    let element = doc
        .select(&selector)
        .next()
        .expect("the node key is on the page");
    // The node key is a **masked** field (issue #371): the field
    // carries the true value — the mask is a display concern only.
    assert_eq!(
        element.value().attr("type"),
        Some("password"),
        "the node key field must be masked: {element:?}"
    );
    assert_eq!(
        element.value().attr("value"),
        Some(node_key.as_str()),
        "the panel must carry the generated node key"
    );
}

/// A credential that cannot travel in a request header is refused.
///
/// The channel puts the node key and the access token in a request
/// header: a value with a non-ASCII character would kill the channel
/// on its first request, so it is refused at the door.
#[tokio::test]
async fn settings_post_dashboard_refuses_a_credential_that_cannot_travel_in_a_header() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form(
            "/settings/dashboard",
            &[("_csrf", &csrf), ("dashboard_access_token", "the-tökén")],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the page is re-rendered");
    let body = resp.text().await.unwrap();
    assert!(
        body.contains(r#"data-testid="dashboard-error""#),
        "the error must be shown in the dashboard card: {body}"
    );

    // Nothing was written.
    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let token: String = conn
        .query_row(
            "SELECT access_token FROM api_config WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .expect("the row exists");
    assert_eq!(token, "", "a refused form must not write");
}

/// A plain-HTTP dashboard address is accepted (issue #366).
///
/// The address is the operator's to fill in: a self-hosted deployment
/// or a test environment has no certificate. The protocol does not
/// decide that for them — the cost of a clear-text link is written
/// down in `docs/apis/dash.md` instead of being forbidden here.
#[tokio::test]
async fn settings_post_dashboard_accepts_a_plain_http_dashboard_address() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form(
            "/settings/dashboard",
            &[
                ("_csrf", &csrf),
                ("dashboard_dash_api", "http://dash.example.com/api/v1/"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        302,
        "a plain-HTTP address is accepted"
    );

    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let dash_api: String = conn
        .query_row("SELECT dash_api FROM api_config WHERE id = 1", [], |r| {
            r.get(0)
        })
        .expect("the row exists");
    assert_eq!(dash_api, "http://dash.example.com/api/v1/");
}

/// A dashboard address that does not speak http or https is refused.
#[tokio::test]
async fn settings_post_dashboard_refuses_an_unsupported_dashboard_scheme() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form(
            "/settings/dashboard",
            &[
                ("_csrf", &csrf),
                ("dashboard_dash_api", "ftp://dash.example.com/api/v1/"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the page is re-rendered");
    let body = resp.text().await.unwrap();
    assert!(
        body.contains(r#"data-testid="dashboard-error""#),
        "the error must be shown in the dashboard card: {body}"
    );

    // Nothing was written.
    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let dash_api: String = conn
        .query_row("SELECT dash_api FROM api_config WHERE id = 1", [], |r| {
            r.get(0)
        })
        .expect("the row exists");
    assert_eq!(dash_api, "", "a refused form must not write");
}

/// The dashboard form writes the row — the access token in the clear
/// and the node key the gateway generated — and the page shows them
/// back, so the operator can read the credentials (issue #364,
/// issue #366, issue #368).
#[tokio::test]
async fn settings_post_dashboard_saves_the_row_and_shows_the_credentials_back() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form(
            "/settings/dashboard",
            &[
                ("_csrf", &csrf),
                ("dashboard_access_token", "the-operator-access-token"),
                ("dashboard_dash_api", "https://dash.example.com/api/v1/"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        302,
        "a successful save redirects back to the settings page"
    );
    assert_eq!(
        resp.headers().get("location").and_then(|v| v.to_str().ok()),
        Some("/settings?tab=dashboard&notice=saved"),
        "the operator stays on the dashboard tab"
    );

    // The row carries the new settings — and a node key the gateway
    // made up, because the operator cannot type one.
    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let (node_key, access_token, dash_api): (String, String, String) = conn
        .query_row(
            "SELECT node_key, access_token, dash_api FROM api_config WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("the row exists");
    assert_eq!(
        node_key.len(),
        43,
        "the save must generate a node key: {node_key}"
    );
    assert_eq!(
        access_token, "the-operator-access-token",
        "the access token must be stored"
    );
    assert_eq!(
        dash_api, "https://dash.example.com/api/v1/",
        "the dash API must be stored"
    );

    // And the page renders them back — **masked**, on the tab that
    // shows them. The mask is a display concern: the field carries the
    // true value and submits the true value (issue #371).
    let body = client
        .get("/settings?tab=dashboard")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let doc = Html::parse_document(&body);
    let selector = Selector::parse("#dashboard-node-key").expect("the selector");
    let element = doc
        .select(&selector)
        .next()
        .expect("the node key is on the page");
    assert_eq!(
        element.value().attr("type"),
        Some("password"),
        "the node key field must be masked: {element:?}"
    );
    assert_eq!(
        element.value().attr("value"),
        Some(node_key.as_str()),
        "the node key field must carry the true value"
    );
    let selector = Selector::parse("#dashboard-access-token").expect("the selector");
    let field = doc
        .select(&selector)
        .next()
        .expect("the access token field is on the page");
    assert_eq!(
        field.value().attr("value"),
        Some("the-operator-access-token"),
        "the access token must be rendered in cleartext"
    );

    // The other tabs do not carry the credentials.
    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        !body.contains(&node_key),
        "the node key must not ride along on a tab that does not show it: {body}"
    );
    assert!(
        !body.contains("the-operator-access-token"),
        "the access token must not ride along on a tab that does not show it: {body}"
    );
}

/// An empty access token field **clears** the stored access token —
/// and leaves the node key alone (issue #364, issue #366).
#[tokio::test]
async fn settings_post_dashboard_clears_the_access_token_when_the_field_is_empty() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    client
        .post_form(
            "/settings/dashboard",
            &[
                ("_csrf", &csrf),
                ("dashboard_access_token", "the-operator-access-token"),
                ("dashboard_dash_api", "https://dash.example.com/api/v1/"),
            ],
        )
        .await
        .unwrap();

    // The save generated the node key.
    let generated = {
        let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
        let node_key: String = conn
            .query_row("SELECT node_key FROM api_config WHERE id = 1", [], |r| {
                r.get(0)
            })
            .expect("the row exists");
        node_key
    };

    // A second save with an empty access token field clears the
    // stored one.
    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");
    let resp = client
        .post_form(
            "/settings/dashboard",
            &[
                ("_csrf", &csrf),
                ("dashboard_access_token", ""),
                ("dashboard_dash_api", "https://dash.example.com/api/v1/"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let (node_key, access_token): (String, String) = conn
        .query_row(
            "SELECT node_key, access_token FROM api_config WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("the row exists");
    assert_eq!(
        access_token, "",
        "an empty access token field must clear the stored access token"
    );
    assert_eq!(
        node_key, generated,
        "the access token field must not touch the node key"
    );
}

/// A form that does not mention the credentials at all keeps them.
#[tokio::test]
async fn settings_post_dashboard_keeps_the_credentials_when_the_fields_are_absent() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");
    client
        .post_form(
            "/settings/dashboard",
            &[
                ("_csrf", &csrf),
                ("dashboard_access_token", "the-operator-access-token"),
            ],
        )
        .await
        .unwrap();

    // The save generated the node key.
    let generated = {
        let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
        let node_key: String = conn
            .query_row("SELECT node_key FROM api_config WHERE id = 1", [], |r| {
                r.get(0)
            })
            .expect("the row exists");
        node_key
    };

    // A save that carries no credential field at all keeps the stored
    // ones.
    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");
    let resp = client
        .post_form("/settings/dashboard", &[("_csrf", &csrf)])
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let (node_key, access_token): (String, String) = conn
        .query_row(
            "SELECT node_key, access_token FROM api_config WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("the row exists");
    assert_eq!(
        node_key, generated,
        "a form that does not mention the node key must keep it"
    );
    assert_eq!(
        access_token, "the-operator-access-token",
        "a form that does not mention the access token must keep it"
    );
}

/// A `+` in the access token is a character of the access token, not
/// the form encoding's "space" (issue #364).
#[tokio::test]
async fn settings_post_dashboard_keeps_a_plus_in_the_access_token() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");
    let resp = client
        .post_form(
            "/settings/dashboard",
            &[("_csrf", &csrf), ("dashboard_access_token", "ab+cd")],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let token: String = conn
        .query_row(
            "SELECT access_token FROM api_config WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .expect("the row exists");
    assert_eq!(token, "ab+cd", "the `+` must survive the round trip");
}

/// An empty dash API field puts the built-in default back in force.
#[tokio::test]
async fn settings_post_dashboard_falls_back_to_the_built_in_dash_api() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");
    client
        .post_form(
            "/settings/dashboard",
            &[
                ("_csrf", &csrf),
                ("dashboard_dash_api", "https://dash.example.com/api/v1/"),
            ],
        )
        .await
        .unwrap();

    // The card shows the configured address.
    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains("https://dash.example.com/api/v1/"),
        "the configured dash API must be shown: {body}"
    );

    // Clearing the field puts the built-in default back in force.
    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");
    let resp = client
        .post_form(
            "/settings/dashboard",
            &[("_csrf", &csrf), ("dashboard_dash_api", "")],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let dash_api: String = conn
        .query_row("SELECT dash_api FROM api_config WHERE id = 1", [], |r| {
            r.get(0)
        })
        .expect("the row exists");
    assert_eq!(dash_api, "", "the stored dash API must be empty");

    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains(pangolin_core::db::DEFAULT_DASH_API),
        "the built-in default must be shown: {body}"
    );
}

// ── §8 — The version counters (issue #273) ─────────────────────────────────
//
// The two global singletons carry two version counters: the node's own
// `revision` and the `synced_revision` the dashboard last pushed. The
// settings page shows both, and says that the dashboard's next sync
// overwrites a local change when the two differ.

#[tokio::test]
async fn the_settings_page_shows_the_two_versions_and_the_overwrite_notice() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains(r#"data-testid="system-config-revision""#),
        "the page must show the version counters: {body}"
    );
    assert!(
        body.contains(r#"data-testid="badbots-revision""#),
        "the page must show the reputation counters: {body}"
    );
    // A node that never synchronised with the dashboard carries
    // revision 1 and synced_revision 0 — the two differ, so the page
    // warns that the dashboard's next sync overwrites the local
    // configuration.
    assert!(
        body.contains(r#"data-testid="system-config-drift""#),
        "a node that never synchronised must warn the operator: {body}"
    );
    assert!(
        body.contains(r#"data-testid="badbots-drift""#),
        "the reputation card must warn the operator too: {body}"
    );
}

#[tokio::test]
async fn a_synchronised_configuration_shows_no_overwrite_notice() {
    // The row is seeded as the dashboard left it: the two counters
    // are equal, so nothing is going to be overwritten.
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = rusqlite::Connection::open(db_path).expect("open db");
        conn.execute(
            "UPDATE system_config SET revision = 3, synced_revision = 3 WHERE id = 1",
            [],
        )
        .expect("seed the counters");
        conn.execute(
            "UPDATE badbots_config SET revision = 2, synced_revision = 2 WHERE id = 1",
            [],
        )
        .expect("seed the counters");
    })
    .await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let body = client.get("/settings").await.unwrap().text().await.unwrap();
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

#[tokio::test]
async fn a_local_change_moves_the_revision_and_keeps_the_drift_notice() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    // The operator changes the provider in the admin UI — a **local**
    // write: the revision moves, the sync counter does not.
    let resp = client
        .post_form(
            "/settings",
            &[
                ("_csrf", &csrf),
                ("provider", "cloudflare"),
                ("origin_guard_enabled", "false"),
                ("pgl_headers_enabled", "true"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let conn = rusqlite::Connection::open(ngx.db_path()).expect("open db");
    let (revision, synced_revision): (i64, i64) = conn
        .query_row(
            "SELECT revision, synced_revision FROM system_config WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("the row exists");
    assert_eq!(revision, 2, "the content changed, so the revision moved");
    assert_eq!(
        synced_revision, 0,
        "a local write must not move the sync counter"
    );

    // The page still warns that the dashboard's next sync overwrites
    // the local change.
    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    assert!(
        body.contains(r#"data-testid="system-config-drift""#),
        "a local change must warn the operator: {body}"
    );
}

// ── The tabs (issue #364) ─────────────────────────────────────────────────
//
// The settings page carries three panels and shows one of them at a
// time. The tab is a link — `/settings?tab=…` — so the switch is a
// whole-page GET and needs no client-side JavaScript.

/// Every panel is rendered into the same HTML; the tab decides which
/// one is open.
#[tokio::test]
async fn settings_renders_every_panel_and_the_tab_decides_which_one_is_open() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let body = client.get("/settings").await.unwrap().text().await.unwrap();
    for action in ["/settings", "/settings/badbots", "/settings/dashboard"] {
        assert!(
            body.contains(&format!(r#"action="{action}""#)),
            "the {action} form must be on the page: {body}"
        );
    }
    for href in [
        "/settings?tab=gateway",
        "/settings?tab=reputation",
        "/settings?tab=dashboard",
    ] {
        assert!(
            body.contains(&format!(r#"href="{href}""#)),
            "the {href} tab must be on the page: {body}"
        );
    }
    // Without a tab the gateway panel is the open one.
    assert!(!panel_is_hidden(&body, "gateway"));
    assert!(panel_is_hidden(&body, "reputation"));
    assert!(panel_is_hidden(&body, "dashboard"));
}

/// A deep link opens the panel it names.
#[tokio::test]
async fn settings_deep_link_opens_the_panel_it_names() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let body = client
        .get("/settings?tab=dashboard")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!panel_is_hidden(&body, "dashboard"));
    assert!(panel_is_hidden(&body, "gateway"));
    assert!(panel_is_hidden(&body, "reputation"));

    let body = client
        .get("/settings?tab=reputation")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!panel_is_hidden(&body, "reputation"));
    assert!(panel_is_hidden(&body, "gateway"));
    assert!(panel_is_hidden(&body, "dashboard"));
}

/// An unknown tab falls back to the gateway panel.
#[tokio::test]
async fn settings_falls_back_to_the_gateway_panel_for_an_unknown_tab() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let body = client
        .get("/settings?tab=not-a-tab")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!panel_is_hidden(&body, "gateway"));
    assert!(panel_is_hidden(&body, "reputation"));
    assert!(panel_is_hidden(&body, "dashboard"));
}

/// A successful save sends the operator back to the tab the form is
/// on.
#[tokio::test]
async fn a_successful_save_comes_back_to_the_same_tab() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form(
            "/settings/dashboard",
            &[
                ("_csrf", &csrf),
                ("dashboard_access_token", "the-operator-access-token"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        resp.headers().get("location").and_then(|v| v.to_str().ok()),
        // The dashboard panel's redirect carries the notice of the
        // action that brought the operator back (issue #368).
        Some("/settings?tab=dashboard&notice=saved")
    );

    let resp = client
        .post_form(
            "/settings/badbots",
            &[
                ("_csrf", &csrf),
                ("badbots_enabled", "true"),
                ("badbots_evidence_policy", "strict"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        resp.headers().get("location").and_then(|v| v.to_str().ok()),
        Some("/settings?tab=reputation")
    );

    let resp = client
        .post_form("/settings", &[("_csrf", &csrf), ("provider", "direct")])
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302);
    assert_eq!(
        resp.headers().get("location").and_then(|v| v.to_str().ok()),
        Some("/settings?tab=gateway")
    );
}

/// The page carries the bearer token in cleartext, so it must not be
/// cached.
#[tokio::test]
async fn the_settings_page_is_not_cached() {
    let ngx = start_ngx().await;
    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();

    let resp = client.get("/settings").await.unwrap();
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "the page carries the bearer token in cleartext"
    );
}
