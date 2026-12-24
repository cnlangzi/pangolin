//! `/logs` page route — admin UI for the live access log viewer.
//!
//! Issue #73. The page itself is a static HTML shell that opens
//! an `EventSource` to `/api/logs/stream`; the page handler does
//! not need to talk to the broadcast channel itself. The route
//! returns the same skeleton as the other list pages (sites,
//! domains, certs) so the existing `base.html` layout applies.
//!
//! CSRF / auth: inherited from the parent `admin::handle()` — the
//! page is only reachable by an authenticated admin, and the
//! EventSource sends the session cookie on its own GET so no
//! additional CSRF is required (browsers can't send a custom
//! `X-CSRF-Token` header from `EventSource` anyway).
//!
//! Asset / CSRF substitution is applied here via the shared
//! `ok_html_with_csrf` helper, mirroring every other page route.
//! Each route handler is responsible for this substitution (the
//! parent `admin::handle()` does not post-process responses), so
//! skipping it here would leave `__JS_HASH__` / `__CSS_HASH__` /
//! `__CSRF__` placeholders in the rendered HTML
//! and the browser would 404 on `/assets/app.js?v=__JS_HASH__`
//! (observed symptom: the page renders but JS never loads and the
//! SSE status pill stays on "disconnected").
//!
//! ## `/logs/bots` (searchenginebots stage-2)
//!
//! [`render_bots`] renders the bot-only view. Unlike the generic
//! `/logs` page, this one server-renders the top-N summary so the
//! dashboard shows useful state on first paint; the SSE feed below
//! appends live entries in real time.
//!
//! ## `/logs/bots/history` (searchenginebots stage-3)
//!
//! [`render_bots_history`] serves the historical JSONL query view.
//! It reads the per-day `bot-YYYY-MM-DD.jsonl` file under
//! `log.bot.dir` (default `./logs/bots`), applies the filter form
//! (`date`, `bot_name`, `host`, `path`, `status`, `method`,
//! `client_ip`), paginates, and renders a full page. Filter
//! changes, date clicks, and pagination are ordinary GETs, so
//! the date sidebar is redrawn with the request.
//!
//! [`render_bots_stats`] is the separate rollup at
//! `/logs/bots/stats`. A leftover `?view=stats` on the history
//! URL redirects there.

use std::sync::Arc;

use askama::Template;
use bytes::Bytes;
use http::Response;
use http_body_util::Full;

use crate::App;
use crate::i18n::Lang;
use crate::ok_html_with_csrf;
use crate::templates::logs::referer_subnav;
use crate::templates::logs::subnav;
use crate::templates::logs::{
    AccessHistoryDateLink, AccessHistoryFilter, AccessHistoryStatsPage, AccessHistorySummary,
    AccessStatsHostRow, AccessStatsPathRow, BotHistoryDateLink, BotHistoryStatsPage,
    RefererHistoryDateLink, RefererHistoryFilter, RefererHistoryStatsPage, RefererHistorySummary,
    RefererStatsHostRow, RefererStatsPathRow, SiteOption,
};
use crate::templates::{
    AccessLogsHistoryTemplate, AccessLogsStatsTemplate, BotLogsHistoryTemplate,
    BotLogsStatsTemplate, BotLogsSummaryView, BotLogsTemplate, LogsTemplate,
    RefererLogsHistoryTemplate, RefererLogsStatsTemplate, RefererLogsSummaryView,
    RefererLogsTemplate, TunLogsTemplate,
};
use pangolin_core::bot_log::list_dates;

/// How many top bot rows to render server-side. Picked to match
/// the typical viewport — fewer rows make the card feel sparse,
/// more rows make the page longer than the live tail below it.
const BOT_TOP_N: usize = 10;

/// Build the `/logs` HTML page.
///
/// The live entries are streamed in by the browser over
/// `/api/logs/stream` once the page loads — the page itself carries
/// no log rows. It does carry the JSONL writer's health (issue
/// #385): the panel is the only place that can tell "no traffic
/// today" apart from "the writer is dead".
pub async fn render(app: &Arc<App>, csrf: &str, lang: Lang) -> http::Result<Response<Full<Bytes>>> {
    // The writer's health is read from the supervisor's state — the
    // panel has to be able to say "the JSONL writer is dead", which
    // nothing else on the page can (issue #385).
    let writer = app.access_writer_health();

    let tmpl = LogsTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs",
        active_subnav: subnav::LIVE,
        lang,
        writer,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            // We can't return a rich error from this `http::Result`
            // (the variant only carries builder errors); the
            // cleanest fallback is to log the failure server-side
            // and serve an empty 200 — the same body as if the
            // template had rendered successfully with no rows. The
            // dev / operator sees the real error in the proxy log;
            // the user sees a working "waiting for events…" page.
            log::error!("logs template error: {e}");
            String::new()
        }
    };

    ok_html_with_csrf(html, csrf)
}

/// Build the `/logs/tun` HTML page (issue #293).
///
/// The tun log's live view: the requests that went through a tun, the
/// tunnel-layer failures with their machine-readable classification,
/// and the tunnel nodes coming and going.
///
/// The page has no server-side state — the rows are pushed by the
/// browser's `EventSource('/api/logs/tun/stream')` connection — so
/// the template only needs the standard `csrf_token` +
/// `active_nav` slots.
pub async fn render_tun(
    app: &Arc<App>,
    csrf: &str,
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    // `app` is unused on the page itself: the live rows come from the
    // SSE stream, not from a server-side snapshot. It is threaded
    // through for symmetry with the other page handlers.
    let _ = app;

    let tmpl = TunLogsTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs-tun",
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            // Same fallback as `render`: log server-side, serve an
            // empty 200 — the browser's EventSource fills the table.
            log::error!("tun logs template error: {e}");
            String::new()
        }
    };

    ok_html_with_csrf(html, csrf)
}

/// Build the `/logs/bots` HTML page (searchenginebots stage-2).
///
/// Server-renders the top-N summary card so the dashboard shows
/// useful state on first paint (before the SSE client-side tail
/// delivers recent entries). The page itself is otherwise a
/// static shell — the live tail table at the bottom is populated
/// by the browser's `EventSource('/api/logs/bots/stream')`
/// connection.
pub async fn render_bots(
    app: &Arc<App>,
    csrf: &str,
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    // The same rows the polled fragment renders — one helper, so the
    // page and the fragment cannot disagree (see [`bots_summary`]).
    let (top_rows, summary) = bots_summary(app);

    // The verification panel reads in-memory state only — no DNS or
    // HTTP request happens on the page path. A bot whose IP list was
    // never downloaded fails closed, so its traffic never reaches
    // this page; the panel is what makes that visible.
    let health = pangolin_core::bot::verification_health(app.bot_verifier.as_deref());

    // The writer's health is read from the supervisor's state — the
    // panel has to be able to say "the JSONL writer is dead", which
    // nothing else on the page can (issue #219).
    let writer = app.bot_writer_health();

    let tmpl = BotLogsTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs-bots",
        active_subnav: subnav::LIVE,
        summary,
        top_rows,
        health,
        writer,
        stats_cap: pangolin_core::bot_stats::MAX_UNIQUE_PAIRS,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            // Same fallback as `render`: log server-side, render
            // an empty 200. The browser will retry on next reload.
            log::error!("bot logs template error: {e}");
            String::new()
        }
    };

    ok_html_with_csrf(html, csrf)
}

/// The rows and the counters behind the `/logs/bots` summary region.
///
/// The page and the polled fragment both render this, so they cannot
/// show two different truths: the row set, the row order and the
/// counters come from one call.
///
/// One pass over the pair table: the top-N rows and the summary that
/// describes the whole table come out of the same walk, so the read
/// lock is taken once and no row beyond the N that is rendered is
/// ever materialised.
fn bots_summary(
    app: &App,
) -> (
    Vec<pangolin_core::bot_stats::BotStatsRow>,
    pangolin_core::bot_stats::BotStatsSummary,
) {
    app.bot_stats_top_n(BOT_TOP_N)
}

// ── `/api/logs/bots/summary` (issue #225) ────────────────────────────────
//
// The polled fragment of the `/logs/bots` summary region.
//
// See docs/design/bot-log.md — "The summary region refreshes itself".

/// The response header the fragment marks itself with.
///
/// The page's `htmx:beforeSwap` guard skips the swap when the header
/// is missing. Without the guard an expired session would be worse
/// than a stale counter: the admin redirects an unauthenticated
/// request to `/login`, the browser's XHR follows that redirect, and
/// htmx would swap the *login page* into the counters region.
const FRAGMENT_MARKER_HEADER: &str = "X-Pangolin-Fragment";

/// The value of [`FRAGMENT_MARKER_HEADER`] for the bots fragment.
const BOTS_FRAGMENT_MARKER_VALUE: &str = "bots-summary";

/// The value of [`FRAGMENT_MARKER_HEADER`] for the referers fragment.
const REFERRERS_FRAGMENT_MARKER_VALUE: &str = "referers-summary";

/// Serve the `/logs/bots` summary region as a standalone HTML
/// fragment.
///
/// The rows and the counters are the ones the page renders — same
/// helper, same snapshot — so the swapped-in markup is the same
/// markup the page painted.
pub async fn api_bots_summary(app: &Arc<App>, lang: Lang) -> http::Result<Response<Full<Bytes>>> {
    let (top_rows, summary) = bots_summary(app);

    let tmpl = BotLogsSummaryView {
        summary,
        top_rows,
        stats_cap: pangolin_core::bot_stats::MAX_UNIQUE_PAIRS,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            // A failed render answers 5xx, not an empty 200: htmx
            // swaps a 200 body unconditionally, so an empty one would
            // blank the region the operator is reading. htmx leaves
            // the DOM alone on a 5xx, so the last good markup
            // survives until the next poll.
            log::error!("bot logs summary fragment error: {e}");
            return crate::routes::helpers::internal_error_html(
                "The bot log summary could not be rendered.",
            );
        }
    };

    let mut resp = crate::routes::helpers::ok_html_no_store(html)?;
    resp.headers_mut().insert(
        FRAGMENT_MARKER_HEADER,
        http::HeaderValue::from_static(BOTS_FRAGMENT_MARKER_VALUE),
    );
    Ok(resp)
}

