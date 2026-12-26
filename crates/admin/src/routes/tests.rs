//! The listener's route surface — what it answers without a session.
//!
//! The admin listener answers three kinds of path without credentials:
//! the status endpoints an operator's probe calls, the login page, and
//! the static assets the login page loads. Everything else is a
//! functional route and needs a session.
//!
//! The test below pins that surface: one representative path per route
//! group, each one answered with a redirect to the login page. A
//! functional route that slips out of the gate shows up here as a path
//! that answers something else than a redirect (issue #419).

use std::sync::Arc;

use bytes::Bytes;
use http::header;

use crate::App;
use crate::state::SessionStore;

/// One representative path per route group of `crates/admin/src/lib.rs`,
/// with the method the route is served with.
///
/// The groups are the unit that changes: a new resource adds its own
/// entry here, and a route that leaves the gate stops answering with a
/// redirect.
const REPRESENTATIVE_ROUTES: &[(&str, &str)] = &[
    // The Overview — the root of the admin UI.
    ("/", "GET"),
    // The resource pages.
    ("/sites", "GET"),
    ("/domains", "GET"),
    ("/tun", "GET"),
    ("/certs", "GET"),
    ("/dns", "GET"),
    ("/traffic", "GET"),
    ("/ratelimit", "GET"),
    ("/logs", "GET"),
    ("/settings", "GET"),
    // The edge cache's catalog — the page and its table (issue #418).
    ("/cache", "GET"),
    // The language switcher: it writes the language cookie, so it is a
    // functional route like every other one (issue #419).
    ("/lang/en", "GET"),
    // A site's own sub-page.
    ("/site/example/domains", "GET"),
    // The HTMX fragments — one per resource that serves any.
    ("/api/certs/summary", "GET"),
    ("/api/system/config", "GET"),
    ("/api/badbots/config", "GET"),
    ("/api/traffic/kpis", "GET"),
    ("/api/ratelimit/kpis", "GET"),
    ("/api/cache/card", "GET"),
    ("/api/cache/entries", "GET"),
    ("/api/logs/bots/summary", "GET"),
    ("/api/tun/sessions", "GET"),
    ("/api/settings/dashboard/status", "GET"),
    // The write-only routes. The gate runs before the CSRF check, so
    // they redirect too instead of answering 403.
    ("/cache/clear", "POST"),
    ("/api/reload", "POST"),
];

/// The anonymous surface of the admin listener is the status endpoints.
///
/// The regression this pins: `GET /lang/{code}` writes the language
/// cookie and was reachable without a session — the one anonymous write
/// on the listener. Every functional route answers a redirect to the
/// login page instead (issue #419).
#[tokio::test]
async fn the_admin_anonymous_surface_is_the_status_endpoints() {
    let (app, _dir) = start().await;
    let sessions = SessionStore::default();

    for (path, method) in REPRESENTATIVE_ROUTES {
        let resp = crate::handle(
            app.clone(),
            &sessions,
            path,
            method,
            None,
            None,
            Bytes::new(),
            Bytes::new(),
        )
        .await
        .expect("the listener answers");

        assert_eq!(
            resp.status().as_u16(),
            302,
            "{method} {path} must answer a redirect to the login page"
        );
        let location = resp
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            location.starts_with("/login"),
            "{method} {path} must redirect to the login page, got {location:?}"
        );
    }
}

/// The login page and the static assets it loads stay reachable
/// without a session — they are the operator's way in.
///
/// The regression this pins: the gate that keeps the functional routes
/// out must not close the door (issue #419).
#[tokio::test]
async fn the_login_page_and_its_assets_stay_anonymous() {
    let (app, _dir) = start().await;
    let sessions = SessionStore::default();

    for path in ["/login", "/assets/app.js", "/favicon.ico"] {
        let resp = crate::handle(
            app.clone(),
            &sessions,
            path,
            "GET",
            None,
            None,
            Bytes::new(),
            Bytes::new(),
        )
        .await
        .expect("the listener answers");

        assert_eq!(
            resp.status().as_u16(),
            200,
            "{path} must answer without a session"
        );
    }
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
