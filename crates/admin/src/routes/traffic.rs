//! `/traffic` — in-memory Network / Request stats.
//!
//! Page is server-rendered from [`App::traffic_snapshot`]. HTMX
//! polls `/api/traffic/kpis` (2s) and `/api/traffic/tables` (8s).
//! `POST /traffic/reset` (CSRF) asks the aggregator to zero
//! counters without touching in-flight atomics.

use std::sync::Arc;

use askama::Template;
use bytes::Bytes;
use http::Response;
use http_body_util::Full;

use crate::App;
use crate::i18n::Lang;
use crate::ok_html_with_csrf;
use crate::routes::helpers::{ok_html, redirect};
use crate::templates::{TrafficKpisView, TrafficPageTemplate, TrafficTablesView};

pub async fn render(app: &Arc<App>, csrf: &str, lang: Lang) -> http::Result<Response<Full<Bytes>>> {
    let snap = (*app.traffic_snapshot()).clone();
    let spark_bars = snap.spark_bars();
    let tmpl = TrafficPageTemplate {
        snap,
        spark_bars,
        csrf_token: csrf.to_string(),
        active_nav: "traffic",
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            log::error!("traffic template error: {e}");
            String::new()
        }
    };
    ok_html_with_csrf(html, csrf)
}

pub async fn api_kpis(app: &Arc<App>, lang: Lang) -> http::Result<Response<Full<Bytes>>> {
    let snap = (*app.traffic_snapshot()).clone();
    let spark_bars = snap.spark_bars();
    let html = TrafficKpisView {
        snap,
        spark_bars,
        lang,
    }
    .render()
    .unwrap_or_default();
    ok_html(html)
}

pub async fn api_tables(app: &Arc<App>, lang: Lang) -> http::Result<Response<Full<Bytes>>> {
    let snap = (*app.traffic_snapshot()).clone();
    let html = TrafficTablesView { snap, lang }
        .render()
        .unwrap_or_default();
    ok_html(html)
}

pub async fn handle_reset(app: &Arc<App>) -> http::Result<Response<Full<Bytes>>> {
    app.traffic.request_reset();
    Ok(redirect("/traffic"))
}

#[cfg(test)]
mod tests;
