//! Certs POST / DELETE handlers.

use std::sync::Arc;

use bytes::Bytes;
use http::Response;
use http_body_util::Full;

use crate::{App, redirect_response};

use super::pages::{render_create_page_with_error, render_create_page_with_error_status};
use crate::i18n::Lang;
use crate::routes::helpers::parse_form;

type Resp = Response<Full<Bytes>>;

pub async fn handle_create(
    app: &Arc<App>,
    body: &[u8],
    csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    // The **cluster** mode manages the certificates centrally: the
    // dashboard hands them down and the node installs them. A manual
    // upload would replace a certificate the whole fleet shares with
    // one only this node knows — so it is refused (issue #371, R11).
    let is_cluster = app
        .with_db_or(|db| pangolin_core::db::get_api_config(db).unwrap_or(None))
        .await
        .is_some_and(|row| row.is_cluster);
    if is_cluster {
        // `409`: the node's state refuses the upload — the certificate
        // is managed by the dashboard, not by the operator.
        return render_create_page_with_error_status(
            &lang.t("certs.error.cluster_mode"),
            csrf,
            lang,
            409,
        );
    }

    let params = parse_form(body);
    let domain = params.get("domain").cloned().unwrap_or_default();
    let cert_file = params.get("cert_file").cloned().unwrap_or_default();
    let key_file = params.get("key_file").cloned().unwrap_or_default();
    let expires_at = params.get("expires_at").and_then(|s| {
        if s.is_empty() {
            None
        } else {
            chrono::DateTime::parse_from_str(&format!("{}T00:00:00Z", s), "%Y-%m-%dT%H:%M:%SZ")
                .ok()
                .map(|dt| dt.with_timezone(&chrono::Utc))
        }
    });

    if domain.is_empty() {
        return render_create_page_with_error(&lang.t("certs.error.domain_required"), csrf, lang);
    }
    if cert_file.is_empty() {
        return render_create_page_with_error(
            &lang.t("certs.error.cert_file_required"),
            csrf,
            lang,
        );
    }
    if key_file.is_empty() {
        return render_create_page_with_error(&lang.t("certs.error.key_file_required"), csrf, lang);
    }

    let c = pangolin_core::types::Cert {
        domain,
        cert_file,
        key_file,
        expires_at,
        created_at: chrono::Utc::now(),
        sans: vec![],
        source: "manual".to_string(),
        acme_dns_provider: None,
        acme_account_id: None,
        issued_at: 0,
        // Manual uploads bypass the ACME flow entirely, so the row goes
        // straight to `Issued` with no `started_at` / `last_error`.
        status: pangolin_core::types::CertStatus::Issued,
        started_at: None,
        last_error: None,
        next_retry_at: None,
        error_class: None,
        attempt_count: 0,
        order_url: None,
    };

    // The write runs on the blocking pool, under one connection: the
    // cert row and the link-cache refresh belong to the same write
    // (issue #254). The link cache clone shares its backing table with
    // `app.cert_links`, so the relink publishes into the table the SNI
    // callback reads.
    let cert_links = app.cert_links.clone();
    let result = app
        .with_db_res(move |db| {
            let result = pangolin_core::db::upsert_cert(db, &c);
            // fix/cert_www: a manually-uploaded cert may be the best match
            // for any number of registered domains. Refresh the link cache
            // so the SNI callback picks it up immediately.
            if result.is_ok()
                && let Err(e) = cert_links.relink_for_cert(db, &c.domain)
            {
                log::warn!(
                    "cert_links: relink for {} after manual upload failed: {}",
                    c.domain,
                    e
                );
            }
            result
        })
        .await;

    match result {
        Ok(()) => Ok(redirect_response("/certs")),
        Err(e) => render_create_page_with_error(&format!("Database error: {e}"), csrf, lang),
    }
}

