//! Tunnels HTMX partials.
//!
//! * `GET /api/tun/sessions` — the live tunnel sessions, grouped by
//!   node (issue #291). The `/tun` page polls it, so a session that
//!   comes or goes shows up without a full page reload.

use std::sync::Arc;

use askama::Template;
use bytes::Bytes;
use http::Response;
use http_body_util::Full;

use crate::App;
use crate::i18n::Lang;
use crate::templates::TunnelsSessionsView;

use super::helpers::session_nodes;

type Resp = Response<Full<Bytes>>;

/// `GET /api/tun/sessions` — the live tunnel sessions, as an HTMX
/// fragment.
///
/// The fragment carries live state, so the response says `no-store`: a
/// cached fragment would show the operator sessions that are already
/// gone.
///
/// The **CSRF token is substituted here**: the fragment carries the
/// "select as active" and the "disconnect" buttons, and the page
/// replaces the region with this fragment every two seconds. An
/// unsubstituted `__CSRF__` would leave the buttons posting a
/// placeholder, and every click would be refused with a `403` two
/// seconds after the page was loaded.
pub async fn api_sessions(app: &Arc<App>, csrf: &str, lang: Lang) -> http::Result<Resp> {
    Ok(session_fragment(app, csrf, lang))
}

/// The sessions fragment, as a response.
///
/// Both the page's poll and the operator's two actions answer with it,
/// so the region the operator is looking at is replaced by the very
/// markup the page would have rendered.
pub(super) fn session_fragment(app: &Arc<App>, csrf: &str, lang: Lang) -> Resp {
    let html = TunnelsSessionsView {
        nodes: session_nodes(app),
        lang,
    }
    .render()
    .unwrap_or_else(|e| {
        // A template that does not render is a bug, and the page's
        // poll would replace the panel with nothing on every tick —
        // the operator would see an empty panel and no clue.
        log::error!("tunnel: the sessions fragment does not render: {e}");
        String::new()
    });
    let mut resp = Response::builder()
        .status(200)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(Full::new(Bytes::from(crate::render_with_csrf(html, csrf))))
        .unwrap();
    // The fragment carries live state: a cached one would show the
    // operator sessions that are already gone.
    resp.headers_mut()
        .insert("Cache-Control", http::HeaderValue::from_static("no-store"));
    resp
}
