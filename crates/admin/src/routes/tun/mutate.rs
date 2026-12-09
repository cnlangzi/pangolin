//! Tunnels POST / DELETE handlers.

use std::sync::Arc;

use bytes::Bytes;
use http::Response;
use http_body_util::Full;

use crate::{App, redirect_response};
use pangolin_core::types::Tun;

use super::helpers::{generate_token, parse_datetime};
use super::pages::{render_create_page_with_error, render_edit_page_with_error};
use crate::i18n::Lang;
use crate::routes::helpers::{bad_request_page, parse_form};

use std::collections::HashMap;

type Resp = Response<Full<Bytes>>;

/// The parsed contents of a tun form.
pub struct TunForm {
    pub name: String,
    /// The token the submission carries, if any. `None` means "keep
    /// the stored token" on update and "generate one" on create.
    pub token: Option<String>,
    pub enabled: bool,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Parse and validate a tun form.
///
/// The same parser serves the HTML form and the dashboard-facing JSON
/// API (issue #185) — a submission the form rejects is rejected here
/// too, with the same message.
///
/// * `name` — the tun's name: from the form on create, from the path
///   on update.
/// * `existing` — the stored row on update, `None` on create. It
///   supplies the defaults of the fields the submission omits.
pub fn parse_tun_form(
    params: &HashMap<String, String>,
    name: &str,
    existing: Option<&Tun>,
    lang: Lang,
) -> Result<TunForm, String> {
    // The name is the primary key, so it is only checked when the row
    // is created — an edit cannot change it.
    if existing.is_none() {
        if name.is_empty() {
            return Err(lang.t("tunnels.error.name_required").into_owned());
        }
        if name.len() > 64 {
            return Err(lang.t("tunnels.error.name_too_long").into_owned());
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c.is_ascii_digit() || c == '_' || c == '-')
        {
            return Err(lang.t("tunnels.error.name_charset").into_owned());
        }
    }

    let token = params.get("token").cloned().filter(|t| !t.is_empty());
    let enabled = params
        .get("enabled")
        .map(|v| v == "1")
        .unwrap_or_else(|| existing.map(|t| t.enabled).unwrap_or(true));
    let expires_at = match params.get("expires_at") {
        Some(raw) if raw.is_empty() => None,
        Some(raw) => parse_datetime(Some(raw.as_str())),
        None => existing.and_then(|t| t.expires_at),
    };

    Ok(TunForm {
        name: name.to_string(),
        token,
        enabled,
        expires_at,
    })
}

pub async fn handle_create(
    app: &Arc<App>,
    body: &[u8],
    csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    let params = parse_form(body);
    let name = params.get("name").cloned().unwrap_or_default();

    let parsed = match parse_tun_form(&params, &name, None, lang) {
        Ok(p) => p,
        Err(e) => return render_create_page_with_error(None, &e, csrf, lang),
    };

    // A submission without a token gets a fresh one.
    let token = match parsed.token {
        Some(t) => t,
        None => match generate_token() {
            Ok(t) => t,
            Err(e) => {
                return render_create_page_with_error(
                    None,
                    &format!("Token generation error: {}", e),
                    csrf,
                    lang,
                );
            }
        },
    };

    {
        // The read runs on the blocking pool (issue #254).
        let key = name.clone();
        let exists = app
            .with_db_or(move |db| {
                pangolin_core::db::get_tun(db, &key)
                    .unwrap_or_default()
                    .is_some()
            })
            .await;
        if exists {
            return render_create_page_with_error(
                None,
                &lang.tf("tunnels.error.already_exists", [("name", name)]),
                csrf,
                lang,
            );
        }
    }

    let tun = Tun {
        name: parsed.name,
        token: Some(token),
        token_hash: None,
        enabled: parsed.enabled,
        online: false,
        registered_at: None,
        last_seen_at: None,
        expires_at: parsed.expires_at,
        last_error: None,
        last_error_kind: None,
        last_error_at: None,
        last_error_transport: None,
    };

    // The write runs on the blocking pool (issue #254).
    let result = app
        .with_db_res(move |db| pangolin_core::db::upsert_tun(db, &tun))
        .await;

    match result {
        Ok(()) => Ok(redirect_response("/tun")),
        Err(e) => render_create_page_with_error(None, &format!("Database error: {e}"), csrf, lang),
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
                &lang.t("tunnels.error.missing_name"),
                "/tun",
                &lang.t("common.back_to_tunnels"),
            ));
        }
    };

    let params = parse_form(body);

    // The read runs on the blocking pool (issue #254).
    let key = name.clone();
    let existing = app
        .with_db_or(move |db| pangolin_core::db::get_tun(db, &key).unwrap_or_default())
        .await;

    let Some(mut tun) = existing else {
        return render_edit_page_with_error(&name, &lang.t("tunnels.error.not_found"), csrf, lang);
    };

    let parsed = match parse_tun_form(&params, &name, Some(&tun), lang) {
        Ok(p) => p,
        Err(e) => return render_edit_page_with_error(&name, &e, csrf, lang),
    };

    if let Some(new_token) = parsed.token {
        tun.token = Some(new_token);
        // The stored digest belongs to the *old* token: `upsert_tun`
        // prefers it over the cleartext one, so it has to be dropped
        // for the rotation to take effect.
        tun.token_hash = None;
    }
    tun.expires_at = parsed.expires_at;
    tun.enabled = parsed.enabled;

    // The write runs on the blocking pool (issue #254).
    let result = app
        .with_db_res(move |db| pangolin_core::db::upsert_tun(db, &tun))
        .await;

    match result {
        Ok(()) => Ok(redirect_response("/tun")),
        Err(e) => render_edit_page_with_error(&name, &format!("Database error: {e}"), csrf, lang),
    }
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
            .with_db_res(move |db| pangolin_core::db::delete_tun(db, &n))
            .await;
    }
    Ok(redirect_response("/tun"))
}