// ── `/logs/bots/history` (stage-3) ───────────────────────────────────────
//
// Read-only query view over the on-disk `bot-YYYY-MM-DD.jsonl`
// files. History is the row list. Stats is its own page. Every
// control reloads the document so the sidebar highlight matches
// the date in the URL.

/// Default page size for the history table. Picked to match the
/// common viewport (operators scan ~25 rows without scrolling) and
/// keep the JSONL read under ~5 ms for a 10 k-entry file.
const BOT_HISTORY_PAGE_SIZE: usize = 50;

/// Maximum `page` value the route accepts. Pure defensive clamp
/// to keep the `(page - 1) * page_size` math in
/// `query_history` from overflowing on a 32-bit platform (and to
/// keep the pagination UI honest).
const BOT_HISTORY_MAX_PAGE: usize = 10_000;

/// URL rows kept on the stats panel, after sorting by hits.
/// The underlying counts still cover every retained path.
const BOT_STATS_URL_LIMIT: usize = 200;

/// Parse a `application/x-www-form-urlencoded` blob (body or
/// query string — `serve.rs` concatenates them) into a typed
/// filter + page state. History and stats share the parser so
/// the field names can't drift.
///
/// All filters are optional. Missing / unparseable values
/// silently fall back to "no filter" — an operator typo in the
/// host field should show "no results", not a 400.
///
/// `exact=1` is a private channel between the stats page and
/// [`pangolin_core::bot_log::query_history`] — the stats rows
/// are exact host+path groups, so substring matching would
/// list `/xyz` under `/x` and inflate the row count past what
/// the operator clicked. The History form does **not** set
/// `exact`; the only source of `exact=1` in user-facing URLs
/// is `detail_entries_url`.
fn parse_history_params(merged_params: &[u8]) -> HistoryParams {
    let mut p = HistoryParams::default();
    for pair in std::str::from_utf8(merged_params).unwrap_or("").split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        // urlencoding decode — same behaviour as the form helper.
        let val = match urlencoding::decode(v) {
            Ok(c) => c.into_owned(),
            Err(_) => continue,
        };
        match k {
            "date" => p.filter.date = val,
            "bot" => p.filter.bot_name = val,
            "host" => p.filter.host = val,
            "path" => p.filter.path = val,
            "status" => {
                if let Ok(s) = val.parse::<u16>() {
                    p.status = Some(s);
                } else if !val.is_empty() {
                    // Echo unparseable strings back so the input
                    // doesn't blank out on submit, but don't
                    // apply the filter.
                    p.filter.status = val;
                }
            }
            "method" => p.filter.method = val,
            "client_ip" => p.filter.client_ip = val,
            "page" => {
                if let Ok(n) = val.parse::<usize>() {
                    p.page = n;
                }
            }
            "exact" => {
                // Accept `1` / `true` only — any other value
                // (typos, an operator's URL-hacking) keeps the
                // safe substring-match behaviour so a bad link
                // doesn't silently lose rows.
                p.exact = matches!(val.as_str(), "1" | "true");
            }
            _ => {}
        }
    }
    p
}

/// Internal state assembled by [`parse_history_params`]. Kept
/// separate from the template struct so the wire-level form
/// parsing isn't tied to the askama-render-time view.
#[derive(Default)]
struct HistoryParams {
    /// Echo values for the form inputs.
    filter: crate::templates::logs::BotHistoryFilter,
    /// Parsed status code (only set when the input was a valid
    /// `u16`).
    status: Option<u16>,
    /// `exact=1` switches `host` and `path` from substring to
    /// equality matching. Only [`detail_entries_url`] sets this;
    /// the History form leaves it off so free-text search keeps
    /// its substring semantics.
    exact: bool,
    /// 1-based page number, defaulted to 1 by `parse_history_params`.
    page: usize,
}

/// Build the `/logs/bots/history` HTML page (stage-3).
///
/// Renders the full layout (sub-nav, date sidebar, filter form,
/// result region). `?view=stats` is the old in-page mode; it
/// redirects to [`render_bots_stats`] so a saved link still lands
/// on the rollup.
///
/// The redirect normalises `bot` to lowercase: the bot registry
/// in `bot_log::query_history_stats` is keyed on lowercase ids
/// (e.g. `"googlebot"`, not `"Googlebot"`), and a saved link
/// with `bot=Googlebot` would otherwise land on an empty stats
/// page even when traffic exists. Old History links keep the
/// raw value for the substring filter, so the case fix is
/// scoped to the redirect path.
pub async fn render_bots_history(
    app: &Arc<App>,
    csrf: &str,
    merged_params: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    if is_stats_view(merged_params) {
        let p = parse_history_params(merged_params);
        let bot = p.filter.bot_name.to_ascii_lowercase();
        return Ok(crate::routes::helpers::redirect(&stats_page_url(
            &p.filter.date,
            &p.filter.host,
            &bot,
            &p.filter.path,
        )));
    }
    let dir = app.config.log.bot.dir.clone();
    let page = build_history_page(dir.as_path(), merged_params).await;

    let tmpl = BotLogsHistoryTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs-bots",
        active_subnav: subnav::HISTORY,
        date_links: page.date_links,
        filter: page.filter,
        summary: page.summary,
        entries: page.entries,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            log::error!("bot history template error: {e}");
            String::new()
        }
    };

    ok_html_with_csrf(html, csrf)
}

/// Shared query logic for [`render_bots_history`]. Reads the day's JSONL, applies the
/// filters, paginates, and packages the result into a
/// `(filter, summary, entries)` triple ready for
/// [`BotLogsHistoryTemplate`].
///
/// ## `spawn_blocking`
///
/// `query_history` does synchronous `std::fs::read_to_string` +
/// `serde_json::from_str` per line. For a busy day's file
/// (~10 k entries → ~5 MB) this takes ~30–80 ms on cold cache;
/// the JSONL read alone stalls the tokio worker thread for that
/// duration. We hop to `spawn_blocking` so the runtime stays
/// responsive. (See `App::recent_access_log` for the existing
/// pattern — the SSE handlers run the same fan-out on the hot
/// path without `spawn_blocking` because the in-memory ring
/// buffer is bounded; here we hit disk.)
async fn build_history_page(dir: &std::path::Path, merged_params: &[u8]) -> HistoryPageView {
    let p = parse_history_params(merged_params);

    // Date fallback: if no `date` was supplied (or it's malformed),
    // pick the most recent file's date, or today if there are no
    // files yet. The "today if no files" keeps the empty-state
    // honest — the user sees "no data for 2026-09-20" rather than
    // a confusing 1970-01-01.
    let available = list_dates(dir).unwrap_or_default();
    let date = if let Ok(d) = chrono::NaiveDate::parse_from_str(&p.filter.date, "%Y-%m-%d") {
        d
    } else if let Some(&first) = available.first() {
        first
    } else {
        chrono::Utc::now().date_naive()
    };

    // Sync filter back to the form: the parsed date may differ from
    // the raw input (e.g. user submitted empty → we picked today).
    // This is what the template re-populates the `<input value=...>`
    // with, so the user sees the resolved value, not their typo.
    let mut filter = p.filter;
    filter.date = date.to_string();

    // Page clamp: defensive upper bound to keep the
    // `(page - 1) * page_size` math in `query_history` from
    // overflowing on a 32-bit platform. The displayed page is
    // re-clamped below to `[1, total_pages]` so a typo in the
    // URL doesn't strand the operator on page 999999 of 3.
    let page_unsafe = p.page.clamp(1, BOT_HISTORY_MAX_PAGE);
    // Page size is currently a constant — left as a `const` here
    // rather than a per-request field so a future operator knob
    // is a one-line change (replace this with `q.page_size` once
    // we expose it via config / URL).
    let page_size = BOT_HISTORY_PAGE_SIZE;

    let query = pangolin_core::bot_log::BotHistoryQuery {
        date,
        bot_name: (!filter.bot_name.is_empty()).then(|| filter.bot_name.clone()),
        host: (!filter.host.is_empty()).then(|| filter.host.clone()),
        path: (!filter.path.is_empty()).then(|| filter.path.clone()),
        exact: p.exact,
        status: p.status,
        method: (!filter.method.is_empty()).then(|| filter.method.clone()),
        client_ip: (!filter.client_ip.is_empty()).then(|| filter.client_ip.clone()),
        page: page_unsafe,
        page_size,
    };

    let dir_owned = dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        pangolin_core::bot_log::query_history(&dir_owned, &query)
    })
    .await;

    // Track query errors separately from "no matches" so the UI
    // can surface them via a red banner instead of an empty table.
    // `query_history` itself collapses `NotFound` to an empty
    // page (per-file `Ok(..)`, `entries: vec![]`), so a missing
    // file is NOT an error from the operator's perspective.
    let (entries, total_after_filter, file_bytes, error) = match result {
        Ok(Ok(page)) => (page.entries, page.total_after_filter, page.file_bytes, None),
        Ok(Err(e)) => {
            log::warn!("bot_history: query failed: {e}");
            (Vec::new(), 0, 0, Some(format!("Failed to read JSONL: {e}")))
        }
        Err(e) => {
            // spawn_blocking join error — the task panicked.
            log::warn!("bot_history: blocking task panicked: {e}");
            (
                Vec::new(),
                0,
                0,
                Some("Internal error while reading JSONL (see server log).".into()),
            )
        }
    };

    let total_pages = total_after_filter
        .div_ceil(page_size)
        .max(if total_after_filter == 0 { 0 } else { 1 });

    // Display-clamp `page` to `[1, total_pages]` so the operator
    // never sees "Page 999999 of 3". The query above may have
    // fetched an empty page past the end; the summary surfaces
    // the snapped value so prev/next URLs use a sensible page.
    let page = if total_pages == 0 {
        1
    } else {
        page_unsafe.min(total_pages)
    };

    // Pre-compute prev / next URLs so the template doesn't need
    // to construct query strings (askama method calls can't take
    // additional arguments). `None` ⇒ don't render that button.
    //
    // Full-page URLs. A click reloads the document, including the
    // date sidebar, with every current filter preserved.
    let prev_url = if page > 1 && total_pages > 1 {
        Some(build_history_url(&filter, page - 1, p.status, p.exact))
    } else {
        None
    };
    let next_url = if page < total_pages {
        Some(build_history_url(&filter, page + 1, p.status, p.exact))
    } else {
        None
    };
    let summary = crate::templates::logs::BotHistorySummary {
        total_after_filter,
        page,
        page_size,
        total_pages,
        file_bytes,
        prev_url,
        next_url,
        error,
    };

    let date_links = detail_date_links(&available, &filter, p.status, p.exact);

    HistoryPageView {
        filter,
        summary,
        entries,
        date_links,
    }
}