// NOTE: `handle_delete` is the legacy form-POST endpoint. It will be removed
// once all admin UIs migrate to the HTMX `hx-delete` button (see
// `api_handle_delete` below and the `templates/components/_hx_delete_button.html`
// partial). Tracked by issue #48.
pub async fn handle_delete(
    app: &Arc<App>,
    domain: Option<String>,
    _csrf: &str,
    _lang: Lang,
) -> http::Result<Resp> {
    if let Some(d) = domain
        && !d.is_empty()
    {
        let cert_links = app.cert_links.clone();
        let _ = app
            .with_db_res(move |db| {
                let _ = pangolin_core::db::delete_cert(db, &d);
                // fix/cert_www: the cert row is gone — drop any domain link
                // that pointed at it. `relink_for_cert` re-derives from the
                // current certs table, so any surviving cert will replace it.
                if let Err(e) = cert_links.relink_for_cert(db, &d) {
                    log::warn!("cert_links: relink for {} after delete failed: {}", d, e);
                }
                Ok(())
            })
            .await;
        app.reload_indexes().await;
    }
    Ok(redirect_response("/certs"))
}

/// HTMX `DELETE /api/certs/{domain}` — returns an empty 200 body so HTMX
/// (with `hx-swap="delete"`) can drop the row without a full page reload.
///
/// This is the unified delete endpoint for certs; the form-POST
/// `/certs/delete` route above is kept for now as a fallback during the
/// migration window (issue #48).
pub async fn api_handle_delete(
    app: &Arc<App>,
    domain: String,
    _csrf: &str,
    lang: Lang,
) -> http::Result<Resp> {
    if domain.is_empty() {
        return Ok(crate::not_found(lang));
    }
    let cert_links = app.cert_links.clone();
    let _ = app
        .with_db_res(move |db| {
            let _ = pangolin_core::db::delete_cert(db, &domain);
            // fix/cert_www: see handle_delete above.
            if let Err(e) = cert_links.relink_for_cert(db, &domain) {
                log::warn!(
                    "cert_links: relink for {} after delete failed: {}",
                    domain,
                    e
                );
            }
            Ok(())
        })
        .await;
    app.reload_indexes().await;
    Ok(Response::builder()
        .status(200)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(Full::new(Bytes::new()))
        .unwrap())
}

/// `POST /certs/retry` — operator-driven ACME retry (issue #45).
///
/// Looks up the domain row and dispatches through the [`pangolin_core::CertRetrier`]
/// bridge so this handler stays decoupled from `ngx::acme::AcmeState`
/// (admin would otherwise have to depend on ngx + pingora). The
/// retrier itself drives the status row (`Pending`/`Issuing`/…), so
/// this handler just kicks the work off and redirects back.
///
/// We do NOT await the full issuance here — ACME flows can take
/// seconds (DNS-01 propagation, polling for the cert). Instead we
/// spawn the retrier on the host runtime and respond immediately so
/// the operator's browser doesn't hang. The status row is updated
/// asynchronously by the spawned task; the UI converges on the next
/// page load (or the future htmx auto-refresh).
pub async fn handle_retry(
    app: &Arc<App>,
    body: &[u8],
    _csrf: &str,
    _lang: Lang,
) -> http::Result<Resp> {
    let params = parse_form(body);
    let domain = params.get("domain").cloned().unwrap_or_default();
    if domain.is_empty() {
        return Ok(redirect_response("/certs"));
    }

    // Take a clone of the retrier so we can drop the read guard
    // immediately. The spawned task owns the Arc for the duration of
    // the issuance.
    let retrier = app.cert_retrier.read().await.clone();
    match retrier {
        Some(retrier) => {
            let domain_for_task = domain.clone();
            tokio::spawn(async move {
                if let Err(e) = retrier.retry(&domain_for_task).await {
                    log::warn!("cert retry {} failed: {}", domain_for_task, e);
                }
            });
        }
        None => {
            // Process started without an ACME pipeline (e.g. admin-only
            // unit-test harness). Surface this rather than silently
            // succeeding so the operator knows the click did nothing.
            log::warn!(
                "POST /certs/retry but no CertRetrier installed (acme service \
                 not running?); domain={}",
                domain
            );
        }
    }
    Ok(redirect_response("/certs"))
}

#[cfg(test)]
mod tests;