/// HTMX `DELETE /api/tun/{name}` — returns an empty 200 body so HTMX
/// (with `hx-swap="delete"`) can drop the row without a full page reload.
///
/// This is the unified delete endpoint for tun rows; the form-POST
/// `/tun/delete` route above is kept for now as a fallback during the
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
        .with_db_res(move |db| pangolin_core::db::delete_tun(db, &name))
        .await;
    Ok(Response::builder()
        .status(200)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(Full::new(Bytes::new()))
        .unwrap())
}

// ---------------------------------------------------------------------------
// The operator's session actions (issue #291)
// ---------------------------------------------------------------------------

/// `POST /api/tun/{name}/sessions/{id}/activate` — make a session the
/// node's **Active** session.
///
/// The server decides, not the page: the request carries the node and
/// the session, and the registry checks that both exist and that the
/// session is usable. A session that has ended in the meantime is an
/// error, not a panic (issue #291, R15).
///
/// The switch only affects the streams opened **after** it: a stream
/// that is already open keeps the session it was opened on.
pub async fn api_activate_session(
    app: &Arc<App>,
    name: String,
    id: u64,
    csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    match app.tun_sessions.set_active(&name, id) {
        Ok(()) => {
            log::info!(
                "tunnel: the operator made session {id} of the tunnel node '{name}' the active one"
            );
            if let Some(session) = app.tun_sessions.active_session(&name) {
                pangolin_core::log_session_selected(&session);
            }
            Ok(super::views::session_fragment(app, csrf, lang))
        }
        Err(e) => {
            log::warn!(
                "tunnel: the operator could not make session {id} of the tunnel node '{name}' the active one: {e}"
            );
            Ok(session_error(&session_error_message(lang, &e)))
        }
    }
}

/// The operator-facing wording of a refused session action.
///
/// The registry's own wording is technical and English; the operator
/// reads the page in their own language (issue #291, R15).
fn session_error_message(lang: Lang, error: &pangolin_core::SessionError) -> String {
    match error {
        pangolin_core::SessionError::SessionClosing { .. } => {
            lang.t("tunnels.error.session_closing").into_owned()
        }
        pangolin_core::SessionError::SessionNotReady { .. } => {
            lang.t("tunnels.error.session_not_ready").into_owned()
        }
        _ => lang.t("tunnels.error.session_not_found").into_owned(),
    }
}