/// `view=stats` is the previous in-page mode. The history handler
/// redirects it to `/logs/bots/stats`.
fn is_stats_view(merged_params: &[u8]) -> bool {
    for pair in std::str::from_utf8(merged_params).unwrap_or("").split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k != "view" {
            continue;
        }
        let Ok(val) = urlencoding::decode(v) else {
            continue;
        };
        return val == "stats";
    }
    false
}

/// Build the `/logs/bots/stats` HTML page.
///
/// Own sub-nav slot and own URLs. The date sidebar keeps the
/// selected host and bot; a URL row links into History for the
/// raw lines.
pub async fn render_bots_stats(
    app: &Arc<App>,
    csrf: &str,
    merged_params: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let dir = app.config.log.bot.dir.clone();
    let page = build_stats_page(dir.as_path(), merged_params, lang).await;

    let tmpl = BotLogsStatsTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs-bots",
        active_subnav: subnav::STATS,
        date_links: page.date_links,
        filter: page.filter,
        stats: page.stats,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            log::error!("bot stats template error: {e}");
            String::new()
        }
    };
    ok_html_with_csrf(html, csrf)
}

struct StatsPageView {
    filter: crate::templates::logs::BotHistoryFilter,
    stats: BotHistoryStatsPage,
    date_links: Vec<BotHistoryDateLink>,
}

/// Read one UTC file and break it into bots and paths. The date
/// sidebar already picked the file, so other files are not scanned.
/// Disk work runs on `spawn_blocking`, same reason as
/// [`build_history_page`].
async fn build_stats_page(
    dir: &std::path::Path,
    merged_params: &[u8],
    lang: Lang,
) -> StatsPageView {
    let p = parse_history_params(merged_params);
    let available = list_dates(dir).unwrap_or_default();
    let date = if let Ok(d) = chrono::NaiveDate::parse_from_str(&p.filter.date, "%Y-%m-%d") {
        d
    } else if let Some(&first) = available.first() {
        first
    } else {
        chrono::Utc::now().date_naive()
    };

    let mut filter = p.filter;
    filter.date = date.to_string();
    let from = parse_stats_from(merged_params);
    let date_links = stats_date_links(&available, &filter, &from);

    let query = pangolin_core::bot_log::BotHistoryStatsQuery {
        date,
        host: (!filter.host.is_empty()).then(|| filter.host.clone()),
        bot_name: (!filter.bot_name.is_empty()).then(|| filter.bot_name.clone()),
        path: (!filter.path.is_empty()).then(|| filter.path.clone()),
        url_limit: BOT_STATS_URL_LIMIT,
    };

    let dir_owned = dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        pangolin_core::bot_log::query_history_stats(&dir_owned, &query)
    })
    .await;

    let (raw, error) = match result {
        Ok(Ok(stats)) => (stats, None),
        Ok(Err(e)) => {
            log::warn!("bot_history stats: query failed: {e}");
            (
                empty_bot_history_stats(),
                Some(format!("Failed to read JSONL: {e}")),
            )
        }
        Err(e) => {
            log::warn!("bot_history stats: blocking task panicked: {e}");
            (
                empty_bot_history_stats(),
                Some("Internal error while reading JSONL (see server log).".into()),
            )
        }
    };

    let mut stats = present_stats(&filter, raw, &from, lang);
    stats.error = error;
    StatsPageView {
        filter,
        stats,
        date_links,
    }
}

fn empty_bot_history_stats() -> pangolin_core::bot_log::BotHistoryStats {
    pangolin_core::bot_log::BotHistoryStats {
        hosts: Vec::new(),
        bots: Vec::new(),
        urls: Vec::new(),
        url_total: 0,
        urls_capped: false,
        paths_404: 0,
        paths_301: 0,
        paths_5xx: 0,
        file_bytes: 0,
    }
}

fn present_stats(
    filter: &crate::templates::logs::BotHistoryFilter,
    raw: pangolin_core::bot_log::BotHistoryStats,
    from: &str,
    lang: Lang,
) -> BotHistoryStatsPage {
    use crate::templates::logs::{BotStatsBotRow, BotStatsFocus, BotStatsHostRow, BotStatsUrlRow};

    let hosts = raw
        .hosts
        .iter()
        .map(|h| BotStatsHostRow {
            host: h.host.clone(),
            hits: h.hits,
            distinct_bots: h.distinct_bots,
            // A new host opens the two summary tables, not the previous drill.
            page_url: stats_page_url(&filter.date, &h.host, "", ""),
        })
        .collect();
    let bots = raw
        .bots
        .iter()
        .map(|b| BotStatsBotRow {
            bot_name: b.bot_name.clone(),
            bot_vendor: b.bot_vendor.clone(),
            hits: b.hits,
            unique_urls: b.unique_urls,
            last_status: b.last_status,
            last_seen: b.last_seen_local(),
            selected: b.bot_name == filter.bot_name,
            // A bot opens its path list. From a path drill, Back returns here.
            page_url: with_stats_from(
                stats_page_url(&filter.date, &filter.host, &b.bot_name, ""),
                if filter.path.is_empty() {
                    ""
                } else {
                    &filter.path
                },
            ),
            entries_url: detail_entries_url(&filter.date, &filter.host, &b.bot_name, &filter.path),
        })
        .collect();
    let summary = !filter.host.is_empty() && filter.bot_name.is_empty() && filter.path.is_empty();
    let mut attention = Vec::new();
    let mut urls = Vec::new();
    for u in &raw.urls {
        let entries_bot = if filter.bot_name.is_empty() {
            u.bot_name.as_str()
        } else {
            filter.bot_name.as_str()
        };
        let row_attention = u.last_status != 200 || is_stats_crawl_path(&u.path);
        let row = BotStatsUrlRow {
            host: u.host.clone(),
            bot_name: u.bot_name.clone(),
            bots_label: u.bots_label.clone(),
            path: u.path.clone(),
            hits: u.hits,
            last_status: u.last_status,
            attention: row_attention,
            // A path opens the bots that hit it. From a bot drill, Back returns here.
            page_url: with_stats_from(
                stats_page_url(&filter.date, &u.host, "", &u.path),
                if filter.bot_name.is_empty() {
                    ""
                } else {
                    &filter.bot_name
                },
            ),
            entries_url: detail_entries_url(&filter.date, &u.host, entries_bot, &u.path),
        };
        if summary && row_attention {
            attention.push(row);
        } else {
            urls.push(row);
        }
    }
    let attention_count = attention.len();
    let focus_bot = raw
        .bots
        .iter()
        .find(|b| b.bot_name.eq_ignore_ascii_case("googlebot"))
        .or_else(|| raw.bots.first());
    let focus = focus_bot.map_or_else(BotStatsFocus::default, |b| BotStatsFocus {
        bot_name: b.bot_name.clone(),
        hits: b.hits,
        unique_urls: b.unique_urls,
        last_status: b.last_status,
    });
    let (back_url, back_label) = stats_back_target(filter, from, lang);
    BotHistoryStatsPage {
        hosts,
        bots,
        urls,
        attention,
        url_total: raw.url_total,
        healthy_total: raw.url_total.saturating_sub(attention_count),
        paths_404: raw.paths_404,
        paths_301: raw.paths_301,
        paths_5xx: raw.paths_5xx,
        focus,
        robots: seo_file_row(&raw.urls, filter, "/robots.txt"),
        sitemap: seo_file_row(&raw.urls, filter, "/sitemap.xml"),
        urls_capped: raw.urls_capped,
        file_bytes: raw.file_bytes,
        clear_host_page_url: stats_page_url(&filter.date, "", "", ""),
        summary_page_url: stats_page_url(&filter.date, &filter.host, "", ""),
        back_url,
        back_label,
        error: None,
    }
}

/// One step up from the current drill. `from` is the bot or path
/// the operator opened this page from.
fn stats_back_target(
    filter: &crate::templates::logs::BotHistoryFilter,
    from: &str,
    lang: Lang,
) -> (String, String) {
    if !filter.path.is_empty() && !from.is_empty() {
        (
            stats_page_url(&filter.date, &filter.host, from, ""),
            lang.tf("bots.back_to", [("from", from)]),
        )
    } else if !filter.bot_name.is_empty() && !from.is_empty() {
        (
            stats_page_url(&filter.date, &filter.host, "", from),
            lang.tf("bots.back_to", [("from", from)]),
        )
    } else if !filter.host.is_empty() {
        (
            stats_page_url(&filter.date, &filter.host, "", ""),
            lang.tf("bots.back_to", [("from", filter.host.as_str())]),
        )
    } else {
        (
            stats_page_url(&filter.date, "", "", ""),
            lang.t("bots.back").into_owned(),
        )
    }
}

fn is_stats_crawl_path(path: &str) -> bool {
    // Same predicate as [`pangolin_core::bot_log::is_seo_crawl_path`].
    // Re-exported here so the template only depends on what the
    // route module already pulls in.
    pangolin_core::bot_log::is_seo_crawl_path(path)
}

fn seo_file_row(
    urls: &[pangolin_core::bot_log::BotDayUrlRow],
    filter: &crate::templates::logs::BotHistoryFilter,
    path: &str,
) -> crate::templates::logs::BotStatsSeoFile {
    match urls.iter().find(|u| u.path == path) {
        Some(row) => crate::templates::logs::BotStatsSeoFile {
            path: path.to_string(),
            seen: true,
            last_status: row.last_status,
            page_url: stats_page_url(&filter.date, &row.host, "", path),
        },
        None => crate::templates::logs::BotStatsSeoFile {
            path: path.to_string(),
            seen: false,
            last_status: 0,
            page_url: String::new(),
        },
    }
}