/// `POST /api/tun/{name}/sessions/{id}/disconnect` — close a session.
///
/// The closer is taken out of the registry **before** it is called:
/// closing a transport waits for the peer, and the registry must not
/// be parked while it waits (issue #291, R7).
///
/// The session's own end runs the removal, so disconnecting the
/// **Active** session goes through the very same failover a natural
/// disconnect does: a Standby takes over (issue #291, R5, R15).
pub async fn api_disconnect_session(
    app: &Arc<App>,
    name: String,
    id: u64,
    csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    // The session has to exist — a session that has ended in the
    // meantime is an error, not a panic. `take_closer` is the check:
    // it hands out the closer and marks the session as closing.
    let Some(closer) = app.tun_sessions.take_closer(id) else {
        // No closer: either the session is gone, or it is closing
        // without one — the handshake has not published it yet, or
        // it was already disconnected. The two are different
        // answers (issue #291, R15).
        return Ok(match app.tun_sessions.is_closing(id) {
            Some(true) => session_error(&lang.t("tunnels.error.session_closing")),
            _ => session_error(&lang.t("tunnels.error.session_not_found")),
        });
    };
    log::info!("tunnel: the operator disconnected session {id} of the tunnel node '{name}'");
    closer();
    Ok(super::views::session_fragment(app, csrf, lang))
}