fn stats_query(date: &str, host: &str, bot: &str, path: &str) -> String {
    let mut parts = Vec::with_capacity(4);
    if !date.is_empty() {
        parts.push(format!("date={}", urlencoding::encode(date)));
    }
    if !host.is_empty() {
        parts.push(format!("host={}", urlencoding::encode(host)));
    }
    if !bot.is_empty() {
        parts.push(format!("bot={}", urlencoding::encode(bot)));
    }
    if !path.is_empty() {
        parts.push(format!("path={}", urlencoding::encode(path)));
    }
    parts.join("&")
}

fn stats_page_url(date: &str, host: &str, bot: &str, path: &str) -> String {
    let query = stats_query(date, host, bot, path);
    if query.is_empty() {
        "/logs/bots/stats".to_string()
    } else {
        format!("/logs/bots/stats?{query}")
    }
}

/// Sidebar links for the detail view. Each href keeps the current
/// filters and lands on page 1 of that file.
fn detail_date_links(
    dates: &[chrono::NaiveDate],
    filter: &crate::templates::logs::BotHistoryFilter,
    status: Option<u16>,
    exact: bool,
) -> Vec<BotHistoryDateLink> {
    dates
        .iter()
        .copied()
        .map(|date| {
            let mut day = filter.clone();
            day.date = date.to_string();
            BotHistoryDateLink {
                active: day.date == filter.date,
                href: build_history_url(&day, 1, status, exact),
                date,
            }
        })
        .collect()
}

/// Sidebar links for the stats view. Host, the open drill, and the
/// step Back returns to stay on the URL so changing day keeps the cut.
fn stats_date_links(
    dates: &[chrono::NaiveDate],
    filter: &crate::templates::logs::BotHistoryFilter,
    from: &str,
) -> Vec<BotHistoryDateLink> {
    dates
        .iter()
        .copied()
        .map(|date| {
            let label = date.to_string();
            BotHistoryDateLink {
                active: label == filter.date,
                href: with_stats_from(
                    stats_page_url(&label, &filter.host, &filter.bot_name, &filter.path),
                    from,
                ),
                date,
            }
        })
        .collect()
}

/// `from` records the bot or path this drill was opened from, so
/// Back returns there instead of skipping to the host summary.
fn with_stats_from(url: String, from: &str) -> String {
    if from.is_empty() {
        return url;
    }
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}from={}", urlencoding::encode(from))
}

fn parse_stats_from(params: &[u8]) -> String {
    for pair in std::str::from_utf8(params).unwrap_or("").split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k != "from" {
            continue;
        }
        if let Ok(val) = urlencoding::decode(v) {
            return val.into_owned();
        }
    }
    String::new()
}

/// History URL for one stats URL row. Host is the full host from
/// the file.
///
/// `exact=1` is appended unconditionally: the stats rows are
/// exact `(host, path)` groups, and substring matching would
/// also list `/xyz` under `/x` and `data.com` under `a.com`,
/// inflating the row count past what the operator just
/// clicked. The History form keeps substring matching because
/// `parse_history_params` only sets `exact` when the URL
/// carries `exact=1`; nothing else in the route or template
/// emits it.
fn detail_entries_url(date: &str, host: &str, bot: &str, path: &str) -> String {
    format!(
        "/logs/bots/history?date={}&host={}&bot={}&path={}&exact=1",
        urlencoding::encode(date),
        urlencoding::encode(host),
        urlencoding::encode(bot),
        urlencoding::encode(path),
    )
}

/// Build the `?<filter>&page=<n>` query the history page uses
/// for its own links. The page reloads on every navigation, so
/// there is no separate fragment URL to keep in sync.
///
/// URL-encoding is per-field — `urlencoding::encode` covers the
/// common case (spaces, `&`, `=`, slashes in host values, etc.).
/// The status filter (already validated to `u16` by
/// `parse_history_params`) is passed in separately so we don't
/// re-parse the form input. `exact` is threaded through for the
/// same reason — `exact=1` is a request-scoped channel that has
/// to survive the Prev/Next click.
fn build_history_url_query(
    filter: &crate::templates::logs::BotHistoryFilter,
    page: usize,
    status: Option<u16>,
    exact: bool,
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(9);
    parts.push(format!("date={}", urlencoding::encode(&filter.date)));
    if !filter.bot_name.is_empty() {
        parts.push(format!("bot={}", urlencoding::encode(&filter.bot_name)));
    }
    if !filter.host.is_empty() {
        parts.push(format!("host={}", urlencoding::encode(&filter.host)));
    }
    if !filter.path.is_empty() {
        parts.push(format!("path={}", urlencoding::encode(&filter.path)));
    }
    if exact {
        parts.push("exact=1".to_string());
    }
    if let Some(s) = status {
        parts.push(format!("status={s}"));
    }
    if !filter.method.is_empty() {
        parts.push(format!("method={}", urlencoding::encode(&filter.method)));
    }
    if !filter.client_ip.is_empty() {
        parts.push(format!(
            "client_ip={}",
            urlencoding::encode(&filter.client_ip)
        ));
    }
    parts.push(format!("page={page}"));
    parts.join("&")
}

/// Build a `/logs/bots/history?<query>` URL with all filter
/// values preserved plus the supplied `page`. Used for the
/// Prev/Next links, which reload the page.
fn build_history_url(
    filter: &crate::templates::logs::BotHistoryFilter,
    page: usize,
    status: Option<u16>,
    exact: bool,
) -> String {
    format!(
        "/logs/bots/history?{}",
        build_history_url_query(filter, page, status, exact)
    )
}

/// Internal result of [`build_history_page`] — just a rename of
/// the three template fields so we can `?`-propagate them through
/// the async fn without naming each individually.
struct HistoryPageView {
    filter: crate::templates::logs::BotHistoryFilter,
    summary: crate::templates::logs::BotHistorySummary,
    entries: Vec<pangolin_core::bot_log::BotLogEntry>,
    date_links: Vec<BotHistoryDateLink>,
}

// ── `/logs/referers` (inbound external referrals) ─────────────────
//
// Third side-channel, modelled on the bot log: a live view, a
// per-day row browser and a per-day statistics rollup.
//
// The site selector is the scoping unit. A site may own several
// domains (`example.com` + `www.example.com`); a referral from one
// of them to another is *internal* to the site and never recorded.
// The rows therefore carry the host, and the site attribution is
// resolved at query time from the live index.

/// How many top referrer rows to render server-side on the live
/// page. Matches the bot page's `BOT_TOP_N`.
const REFERRER_TOP_N: usize = 10;

/// Default page size for the referer history table.
const REFERRER_HISTORY_PAGE_SIZE: usize = 50;

/// Maximum `page` value the route accepts (defensive clamp).
const REFERRER_HISTORY_MAX_PAGE: usize = 10_000;

/// Landing paths kept per referrer host on the stats panel.
const REFERRER_STATS_PATH_LIMIT: usize = 50;

/// The slice of the referer counters one view describes.
///
/// The live page and the polled summary fragment must show the same
/// numbers, so both read the counters through [`referer_live_scope`]
/// and never through a second copy of the filtering rules.
struct RefererLiveScope {
    /// The site selector's options.
    sites: Vec<SiteOption>,
    /// `true` when a site is selected (see [`referer_live_scope`]).
    site_scoped: bool,
    /// The selected site's domain literals.
    site_domains: Vec<String>,
    /// The scoped counters.
    summary: pangolin_core::referer_stats::RefererStatsSummary,
    /// The scoped top-N rows, hits descending.
    top_rows: Vec<pangolin_core::referer_stats::RefererStatsRow>,
}

/// Resolve the site scope of the live referer view and the counters
/// that belong to it.
///
/// `site` is the selected site name — empty means "all sites".
///
/// "A site is selected" is a separate fact from "the selected site
/// has domains": a `?site=` naming a site that does not exist (or
/// one whose domains are all disabled) resolves to an empty domain
/// list. Treating that as "no scope" would show the operator
/// *every* site's traffic while the history/stats pages — which
/// scope through `RefererSiteFilter` — show none. So the scope is
/// driven by the presence of the filter, not by the domain list: an
/// unknown site stays scoped and therefore shows no rows.
///
/// The in-memory counters are keyed by `(referer_host, host)`;
/// scoping them to the selected site means keeping the rows whose
/// host belongs to one of the site's domains. The summary cards are
/// scoped the same way, so the numbers on the page and the table
/// below them always describe the same slice.
fn referer_live_scope(app: &Arc<App>, site: &str) -> RefererLiveScope {
    let sites = site_options(app, site);
    let site_scoped = !site.is_empty();
    let site_domains = sites
        .iter()
        .find(|s| s.selected)
        .map(|s| s.domains.clone())
        .unwrap_or_default();

    // The scope stays here, in the admin layer: "the selected site's
    // domains" is the admin's notion, so the counter only takes a
    // predicate.
    let scope = stats_scope_predicate(site_scoped, &site_domains);
    let (top_rows, summary) = app.referer_stats_top_n(REFERRER_TOP_N, scope);

    RefererLiveScope {
        sites,
        site_scoped,
        site_domains,
        summary,
        top_rows,
    }
}

/// Build the `/logs/referers` HTML page (live view).
///
/// Server-renders the top-N `(referer_host, host)` summary so the
/// page shows useful state on first paint (before the SSE
/// client-side tail delivers recent rows). The live tail table is
/// populated by the browser's `EventSource('/api/logs/referers/stream')`
/// connection.
pub async fn render_referers(
    app: &Arc<App>,
    csrf: &str,
    merged_params: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let filter = parse_referer_params(merged_params).filter;
    let scope = referer_live_scope(app, &filter.site);

    // The writer's health comes from the supervisor's state — the
    // panel has to be able to say "the JSONL writer is dead", which
    // nothing else on the page can (issue #219).
    let writer = app.referer_writer_health();

    let tmpl = RefererLogsTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs-referers",
        active_subnav: referer_subnav::LIVE,
        summary: scope.summary,
        top_rows: scope.top_rows,
        sites: scope.sites,
        filter,
        site_domains: scope.site_domains,
        site_scoped: scope.site_scoped,
        writer,
        stats_cap: pangolin_core::referer_stats::MAX_UNIQUE_PAIRS,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            log::error!("referer logs template error: {e}");
            String::new()
        }
    };

    ok_html_with_csrf(html, csrf)
}