/// The answer to an action that could not be carried out.
///
/// The operator clicked a button for a session that is gone — the page
/// was open when the session ended. The answer says so, in the
/// operator's language (issue #291, R15).
///
/// The answer is a **200**, not a 4xx: htmx swaps only a successful
/// response, so a 4xx would leave the operator with no feedback at
/// all — the button would simply do nothing. The message is what
/// tells them what happened, and the page's next poll replaces it
/// with the live state.
fn session_error(message: &str) -> Resp {
    let body = format!(
        r#"<div class="px-4 py-3 text-sm text-red-600 dark:text-red-400">{}</div>"#,
        message
    );
    Response::builder()
        .status(200)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    use http_body_util::BodyExt;
    use pangolin_core::CertManager;
    use pangolin_core::config::Config;
    use tempfile::TempDir;

    /// A gateway behind a throwaway database.
    fn make_test_app() -> (TempDir, Arc<App>) {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let app = Arc::new(
            App::new(
                db_path.to_str().expect("utf8"),
                Config::default(),
                CertManager::default(),
            )
            .expect("App::new"),
        );
        (dir, app)
    }

    /// A transport that carries no bytes — the tests only need a
    /// session the gateway can route traffic to.
    struct FakeTransport(pangolin_core::tunnel_session::TransportKind);

    #[async_trait::async_trait]
    impl pangolin_tun::TunnelTransport for FakeTransport {
        async fn open_stream(&self) -> pangolin_tun::Result<pangolin_tun::TunnelStream> {
            Err(pangolin_tun::Error::Invalid(
                "the fake transport opens no stream".into(),
            ))
        }
        async fn accept_stream(&self) -> Option<pangolin_tun::Result<pangolin_tun::TunnelStream>> {
            None
        }
        fn kind(&self) -> pangolin_core::tunnel_session::TransportKind {
            self.0
        }
    }

    /// A session record for `name`.
    fn session(name: &str) -> pangolin_core::TunSession {
        let kind = pangolin_core::tunnel_session::TransportKind::Quic;
        pangolin_core::TunSession::new(
            name,
            kind,
            "203.0.113.7:41234".parse().expect("socket addr"),
            Some(4242),
            Some("office.example.com".to_string()),
        )
        .with_transport(Arc::new(FakeTransport(kind)))
    }

    /// The body of a response.
    async fn body(resp: Resp) -> String {
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("the body")
            .to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// The operator can make a Standby the Active session (issue #291,
    /// R15).
    #[tokio::test]
    async fn the_operator_can_select_the_active_session() {
        let (_dir, app) = make_test_app();
        let first = app
            .register_tun_session(session("office"), Some(Box::new(|| {})))
            .id;
        let second = app
            .register_tun_session(session("office"), Some(Box::new(|| {})))
            .id;

        let resp = api_activate_session(&app, "office".into(), second, "csrf", Lang::En)
            .await
            .expect("the action answers");
        assert_eq!(resp.status(), 200);
        assert_eq!(
            app.tun_sessions.active_session("office").map(|s| s.id),
            Some(second),
            "the selected session carries the traffic"
        );
        assert_ne!(first, second);
    }

    /// A session that has ended in the meantime is an error — not a
    /// panic, and not a change to the Active session (issue #291,
    /// R15).
    #[tokio::test]
    async fn selecting_a_session_that_is_gone_is_an_error() {
        let (_dir, app) = make_test_app();
        let first = app
            .register_tun_session(session("office"), Some(Box::new(|| {})))
            .id;

        let resp = api_activate_session(&app, "office".into(), first + 100, "csrf", Lang::En)
            .await
            .expect("the action answers");
        assert_eq!(resp.status(), 200);
        assert!(body(resp).await.contains("The tunnel session is gone."));
        assert_eq!(
            app.tun_sessions.active_session("office").map(|s| s.id),
            Some(first),
            "the active session is untouched"
        );
    }

    /// A node that has no session at all is an error too.
    #[tokio::test]
    async fn selecting_a_session_of_a_node_that_is_gone_is_an_error() {
        let (_dir, app) = make_test_app();
        let resp = api_activate_session(&app, "ghost".into(), 1, "csrf", Lang::En)
            .await
            .expect("the action answers");
        assert_eq!(resp.status(), 200);
        assert!(body(resp).await.contains("The tunnel session is gone."));
    }

    /// Disconnecting a session closes its transport — and the closer
    /// runs **outside** the registry's lock, so the registry stays
    /// usable while it does (issue #291, R7, R15).
    #[tokio::test]
    async fn the_operator_can_disconnect_a_session() {
        let (_dir, app) = make_test_app();
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = closed.clone();
        let id = app
            .register_tun_session(
                session("office"),
                Some(Box::new(move || {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })),
            )
            .id;

        let resp = api_disconnect_session(&app, "office".into(), id, "csrf", Lang::En)
            .await
            .expect("the action answers");
        assert_eq!(resp.status(), 200);
        assert_eq!(
            closed.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the transport was closed"
        );
        // The session is closing: it must not be picked as the Active
        // one any more.
        assert!(
            app.tun_sessions.active_session("office").is_none(),
            "the closing session is not the active one any more"
        );
    }

    /// A session that is **closing** is not a session that is gone:
    /// the two get two different answers (issue #291, R15).
    #[tokio::test]
    async fn disconnecting_a_session_that_is_closing_says_so() {
        let (_dir, app) = make_test_app();
        let id = app
            .register_tun_session(session("office"), Some(Box::new(|| {})))
            .id;
        // The operator disconnected it already.
        app.tun_sessions
            .take_closer(id)
            .expect("the closer is there")();

        let resp = api_disconnect_session(&app, "office".into(), id, "csrf", Lang::En)
            .await
            .expect("the action answers");
        assert_eq!(resp.status(), 200);
        assert!(
            body(resp).await.contains("The tunnel session is closing."),
            "a closing session is not a gone session"
        );
    }

    /// Disconnecting a session that has ended in the meantime is an
    /// error — not a panic (issue #291, R15).
    #[tokio::test]
    async fn disconnecting_a_session_that_is_gone_is_an_error() {
        let (_dir, app) = make_test_app();
        let resp = api_disconnect_session(&app, "office".into(), 7, "csrf", Lang::En)
            .await
            .expect("the action answers");
        assert_eq!(resp.status(), 200);
        assert!(body(resp).await.contains("The tunnel session is gone."));
    }
}