/// `GET /api/logs/referers/summary` — the polled summary region.
///
/// The live page swaps this fragment in every 30 seconds so the
/// counters and the top-N table follow the traffic without a page
/// reload. The response is the very partial the page inlined, scoped
/// to the site the request names (`?site=`): htmx does not inherit
/// the page's query string, so the scope has to travel with the
/// poll — dropping it would silently widen the operator's view to
/// "all sites".
///
/// The fragment is `Cache-Control: no-store`: it carries live
/// aggregates, and a cached copy would keep showing a value the
/// counters have already moved past.
///
/// A fragment that fails to render answers **500**, not an empty
/// 200: the HTMX client does not swap a non-2xx response, so the
/// operator keeps the content the last successful poll put there. An
/// empty 200 would blank the summary cards — and blank them again on
/// every poll — with nothing on the page saying why.
pub async fn api_referers_summary(
    app: &Arc<App>,
    merged_params: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let site = parse_referer_params(merged_params).filter.site;
    let scope = referer_live_scope(app, &site);

    let tmpl = RefererLogsSummaryView {
        summary: scope.summary,
        top_rows: scope.top_rows,
        stats_cap: pangolin_core::referer_stats::MAX_UNIQUE_PAIRS,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            // A failed render answers 5xx, not an empty 200: htmx
            // swaps a 200 body unconditionally, so an empty one would
            // blank the region the operator is reading. htmx leaves
            // the DOM alone on a 5xx, so the last good markup
            // survives until the next poll.
            log::error!("referer logs summary fragment error: {e}");
            return crate::routes::helpers::internal_error_html(
                "The referer log summary could not be rendered.",
            );
        }
    };

    let mut resp = crate::routes::helpers::ok_html_no_store(html)?;
    resp.headers_mut().insert(
        FRAGMENT_MARKER_HEADER,
        http::HeaderValue::from_static(REFERRERS_FRAGMENT_MARKER_VALUE),
    );
    Ok(resp)
}

/// Build the `/logs/referers/history` HTML page.
///
/// Reads the day's `referer-YYYY-MM-DD.jsonl` under
/// `log.referer.dir`, applies the filter form (`date`, `site`,
/// `referer_host`, `host`, `path`, `status`, `method`,
/// `client_ip`), paginates, and renders a full page.
pub async fn render_referers_history(
    app: &Arc<App>,
    csrf: &str,
    merged_params: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let dir = app.config.log.referer.dir.clone();
    let page = build_referer_history_page(app, dir.as_path(), merged_params).await;

    // The cross-link to the stats page keeps every current filter —
    // the site scope above all, so clicking it does not silently
    // widen the view to "All sites".
    let stats_url = build_referer_stats_url(&page.filter);

    let tmpl = RefererLogsHistoryTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs-referers",
        active_subnav: referer_subnav::HISTORY,
        date_links: page.date_links,
        sites: page.sites,
        filter: page.filter,
        summary: page.summary,
        entries: page.entries,
        stats_url,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            log::error!("referer history template error: {e}");
            String::new()
        }
    };

    ok_html_with_csrf(html, csrf)
}

/// Build the `/logs/referers/stats` HTML page.
///
/// The date sidebar picks one UTC file; the page breaks it into
/// referrer hosts with their landing paths, distinct visitor IPs and
/// last-seen timestamps.
pub async fn render_referers_stats(
    app: &Arc<App>,
    csrf: &str,
    merged_params: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let dir = app.config.log.referer.dir.clone();
    let page = build_referer_stats_page(app, dir.as_path(), merged_params).await;

    // The cross-link to the history page keeps every current filter —
    // the site scope above all.
    let history_url = build_referer_history_url(&page.filter, 1);

    let tmpl = RefererLogsStatsTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs-referers",
        active_subnav: referer_subnav::STATS,
        date_links: page.date_links,
        sites: page.sites,
        filter: page.filter,
        stats: page.stats,
        history_url,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            log::error!("referer stats template error: {e}");
            String::new()
        }
    };

    ok_html_with_csrf(html, csrf)
}

/// Internal state assembled by [`parse_referer_params`]. Kept
/// separate from the template struct so the wire-level form parsing
/// isn't tied to the askama-render-time view.
#[derive(Default)]
struct RefererHistoryParams {
    /// Echo values for the form inputs.
    filter: RefererHistoryFilter,
    /// 1-based page number, clamped to a sane range.
    page: usize,
}

/// Parse a `application/x-www-form-urlencoded` blob into the
/// referer filter + page state. History and stats share the parser
/// so the field names can't drift.
///
/// Missing / unparseable values fall back to "no filter" — an
/// operator typo should show "no results", not a 400.
fn parse_referer_params(merged_params: &[u8]) -> RefererHistoryParams {
    let mut p = RefererHistoryParams::default();
    for pair in std::str::from_utf8(merged_params).unwrap_or("").split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let val = match urlencoding::decode(v) {
            Ok(c) => c.into_owned(),
            Err(_) => continue,
        };
        match k {
            "date" => p.filter.date = val,
            "site" => p.filter.site = val,
            "referer_host" => p.filter.referer_host = val,
            "host" => p.filter.host = val,
            "path" => p.filter.path = val,
            "status" => p.filter.status = val,
            "method" => p.filter.method = val,
            "client_ip" => p.filter.client_ip = val,
            "page" => {
                if let Ok(n) = val.parse::<usize>() {
                    p.page = n;
                }
            }
            _ => {}
        }
    }
    p.page = p.page.clamp(1, REFERRER_HISTORY_MAX_PAGE);
    p
}

/// The site selector's options, derived from the live index.
///
/// The index maps a domain literal (exact FQDN or `*.wildcard`) to
/// its owning site; grouping the keys by site name yields the
/// site → domains mapping the selector needs.
fn site_options(app: &Arc<App>, selected: &str) -> Vec<SiteOption> {
    // The published routing revision is taken by handle before the
    // (synchronous) grouping and sort below.
    let by_site: std::collections::HashMap<String, Vec<String>> = {
        let indexes = app.indexes.load_full();
        let mut by_site: std::collections::HashMap<String, Vec<String>> = Default::default();
        for (domain, site) in indexes.domain.iter() {
            by_site
                .entry(site.name.clone())
                .or_default()
                .push(domain.clone());
        }
        by_site
    };
    let mut out: Vec<SiteOption> = by_site
        .into_iter()
        .map(|(name, mut domains)| {
            domains.sort();
            SiteOption {
                selected: name == selected,
                name,
                domains,
            }
        })
        .collect();
    // Stable, alphabetical order — the selector must not reshuffle
    // between renders.
    out.sort_by(|a, b| a.name.cmp(&b.name));
    // A site that is not in the index — deleted, or named by a
    // hand-edited URL — still has to show up as the selection: the
    // scope stays *on*, and the operator must see which scope they
    // asked for instead of the browser falling back to "All sites".
    if !selected.is_empty() && !out.iter().any(|o| o.selected) {
        out.push(SiteOption {
            selected: true,
            name: selected.to_string(),
            domains: Vec::new(),
        });
        out.sort_by(|a, b| a.name.cmp(&b.name));
    }
    out
}

/// Build the scoped domain index for the selected site.
///
/// The scope is a *restricted* copy of the router's domain map: only
/// the selected site's own domains, each pointing at that site. The
/// core reader then resolves a row's host through the same
/// `site_of_host` rule the router uses — one resolution rule for
/// detection and for grouping, so the two cannot drift.
fn site_scope(
    domain: &std::collections::HashMap<String, Arc<pangolin_core::Site>>,
    site: &str,
) -> Option<pangolin_core::RefererSiteFilter> {
    if site.is_empty() {
        return None;
    }
    Some(pangolin_core::RefererSiteFilter::from_index(site, domain))
}

/// The scope predicate for the referer stats query.
///
/// The predicate runs while the stats table holds its read lock, and
/// it is not free: it normalises the host and walks the site's
/// domain list. A pair table holds many pairs per host, so the answer
/// is cached per host — the predicate then runs once per *host*
/// instead of once per pair.
///
/// No site selected ⇒ every row is in scope, and the predicate
/// answers without touching the domain list at all.
fn stats_scope_predicate(site_scoped: bool, site_domains: &[String]) -> impl Fn(&str) -> bool {
    let cache: std::cell::RefCell<std::collections::HashMap<String, bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    move |host: &str| {
        if !site_scoped {
            return true;
        }
        let cached = cache.borrow().get(host).copied();
        if let Some(in_scope) = cached {
            return in_scope;
        }
        let in_scope = pangolin_core::host_matches_domains(site_domains, host);
        cache.borrow_mut().insert(host.to_string(), in_scope);
        in_scope
    }
}

/// Internal result of [`build_referer_history_page`].
struct RefererHistoryPageView {
    filter: RefererHistoryFilter,
    summary: RefererHistorySummary,
    entries: Vec<pangolin_core::RefererLogEntry>,
    date_links: Vec<RefererHistoryDateLink>,
    sites: Vec<SiteOption>,
}

/// Shared query logic for [`render_referers_history`].
///
/// The JSONL read is blocking, so it runs on `spawn_blocking` — the
/// same reason as [`build_history_page`].
async fn build_referer_history_page(
    app: &Arc<App>,
    dir: &std::path::Path,
    merged_params: &[u8],
) -> RefererHistoryPageView {
    let p = parse_referer_params(merged_params);
    let sites = site_options(app, &p.filter.site);

    let available = referer_list_dates(dir);
    let date = if let Ok(d) = chrono::NaiveDate::parse_from_str(&p.filter.date, "%Y-%m-%d") {
        d
    } else if let Some(&first) = available.first() {
        first
    } else {
        chrono::Utc::now().date_naive()
    };

    // Sync the resolved date back into the form so the input shows
    // the value the page is actually showing.
    let mut filter = p.filter;
    filter.date = date.to_string();

    let page_unsafe = p.page;
    let page_size = REFERRER_HISTORY_PAGE_SIZE;

    // The scope travels into the blocking read: only the selected
    // site's own domain entries are copied (a handful of small
    // `Arc<Site>` clones). The routing revision is cloned by handle,
    // so the *whole* index is not copied for it.
    let scope = {
        let indexes = app.indexes.load_full();
        site_scope(&indexes.domain, &filter.site)
    };

    let query = pangolin_core::referer_log::RefererHistoryQuery {
        date,
        site: scope,
        referer_host: (!filter.referer_host.is_empty()).then(|| filter.referer_host.clone()),
        host: (!filter.host.is_empty()).then(|| filter.host.clone()),
        path: (!filter.path.is_empty()).then(|| filter.path.clone()),
        status: filter.status.parse::<u16>().ok(),
        method: (!filter.method.is_empty()).then(|| filter.method.clone()),
        client_ip: (!filter.client_ip.is_empty()).then(|| filter.client_ip.clone()),
        page: page_unsafe,
        page_size,
    };

    let dir_owned = dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        pangolin_core::referer_log::query_history(&dir_owned, &query)
    })
    .await;

    let (entries, total_after_filter, file_bytes, error) = match result {
        Ok(Ok(page)) => (page.entries, page.total_after_filter, page.file_bytes, None),
        Ok(Err(e)) => {
            log::warn!("referer_history: query failed: {e}");
            (Vec::new(), 0, 0, Some(format!("Failed to read JSONL: {e}")))
        }
        Err(e) => {
            log::warn!("referer_history: blocking task panicked: {e}");
            (
                Vec::new(),
                0,
                0,
                Some("Internal error while reading JSONL (see server log).".into()),
            )
        }
    };

    let total_pages = total_after_filter
        .div_ceil(page_size)
        .max(if total_after_filter == 0 { 0 } else { 1 });
    let page = if total_pages == 0 {
        1
    } else {
        page_unsafe.min(total_pages)
    };

    let prev_url = if page > 1 && total_pages > 1 {
        Some(build_referer_history_url(&filter, page - 1))
    } else {
        None
    };
    let next_url = if page < total_pages {
        Some(build_referer_history_url(&filter, page + 1))
    } else {
        None
    };
    let summary = RefererHistorySummary {
        total_after_filter,
        page,
        page_size,
        total_pages,
        file_bytes,
        prev_url,
        next_url,
        error,
    };

    let date_links = referer_date_links(&available, &filter, RefererPage::History);

    RefererHistoryPageView {
        filter,
        summary,
        entries,
        date_links,
        sites,
    }
}

/// Internal result of [`build_referer_stats_page`].
struct RefererStatsPageView {
    filter: RefererHistoryFilter,
    stats: RefererHistoryStatsPage,
    date_links: Vec<RefererHistoryDateLink>,
    sites: Vec<SiteOption>,
}

/// Read one UTC file and roll it up per referrer host.
async fn build_referer_stats_page(
    app: &Arc<App>,
    dir: &std::path::Path,
    merged_params: &[u8],
) -> RefererStatsPageView {
    let p = parse_referer_params(merged_params);
    let sites = site_options(app, &p.filter.site);

    let available = referer_list_dates(dir);
    let date = if let Ok(d) = chrono::NaiveDate::parse_from_str(&p.filter.date, "%Y-%m-%d") {
        d
    } else if let Some(&first) = available.first() {
        first
    } else {
        chrono::Utc::now().date_naive()
    };

    let mut filter = p.filter;
    filter.date = date.to_string();

    let scope = {
        let indexes = app.indexes.load_full();
        site_scope(&indexes.domain, &filter.site)
    };

    let query = pangolin_core::referer_log::RefererStatsQuery {
        date,
        site: scope,
        referer_host: (!filter.referer_host.is_empty()).then(|| filter.referer_host.clone()),
        host: (!filter.host.is_empty()).then(|| filter.host.clone()),
        path: (!filter.path.is_empty()).then(|| filter.path.clone()),
        status: filter.status.parse::<u16>().ok(),
        method: (!filter.method.is_empty()).then(|| filter.method.clone()),
        client_ip: (!filter.client_ip.is_empty()).then(|| filter.client_ip.clone()),
        path_limit: REFERRER_STATS_PATH_LIMIT,
    };

    let dir_owned = dir.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        pangolin_core::referer_log::query_history_stats(&dir_owned, &query)
    })
    .await;

    let (raw, error) = match result {
        Ok(Ok(stats)) => (stats, None),
        Ok(Err(e)) => {
            log::warn!("referer_history stats: query failed: {e}");
            (
                empty_referer_history_stats(),
                Some(format!("Failed to read JSONL: {e}")),
            )
        }
        Err(e) => {
            log::warn!("referer_history stats: blocking task panicked: {e}");
            (
                empty_referer_history_stats(),
                Some("Internal error while reading JSONL (see server log).".into()),
            )
        }
    };

    let stats = present_referer_stats(raw, error);
    let date_links = referer_date_links(&available, &filter, RefererPage::Stats);

    RefererStatsPageView {
        filter,
        stats,
        date_links,
        sites,
    }
}

/// An empty stats rollup — used when the query failed, so the page
/// still renders its shell with an error banner.
fn empty_referer_history_stats() -> pangolin_core::referer_log::RefererHistoryStats {
    pangolin_core::referer_log::RefererHistoryStats {
        hosts: Vec::new(),
        paths: Vec::new(),
        path_total: 0,
        total_hits: 0,
        distinct_referer_hosts: 0,
        distinct_client_ips: 0,
        paths_capped: false,
        file_bytes: 0,
    }
}

/// Convert the core rollup into the template's row structs.
fn present_referer_stats(
    raw: pangolin_core::referer_log::RefererHistoryStats,
    error: Option<String>,
) -> RefererHistoryStatsPage {
    let hosts = raw
        .hosts
        .iter()
        .map(|h| RefererStatsHostRow {
            referer_host: h.referer_host.clone(),
            hits: h.hits,
            distinct_client_ips: h.distinct_client_ips,
            paths: h
                .paths
                .iter()
                .map(|p| RefererStatsPathRow {
                    path: p.path.clone(),
                    hits: p.hits,
                    last_seen: p.last_seen_local(),
                })
                .collect(),
            last_seen: h.last_seen_local(),
        })
        .collect();
    let paths = raw
        .paths
        .iter()
        .map(|p| RefererStatsPathRow {
            path: p.path.clone(),
            hits: p.hits,
            last_seen: p.last_seen_local(),
        })
        .collect();
    RefererHistoryStatsPage {
        hosts,
        paths,
        path_total: raw.path_total,
        total_hits: raw.total_hits,
        distinct_referer_hosts: raw.distinct_referer_hosts,
        distinct_client_ips: raw.distinct_client_ips,
        paths_capped: raw.paths_capped,
        file_bytes: raw.file_bytes,
        error,
    }
}

/// The UTC dates that have a `referer-YYYY-MM-DD.jsonl` file.
fn referer_list_dates(dir: &std::path::Path) -> Vec<chrono::NaiveDate> {
    pangolin_core::referer_log::list_dates(dir).unwrap_or_default()
}

/// Which page a date-sidebar link belongs to.
///
/// The two referer pages have their own URLs, and a date click must
/// stay on the page the operator is looking at — the stats sidebar
/// keeps the rollup, the history sidebar keeps the raw rows.
#[derive(Clone, Copy)]
enum RefererPage {
    History,
    Stats,
}

/// Sidebar links for the referer pages. Each href keeps the current
/// filters and lands on page 1 of that file.
fn referer_date_links(
    dates: &[chrono::NaiveDate],
    filter: &RefererHistoryFilter,
    page: RefererPage,
) -> Vec<RefererHistoryDateLink> {
    dates
        .iter()
        .copied()
        .map(|date| {
            let mut day = filter.clone();
            day.date = date.to_string();
            let href = match page {
                RefererPage::History => build_referer_history_url(&day, 1),
                RefererPage::Stats => build_referer_stats_url(&day),
            };
            RefererHistoryDateLink {
                active: day.date == filter.date,
                href,
                date,
            }
        })
        .collect()
}

/// Build a `/logs/referers/history?<query>` URL with all filter
/// values preserved plus the supplied `page`.
fn build_referer_history_url(filter: &RefererHistoryFilter, page: usize) -> String {
    format!(
        "/logs/referers/history?{}",
        referer_query(filter, Some(page))
    )
}

/// Build a `/logs/referers/stats?<query>` URL with all filter values
/// preserved. The stats page has no pagination — it rolls up a whole
/// day.
fn build_referer_stats_url(filter: &RefererHistoryFilter) -> String {
    format!("/logs/referers/stats?{}", referer_query(filter, None))
}

/// The query string both referer pages share: every filter value,
/// plus `page` when the caller wants one.
fn referer_query(filter: &RefererHistoryFilter, page: Option<usize>) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(9);
    parts.push(format!("date={}", urlencoding::encode(&filter.date)));
    if !filter.site.is_empty() {
        parts.push(format!("site={}", urlencoding::encode(&filter.site)));
    }
    if !filter.referer_host.is_empty() {
        parts.push(format!(
            "referer_host={}",
            urlencoding::encode(&filter.referer_host)
        ));
    }
    if !filter.host.is_empty() {
        parts.push(format!("host={}", urlencoding::encode(&filter.host)));
    }
    if !filter.path.is_empty() {
        parts.push(format!("path={}", urlencoding::encode(&filter.path)));
    }
    if !filter.status.is_empty() {
        parts.push(format!("status={}", urlencoding::encode(&filter.status)));
    }
    if !filter.method.is_empty() {
        parts.push(format!("method={}", urlencoding::encode(&filter.method)));
    }
    if !filter.client_ip.is_empty() {
        parts.push(format!(
            "client_ip={}",
            urlencoding::encode(&filter.client_ip)
        ));
    }
    if let Some(page) = page {
        parts.push(format!("page={page}"));
    }
    parts.join("&")
}

// ── `/logs/access/history` + `/logs/access/stats` (issue #403) ─────
//
// The access log's read side: the per-day JSONL file under
// `log.access_log_dir`, read back into two server-rendered pages.
//
// The live view stays at `/logs`; these two hang off it through the
// `Live | History | Stats` strip, exactly like the bot log's and the
// referer log's.

/// How many rows the access history page shows per page.
const ACCESS_HISTORY_PAGE_SIZE: usize = 50;

/// Maximum `page` value the route accepts (defensive clamp).
const ACCESS_HISTORY_MAX_PAGE: usize = 10_000;

/// Path rows kept on the access stats panel.
const ACCESS_STATS_PATH_LIMIT: usize = 50;

/// Paths listed under one host on the access stats panel.
///
/// The core keeps up to `MAX_STATS_PATHS_PER_HOST` paths per host;
/// listing all of them for every host would make the response
/// megabytes large on a scanned day. The host's own hit count stays
/// exact — only the list is shortened, and the page says how many
/// paths it left out.
const ACCESS_STATS_HOST_PATHS_LIMIT: usize = 10;

/// Build the `/logs/access/history` HTML page.
///
/// The page reads one UTC day's JSONL file, applies the filters,
/// paginates, and renders the rows. The blocking file read runs on
/// `spawn_blocking`, so a 100 MB day file never stalls the runtime.
pub async fn render_access_history(
    app: &Arc<App>,
    csrf: &str,
    merged_params: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let dir = app.config.log.access_log_dir.clone();
    let page = build_access_history_page(app, dir.as_path(), merged_params).await;

    // The cross-link to the stats page keeps every current filter —
    // the site scope above all, so clicking it does not silently
    // widen the view to "All sites".
    let stats_url = build_access_stats_url(&page.filter, page.filter.exact);

    let tmpl = AccessLogsHistoryTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs",
        active_subnav: subnav::HISTORY,
        filter_action: "/logs/access/history",
        filter_reset: "/logs/access/history",
        date_links: page.date_links,
        sites: page.sites,
        filter: page.filter,
        summary: page.summary,
        entries: page.entries,
        stats_url,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            log::error!("access history template error: {e}");
            String::new()
        }
    };

    ok_html_with_csrf(html, csrf)
}

/// Build the `/logs/access/stats` HTML page.
///
/// The same day, rolled up per host and per path.
pub async fn render_access_stats(
    app: &Arc<App>,
    csrf: &str,
    merged_params: &[u8],
    lang: Lang,
) -> http::Result<Response<Full<Bytes>>> {
    let dir = app.config.log.access_log_dir.clone();
    let page = build_access_stats_page(app, dir.as_path(), merged_params).await;

    // The cross-link to the history page keeps every current filter —
    // the site scope above all.
    let history_url = build_access_history_url(&page.filter, 1, false);

    let tmpl = AccessLogsStatsTemplate {
        csrf_token: csrf.to_string(),
        active_nav: "logs",
        active_subnav: subnav::STATS,
        filter_action: "/logs/access/stats",
        filter_reset: "/logs/access/stats",
        date_links: page.date_links,
        sites: page.sites,
        filter: page.filter,
        stats: page.stats,
        history_url,
        lang,
    };
    let html = match tmpl.render() {
        Ok(s) => s,
        Err(e) => {
            log::error!("access stats template error: {e}");
            String::new()
        }
    };

    ok_html_with_csrf(html, csrf)
}

/// Internal state assembled by [`parse_access_params`].
#[derive(Default)]
struct AccessHistoryParams {
    /// Echo values for the form inputs.
    filter: AccessHistoryFilter,
    /// 1-based page number, clamped to a sane range.
    page: usize,
    /// `exact=1` switches `host` and `path` from substring to
    /// equality matching. Only the stats page's drill-down links
    /// set it; the filter form leaves it off so a free-text search
    /// keeps its substring semantics.
    exact: bool,
}

/// Parse a `application/x-www-form-urlencoded` blob into the access
/// filter + page state. History and stats share the parser so the
/// field names can't drift.
///
/// Missing / unparseable values fall back to "no filter" — an
/// operator typo should show "no results", not a 400.
fn parse_access_params(merged_params: &[u8]) -> AccessHistoryParams {
    let mut p = AccessHistoryParams::default();
    for pair in std::str::from_utf8(merged_params).unwrap_or("").split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        // The query string of a GET form is
        // `application/x-www-form-urlencoded`: a space arrives as
        // `+`, and `urlencoding::decode` deliberately leaves a `+`
        // alone. Decoding the `+` as a space first is what makes a
        // user agent like "Mozilla/5.0 (X11; Linux x86_64)" find
        // its rows — the value a browser submits is the value the
        // operator typed.
        let val = match urlencoding::decode(&v.replace('+', " ")) {
            Ok(c) => c.into_owned(),
            Err(_) => continue,
        };
        match k {
            "date" => p.filter.date = val,
            "site" => p.filter.site = val,
            "host" => p.filter.host = val,
            "path" => p.filter.path = val,
            "status" => p.filter.status = val,
            "method" => p.filter.method = val,
            "client_ip" => p.filter.client_ip = val,
            "user_agent" => p.filter.user_agent = val,
            "page" => {
                if let Ok(n) = val.parse::<usize>() {
                    p.page = n;
                }
            }
            "exact" => {
                // Accept `1` / `true` only — any other value
                // (typos, an operator's URL-hacking) keeps the safe
                // substring-match behaviour so a bad link doesn't
                // silently lose rows.
                p.exact = matches!(val.as_str(), "1" | "true");
            }
            _ => {}
        }
    }
    p.page = p.page.clamp(1, ACCESS_HISTORY_MAX_PAGE);
    p
}

/// Internal result of [`build_access_history_page`].
struct AccessHistoryPageView {
    filter: AccessHistoryFilter,
    summary: AccessHistorySummary,
    entries: Vec<pangolin_core::AccessLogEntry>,
    date_links: Vec<AccessHistoryDateLink>,
    sites: Vec<SiteOption>,
}

/// Whether the status filter can match a row.
///
/// A status that is not a number matches **nothing**: the page shows
/// the "no results" state. Dropping the filter instead would widen
/// the view to the whole day — the operator asked for a slice and
/// would silently get everything.
fn status_filter_is_valid(filter: &AccessHistoryFilter) -> bool {
    filter.status.is_empty() || filter.status.parse::<u16>().is_ok()
}

/// The UTC day the page shows: the one the operator asked for, else
/// the newest day that has a file, else today.
fn resolve_access_date(requested: &str, available: &[chrono::NaiveDate]) -> chrono::NaiveDate {
    if let Ok(d) = chrono::NaiveDate::parse_from_str(requested, "%Y-%m-%d") {
        return d;
    }
    if let Some(&first) = available.first() {
        return first;
    }
    chrono::Utc::now().date_naive()
}

/// Shared query logic for [`render_access_history`].
async fn build_access_history_page(
    app: &Arc<App>,
    dir: &std::path::Path,
    merged_params: &[u8],
) -> AccessHistoryPageView {
    let p = parse_access_params(merged_params);
    let sites = site_options(app, &p.filter.site);

    let available = access_list_dates(dir);
    let date = resolve_access_date(&p.filter.date, &available);

    // Sync the resolved date back into the form so the input shows
    // the value the page is actually showing.
    let mut filter = p.filter;
    filter.date = date.to_string();

    let page_unsafe = p.page;
    let exact = p.exact;
    // The form round-trips the exact flag: an operator who edits one
    // field of a drill-down link keeps the equality match on the
    // others instead of silently widening them.
    filter.exact = exact;
    let page_size = ACCESS_HISTORY_PAGE_SIZE;

    // The scope travels into the blocking read: only the selected
    // site's own domain entries are copied (a handful of small
    // `Arc<Site>` clones). The routing revision is cloned by
    // handle, so the *whole* index is not copied for it.
    let scope = {
        let indexes = app.indexes.load_full();
        site_scope(&indexes.domain, &filter.site)
    };

    let query = pangolin_core::access_log::AccessHistoryQuery {
        date,
        site: scope,
        host: (!filter.host.is_empty()).then(|| filter.host.clone()),
        path: (!filter.path.is_empty()).then(|| filter.path.clone()),
        status: filter.status.parse::<u16>().ok(),
        method: (!filter.method.is_empty()).then(|| filter.method.clone()),
        client_ip: (!filter.client_ip.is_empty()).then(|| filter.client_ip.clone()),
        user_agent: (!filter.user_agent.is_empty()).then(|| filter.user_agent.clone()),
        exact,
        page: page_unsafe,
        page_size,
    };

    let dir_owned = dir.to_path_buf();
    let result = if status_filter_is_valid(&filter) {
        tokio::task::spawn_blocking(move || {
            pangolin_core::access_log::query_history(&dir_owned, &query)
        })
        .await
    } else {
        // A status that is not a number matches no row: the day is
        // not read at all, and the page shows the "no results" state.
        Ok(Ok(pangolin_core::access_log::AccessHistoryPage {
            entries: Vec::new(),
            total_after_filter: 0,
            file_bytes: pangolin_core::access_log::file_size_for(&dir_owned, date).unwrap_or(0),
        }))
    };

    let (entries, total_after_filter, file_bytes, error_detail, error_internal) = match result {
        Ok(Ok(page)) => (
            page.entries,
            page.total_after_filter,
            page.file_bytes,
            None,
            false,
        ),
        Ok(Err(e)) => {
            log::warn!("access_history: query failed: {e}");
            (Vec::new(), 0, 0, Some(e.to_string()), false)
        }
        Err(e) => {
            log::warn!("access_history: blocking task panicked: {e}");
            (Vec::new(), 0, 0, None, true)
        }
    };

    // `div_ceil` is already 1 for any non-empty total, so the clamp
    // below needs no second guard.
    let total_pages = total_after_filter.div_ceil(page_size);
    let page = if total_pages == 0 {
        1
    } else {
        page_unsafe.min(total_pages)
    };

    let prev_url = if page > 1 && total_pages > 1 {
        Some(build_access_history_url(&filter, page - 1, exact))
    } else {
        None
    };
    let next_url = if page < total_pages {
        Some(build_access_history_url(&filter, page + 1, exact))
    } else {
        None
    };
    let summary = AccessHistorySummary {
        total_after_filter,
        page,
        page_size,
        total_pages,
        file_bytes,
        prev_url,
        next_url,
        error_detail,
        error_internal,
    };

    let date_links = access_date_links(&available, &filter, exact, AccessPage::History);

    AccessHistoryPageView {
        filter,
        summary,
        entries,
        date_links,
        sites,
    }
}

/// Internal result of [`build_access_stats_page`].
struct AccessStatsPageView {
    filter: AccessHistoryFilter,
    stats: AccessHistoryStatsPage,
    date_links: Vec<AccessHistoryDateLink>,
    sites: Vec<SiteOption>,
}

/// Read one UTC file and roll it up per host and per path.
async fn build_access_stats_page(
    app: &Arc<App>,
    dir: &std::path::Path,
    merged_params: &[u8],
) -> AccessStatsPageView {
    let p = parse_access_params(merged_params);
    let sites = site_options(app, &p.filter.site);

    let available = access_list_dates(dir);
    let date = resolve_access_date(&p.filter.date, &available);

    let mut filter = p.filter;
    filter.date = date.to_string();
    filter.exact = p.exact;

    let scope = {
        let indexes = app.indexes.load_full();
        site_scope(&indexes.domain, &filter.site)
    };

    let query = pangolin_core::access_log::AccessStatsQuery {
        date,
        site: scope,
        host: (!filter.host.is_empty()).then(|| filter.host.clone()),
        path: (!filter.path.is_empty()).then(|| filter.path.clone()),
        status: filter.status.parse::<u16>().ok(),
        method: (!filter.method.is_empty()).then(|| filter.method.clone()),
        client_ip: (!filter.client_ip.is_empty()).then(|| filter.client_ip.clone()),
        user_agent: (!filter.user_agent.is_empty()).then(|| filter.user_agent.clone()),
        exact: p.exact,
        path_limit: ACCESS_STATS_PATH_LIMIT,
    };

    let dir_owned = dir.to_path_buf();
    let result = if status_filter_is_valid(&filter) {
        tokio::task::spawn_blocking(move || {
            pangolin_core::access_log::query_history_stats(&dir_owned, &query)
        })
        .await
    } else {
        // A status that is not a number matches no row: the day is
        // not read at all, and the page shows the empty rollup.
        Ok(Ok(pangolin_core::access_log::AccessHistoryStats::default()))
    };

    let (raw, error_detail, error_internal) = match result {
        Ok(Ok(stats)) => (stats, None, false),
        Ok(Err(e)) => {
            log::warn!("access_history stats: query failed: {e}");
            (
                pangolin_core::access_log::AccessHistoryStats::default(),
                Some(e.to_string()),
                false,
            )
        }
        Err(e) => {
            log::warn!("access_history stats: blocking task panicked: {e}");
            (
                pangolin_core::access_log::AccessHistoryStats::default(),
                None,
                true,
            )
        }
    };

    let stats = present_access_stats(raw, &filter, error_detail, error_internal);
    let date_links = access_date_links(&available, &filter, false, AccessPage::Stats);

    AccessStatsPageView {
        filter,
        stats,
        date_links,
        sites,
    }
}

/// Convert the core rollup into the template's row structs.
fn present_access_stats(
    raw: pangolin_core::access_log::AccessHistoryStats,
    filter: &AccessHistoryFilter,
    error_detail: Option<String>,
    error_internal: bool,
) -> AccessHistoryStatsPage {
    let hosts = raw
        .hosts
        .iter()
        .map(|h| {
            // The per-host path list is capped for display: the core
            // keeps up to `MAX_STATS_PATHS_PER_HOST` paths per host,
            // and rendering all of them for every host would make the
            // response megabytes large on a scanned day. The host's
            // own hit count stays exact — the list only shows the
            // paths, and the page says how many it left out.
            let paths_total = h.paths.len();
            let paths: Vec<AccessStatsPathRow> = h
                .paths
                .iter()
                .take(ACCESS_STATS_HOST_PATHS_LIMIT)
                .map(|p| AccessStatsPathRow {
                    path: p.path.clone(),
                    hits: p.hits,
                    distinct_client_ips: p.distinct_client_ips,
                    status_counts: p.status_counts,
                    last_seen: p.last_seen_local(),
                    last_status: p.last_status,
                    entries_url: access_entries_url(filter, &h.host, &p.path),
                })
                .collect();
            AccessStatsHostRow {
                host: h.host.clone(),
                hits: h.hits,
                distinct_client_ips: h.distinct_client_ips,
                paths,
                paths_total,
                status_counts: h.status_counts,
                last_seen: h.last_seen_local(),
                last_status: h.last_status,
            }
        })
        .collect();
    let paths = raw
        .paths
        .iter()
        .map(|p| AccessStatsPathRow {
            path: p.path.clone(),
            hits: p.hits,
            distinct_client_ips: p.distinct_client_ips,
            status_counts: p.status_counts,
            last_seen: p.last_seen_local(),
            last_status: p.last_status,
            entries_url: access_entries_url(filter, "", &p.path),
        })
        .collect();
    AccessHistoryStatsPage {
        hosts,
        paths,
        path_total: raw.path_total,
        total_hits: raw.total_hits,
        distinct_hosts: raw.distinct_hosts,
        distinct_client_ips: raw.distinct_client_ips,
        paths_capped: raw.paths_capped,
        clients_capped: raw.clients_capped,
        hosts_capped: raw.hosts_capped,
        file_bytes: raw.file_bytes,
        error_detail,
        error_internal,
    }
}

/// The UTC dates that have an `access-YYYY-MM-DD.jsonl` file.
fn access_list_dates(dir: &std::path::Path) -> Vec<chrono::NaiveDate> {
    pangolin_core::access_log::list_dates(dir).unwrap_or_default()
}

/// Which page a date-sidebar link belongs to.
///
/// The two access pages have their own URLs, and a date click must
/// stay on the page the operator is looking at — the stats sidebar
/// keeps the rollup, the history sidebar keeps the raw rows.
#[derive(Clone, Copy)]
enum AccessPage {
    History,
    Stats,
}

/// Sidebar links for the access pages. Each href keeps the current
/// filters and lands on page 1 of that file.
fn access_date_links(
    dates: &[chrono::NaiveDate],
    filter: &AccessHistoryFilter,
    exact: bool,
    page: AccessPage,
) -> Vec<AccessHistoryDateLink> {
    dates
        .iter()
        .copied()
        .map(|date| {
            let mut day = filter.clone();
            day.date = date.to_string();
            let href = match page {
                AccessPage::History => build_access_history_url(&day, 1, exact),
                AccessPage::Stats => build_access_stats_url(&day, exact),
            };
            AccessHistoryDateLink {
                active: day.date == filter.date,
                href,
                date,
            }
        })
        .collect()
}

/// Build a `/logs/access/history?<query>` URL with all filter
/// values preserved plus the supplied `page`.
fn build_access_history_url(filter: &AccessHistoryFilter, page: usize, exact: bool) -> String {
    format!(
        "/logs/access/history?{}",
        access_query(filter, Some(page), exact)
    )
}

/// Build a `/logs/access/stats?<query>` URL with all filter values
/// preserved. The stats page has no pagination — it rolls up a whole
/// day.
///
/// The `exact` flag travels with the link: a history page that
/// matched by equality must not cross over to a wider substring
/// rollup, or the two pages would disagree about the same day.
fn build_access_stats_url(filter: &AccessHistoryFilter, exact: bool) -> String {
    format!("/logs/access/stats?{}", access_query(filter, None, exact))
}

/// The query string both access pages share: every filter value,
/// plus `page` when the caller wants one.
fn access_query(filter: &AccessHistoryFilter, page: Option<usize>, exact: bool) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(10);
    parts.push(format!("date={}", urlencoding::encode(&filter.date)));
    if !filter.site.is_empty() {
        parts.push(format!("site={}", urlencoding::encode(&filter.site)));
    }
    if !filter.host.is_empty() {
        parts.push(format!("host={}", urlencoding::encode(&filter.host)));
    }
    if !filter.path.is_empty() {
        parts.push(format!("path={}", urlencoding::encode(&filter.path)));
    }
    if !filter.status.is_empty() {
        parts.push(format!("status={}", urlencoding::encode(&filter.status)));
    }
    if !filter.method.is_empty() {
        parts.push(format!("method={}", urlencoding::encode(&filter.method)));
    }
    if !filter.client_ip.is_empty() {
        parts.push(format!(
            "client_ip={}",
            urlencoding::encode(&filter.client_ip)
        ));
    }
    if !filter.user_agent.is_empty() {
        parts.push(format!(
            "user_agent={}",
            urlencoding::encode(&filter.user_agent)
        ));
    }
    if exact {
        parts.push("exact=1".to_string());
    }
    if let Some(page) = page {
        parts.push(format!("page={page}"));
    }
    parts.join("&")
}

/// The detail URL of one host+path group of the stats page.
///
/// Every filter that is active on the stats page travels with the
/// link: the row the operator clicked was counted under those
/// filters, so the detail page must apply the same ones — otherwise
/// the rows it lists would not add up to the number the operator just
/// clicked.
///
/// `exact=1` is appended unconditionally: the stats rows are exact
/// (host, path) groups, and a substring match would also list `/xyz`
/// under `/x` and inflate the row count past what the operator just
/// clicked. The filter form keeps substring matching because
/// `parse_access_params` only sets `exact` when the URL carries
/// `exact=1`; nothing else in the route or template emits it.
fn access_entries_url(filter: &AccessHistoryFilter, host: &str, path: &str) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(9);
    parts.push(format!("date={}", urlencoding::encode(&filter.date)));
    // The row's own host wins — the host rows are exact groups. The
    // day-wide path rows have no host of their own, so they fall
    // back to the page's host filter and stay in its scope.
    let host = if host.is_empty() {
        filter.host.as_str()
    } else {
        host
    };
    if !host.is_empty() {
        parts.push(format!("host={}", urlencoding::encode(host)));
    }
    parts.push(format!("path={}", urlencoding::encode(path)));
    if !filter.site.is_empty() {
        parts.push(format!("site={}", urlencoding::encode(&filter.site)));
    }
    if !filter.status.is_empty() {
        parts.push(format!("status={}", urlencoding::encode(&filter.status)));
    }
    if !filter.method.is_empty() {
        parts.push(format!("method={}", urlencoding::encode(&filter.method)));
    }
    if !filter.client_ip.is_empty() {
        parts.push(format!(
            "client_ip={}",
            urlencoding::encode(&filter.client_ip)
        ));
    }
    if !filter.user_agent.is_empty() {
        parts.push(format!(
            "user_agent={}",
            urlencoding::encode(&filter.user_agent)
        ));
    }
    parts.push("exact=1".to_string());
    format!("/logs/access/history?{}", parts.join("&"))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests;
