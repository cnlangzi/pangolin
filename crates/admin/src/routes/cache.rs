//! `/cache` — the edge cache's catalog and its deletion actions
//! (issue #418).
//!
//! Three endpoints live here:
//!
//! * `GET /cache` — the catalog page: the toolbar, the filters, the
//!   table, the pagination, the delete actions and the "clear the
//!   cache" button.
//! * `GET /api/cache/entries` — the table, an HTMX fragment. The
//!   answer carries `Cache-Control: no-store`: it is a snapshot of
//!   the cache's contents.
//! * `POST /cache/purge` — the deletion. The scope and its target
//!   ride in the **query string** and the `_csrf` token in the body;
//!   the answer is the refreshed table, so the row that was deleted
//!   disappears without a full page reload.
//!
//! The cache answers through the [`pangolin_core::CacheAdmin`]
//! bridge the gateway installs on the [`App`]: the admin crate
//! cannot depend on `ngx` (that would pull pingora and the TLS stack
//! into the admin library), so the cache answers through a trait.
//!
//! CSRF is enforced globally in `lib.rs` for every POST, so this
//! module does not check it itself.

use std::collections::HashMap;
use std::sync::Arc;

use askama::Template;
use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::Full;
use pangolin_core::App;
use pangolin_core::cache::{CacheEntryQuery, CacheEntrySort, CachePurgeScope, CacheTier};

use crate::i18n::Lang;
use crate::routes::helpers::{internal_error_html, ok_html, ok_html_no_store, parse_form};
use crate::templates::{
    CacheCardView, CacheEntriesView, CacheEntryRow, CachePageTemplate, PageLink,
};

/// The response body of a POST.
type Resp = Response<Full<Bytes>>;

/// `GET /api/cache/card` — the cache card, as an HTMX fragment.
///
/// The card carries live counters, so the response says `no-store`: a
/// cached fragment would show the operator numbers that are already
/// stale.
///
/// The **CSRF token is substituted here**: the fragment carries the
/// "clear the cache" button, and the dashboard replaces the card with
/// this fragment every two seconds. An unsubstituted `__CSRF__` would
/// leave the button posting a placeholder, and every click would be
/// refused with a `403` two seconds after the page was loaded.
pub async fn api_card(app: &Arc<App>, csrf: &str, lang: Lang) -> http::Result<Resp> {
    let stats = app.cache_stats();
    let html = CacheCardView {
        cache_stats: stats,
        lang,
    }
    .render()
    .unwrap_or_default();
    ok_html_no_store(crate::render_with_csrf(html, csrf))
}

/// `POST /cache/clear` — drop every entry the cache holds.
///
/// The answer is JSON: the endpoint is a machine-facing action, and
/// the dashboard's button is an HTMX post that leaves the page alone
/// — the card's next poll shows the emptied counters.
///
/// A gateway that runs without a cache answers with `"cleared": false`
/// rather than an error: there was nothing to clear, and that is not
/// a failure.
pub async fn handle_clear(app: &Arc<App>) -> http::Result<Resp> {
    let had_cache = app.cache_admin.read().is_some();
    app.clear_cache().await;
    if had_cache {
        log::info!("cache: the cache was cleared by an operator");
    } else {
        log::warn!("cache: asked to clear the cache, but this gateway runs without one");
    }
    let stats = app.cache_stats();
    let body = serde_json::json!({
        "status": "ok",
        "cleared": had_cache,
        "stats": stats,
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
}

/// `GET /cache` — the catalog page.
///
/// The page renders the table server-side: the filters are a plain
/// GET form, so the operator's filters survive a reload and a shared
/// link (issue #418).
pub async fn render(app: &Arc<App>, csrf: &str, params: &[u8], lang: Lang) -> http::Result<Resp> {
    let query = query_from(params, "");
    let page = entries_page(app, &query).await;
    let cache_enabled = app.cache_admin.read().is_some();
    let html = match (CachePageTemplate {
        csrf_token: crate::safe_csrf(csrf),
        active_nav: "cache",
        lang,
        cache_enabled,
        filter_host: query.host.clone().unwrap_or_default(),
        filter_path: query.path.clone().unwrap_or_default(),
        filter_tier: tier_param(query.tier),
        filter_sort: sort_param(query.sort),
        page: page.clone(),
        rows: rows_for(app, &page, lang, &query),
        pages: page_links(&query, page.page_count, lang),
        filtered: query.host.is_some() || query.path.is_some() || query.tier.is_some(),
        total_size_display: pangolin_core::traffic::format_bytes(page.total_bytes),
    })
    .render()
    {
        Ok(html) => html,
        Err(e) => {
            log::error!("cache: the catalog page did not render: {e}");
            return internal_error_html(&e.to_string());
        }
    };
    // The assets and the CSRF placeholder are substituted. The
    // placeholder is replaced only where a template puts a token
    // (the hidden field of a form, the `hx-vals` of a button), so the
    // catalog's own labels cannot have the session's token written
    // into them (issue #418).
    ok_html(crate::render_with_assets_and_csrf(html, csrf))
}

/// `GET /api/cache/entries` — the catalog table, as an HTMX fragment.
///
/// The fragment is a snapshot of the cache's contents, so the answer
/// says `no-store`: a cached table would show the operator objects
/// that are already gone.
pub async fn api_entries(
    app: &Arc<App>,
    csrf: &str,
    params: &[u8],
    lang: Lang,
) -> http::Result<Resp> {
    let query = query_from(params, "");
    let page = entries_page(app, &query).await;
    let html = match entries_view(app, csrf, &page, &query, lang).render() {
        Ok(html) => html,
        Err(e) => {
            log::error!("cache: the catalog table did not render: {e}");
            return internal_error_html(&e.to_string());
        }
    };
    ok_html_no_store(crate::render_with_assets_and_csrf(html, csrf))
}

/// `POST /cache/purge` — drop the cached objects the scope names.
///
/// The scope and its target ride in the **query string**:
///
/// * `scope=entry` — `digest`
/// * `scope=path` — `host` and `path`
/// * `scope=site` — `site`, the site's name
///
/// The body's `_csrf` token is what the admin checks, and the
/// filters ride along under their own names, so the refreshed table
/// keeps the view the operator was looking at.
///
/// The answer is the refreshed table: the row that was deleted
/// disappears without a full page reload.
pub async fn handle_purge(
    app: &Arc<App>,
    csrf: &str,
    params: &[u8],
    lang: Lang,
) -> http::Result<Resp> {
    let scope = scope_from(app, &parse_form(params));
    let result = app.purge_cache(&scope).await;
    if result.removed > 0 {
        log::info!(
            "cache: an operator removed {} cached objects",
            result.removed
        );
    } else {
        log::info!("cache: an operator removed nothing");
    }
    // The refreshed table: the filters of the request survive the
    // deletion, so the operator lands on the view they asked for.
    let query = query_from(params, "filter_");
    let page = entries_page(app, &query).await;
    let html = match entries_view(app, csrf, &page, &query, lang).render() {
        Ok(html) => html,
        Err(e) => {
            log::error!("cache: the catalog table did not render: {e}");
            return internal_error_html(&e.to_string());
        }
    };
    ok_html_no_store(crate::render_with_assets_and_csrf(html, csrf))
}

/// The catalog table, as the fragment renders it.
///
/// The page, the fragment and the deletion's answer all show the same
/// table: one builder, three callers.
fn entries_view(
    app: &Arc<App>,
    csrf: &str,
    page: &pangolin_core::cache::CacheEntryPage,
    query: &CacheEntryQuery,
    lang: Lang,
) -> CacheEntriesView {
    CacheEntriesView {
        csrf_token: crate::safe_csrf(csrf),
        lang,
        cache_enabled: app.cache_admin.read().is_some(),
        filtered: query.host.is_some() || query.path.is_some() || query.tier.is_some(),
        page: page.clone(),
        rows: rows_for(app, page, lang, query),
        pages: page_links(query, page.page_count, lang),
        total_size_display: pangolin_core::traffic::format_bytes(page.total_bytes),
    }
}

/// The catalog, read on the blocking pool.
///
/// The scan walks both tiers' indexes: it is a short walk over the
/// entries, but a cache with a hundred thousand objects is a walk
/// that does not belong on the admin's async worker.
async fn entries_page(
    app: &Arc<App>,
    query: &CacheEntryQuery,
) -> pangolin_core::cache::CacheEntryPage {
    let app = Arc::clone(app);
    let query = query.clone();
    match tokio::task::spawn_blocking(move || app.cache_entries(&query)).await {
        Ok(page) => page,
        Err(e) => {
            log::warn!("cache: the catalog scan died: {e}");
            pangolin_core::cache::CacheEntryPage::default()
        }
    }
}

/// The query the catalog answers, read from the request's parameters.
///
/// The filters ride under a **prefix**: the GET links carry them
/// under their own names, and the deletion's URL carries them under
/// prefixed ones — the scope's own `host` and `path` would
/// otherwise collide with the filters.
fn query_from(params: &[u8], prefix: &str) -> CacheEntryQuery {
    let params = parse_form(params);
    CacheEntryQuery {
        host: param(&params, &format!("{prefix}host")),
        path: param(&params, &format!("{prefix}path")),
        tier: match param(&params, &format!("{prefix}tier")).as_deref() {
            Some("memory") => Some(CacheTier::Memory),
            Some("disk") => Some(CacheTier::Disk),
            _ => None,
        },
        sort: match param(&params, &format!("{prefix}sort")).as_deref() {
            Some("last_used") => CacheEntrySort::LastUsed,
            _ => CacheEntrySort::Size,
        },
        page: param(&params, &format!("{prefix}page"))
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0),
    }
}

/// The scope a deletion names, read from the request's parameters.
///
/// The **site** scope names the site's name; the admin resolves it to
/// the site's domain literals from the live routing index, the way
/// the log pages' site selector does (issue #418).
fn scope_from(app: &Arc<App>, params: &HashMap<String, String>) -> CachePurgeScope {
    match param(params, "scope").as_deref() {
        Some("path") => CachePurgeScope::Path {
            host: param(params, "host").unwrap_or_default(),
            path: param(params, "path").unwrap_or_default(),
        },
        Some("site") => CachePurgeScope::Site {
            domains: site_domains(app, &param(params, "site").unwrap_or_default()),
        },
        _ => CachePurgeScope::Entry {
            digest: param(params, "digest").unwrap_or_default(),
        },
    }
}

/// The domain literals of a site.
///
/// The index maps a domain literal to its owning site; grouping the
/// keys by site name yields the site → domains mapping the scope
/// needs. A site that is not in the index removes nothing.
fn site_domains(app: &Arc<App>, site: &str) -> Vec<String> {
    if site.is_empty() {
        return Vec::new();
    }
    let indexes = app.indexes.load_full();
    let mut domains: Vec<String> = indexes
        .domain
        .iter()
        .filter(|(_, owner)| owner.name == site)
        .map(|(domain, _)| domain.clone())
        .collect();
    domains.sort();
    domains
}

/// The rows of the catalog table.
///
/// The row knows the site that owns its host: the "delete this site"
/// action names the site, and the router's own lookup resolves the
/// host to it.
fn rows_for(
    app: &Arc<App>,
    page: &pangolin_core::cache::CacheEntryPage,
    lang: Lang,
    query: &CacheEntryQuery,
) -> Vec<CacheEntryRow> {
    let indexes = app.indexes.load_full();
    let now = chrono::Utc::now();
    page.entries
        .iter()
        .map(|entry| {
            let site = pangolin_core::index::lookup_site(&indexes, &entry.label.host)
                .map(|site| site.name.clone())
                .unwrap_or_default();
            let address = format!("{}{}", entry.label.host, entry.label.path);
            CacheEntryRow {
                digest: entry.digest.clone(),
                host: entry.label.host.clone(),
                path: entry.label.path.clone(),
                address: address.clone(),
                encoding: entry.label.encoding.clone(),
                in_memory: entry.in_memory,
                on_disk: entry.on_disk,
                is_primary: entry.is_primary,
                size: entry.size,
                size_display: pangolin_core::traffic::format_bytes(entry.size),
                age: age_display(entry.created, now, lang),
                fresh_until: timestamp_display(entry.fresh_until),
                hits: entry.hits,
                site: site.clone(),
                purge_entry_url: purge_url("entry", &[("digest", &entry.digest)], query),
                purge_path_url: purge_url(
                    "path",
                    &[("host", &entry.label.host), ("path", &entry.label.path)],
                    query,
                ),
                purge_site_url: purge_url("site", &[("site", &site)], query),
            }
        })
        .collect()
}

/// The pages the operator can pick.
///
/// The list is bounded: a cache with a thousand pages does not render
/// a thousand links, it renders the pages around the current one —
/// and the first and the last, so every page stays reachable
/// (issue #418).
fn page_links(query: &CacheEntryQuery, page_count: usize, lang: Lang) -> Vec<PageLink> {
    if page_count == 0 {
        return Vec::new();
    }
    let last = page_count - 1;
    let current = query.page.min(last);
    let mut links: Vec<PageLink> = Vec::new();
    // The first page: the operator must be able to go back to it.
    if current > 2 {
        links.push(page_link(query, 0, current, "1"));
    }
    // The previous page.
    if current > 0 {
        links.push(page_link(
            query,
            current - 1,
            current,
            &lang.t("cache.page_previous"),
        ));
    }
    // The window around the current page.
    let first = current.saturating_sub(2);
    let end = (current + 2).min(last);
    for number in first..=end {
        links.push(page_link(query, number, current, &(number + 1).to_string()));
    }
    // The next page.
    if current < last {
        links.push(page_link(
            query,
            current + 1,
            current,
            &lang.t("cache.page_next"),
        ));
    }
    // The last page.
    if current + 2 < last {
        links.push(page_link(query, last, current, &(last + 1).to_string()));
    }
    links
}

/// One link of the pagination.
fn page_link(query: &CacheEntryQuery, number: usize, current: usize, label: &str) -> PageLink {
    PageLink {
        number,
        current: number == current,
        href: page_href(query, number),
        label: label.to_string(),
    }
}

/// The link to one page of the catalog.
///
/// The filters ride along: the operator must not lose them by
/// turning the page.
fn page_href(query: &CacheEntryQuery, number: usize) -> String {
    // The page rides as the link's own parameter: the filters keep
    // theirs, and the page never rides twice.
    let mut filters = query.clone();
    filters.page = 0;
    let mut href = format!("/cache?{}", filter_query(&filters, ""));
    if number > 0 {
        href.push_str(&format!("&page={number}"));
    }
    href
}

/// The query string that keeps the filters.
///
/// The prefix lets the same filters ride in two places: the GET
/// links carry them under their own names, and the deletion's URL
/// carries them under prefixed ones — the scope's own `host` and
/// `path` would otherwise collide with the filters.
fn filter_query(query: &CacheEntryQuery, prefix: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(host) = query.host.as_ref().filter(|value| !value.is_empty()) {
        parts.push(format!("{prefix}host={}", urlencoding::encode(host)));
    }
    if let Some(path) = query.path.as_ref().filter(|value| !value.is_empty()) {
        parts.push(format!("{prefix}path={}", urlencoding::encode(path)));
    }
    if let Some(tier) = query.tier {
        parts.push(format!(
            "{prefix}tier={}",
            match tier {
                CacheTier::Memory => "memory",
                CacheTier::Disk => "disk",
            }
        ));
    }
    parts.push(format!(
        "{prefix}sort={}",
        match query.sort {
            CacheEntrySort::Size => "size",
            CacheEntrySort::LastUsed => "last_used",
        }
    ));
    if query.page > 0 {
        parts.push(format!("{prefix}page={}", query.page));
    }
    parts.join("&")
}

/// The URL a delete action posts to.
///
/// The scope and its target ride in the query string, percent-encoded
/// here: a path may hold any byte a URL may hold, and a raw value
/// would break the URL. The filters ride along, so the refreshed
/// table keeps the view the operator was looking at.
///
/// The body's CSRF token is what the admin checks: the admin reads it
/// from the body, never from the query string.
fn purge_url(scope: &str, target: &[(&str, &str)], query: &CacheEntryQuery) -> String {
    let mut parts: Vec<String> = vec![format!("scope={}", urlencoding::encode(scope))];
    for (name, value) in target {
        parts.push(format!("{name}={}", urlencoding::encode(value)));
    }
    let filters = filter_query(query, "filter_");
    if !filters.is_empty() {
        parts.push(filters);
    }
    format!("/cache/purge?{}", parts.join("&"))
}

/// The tier filter, as the form carries it.
fn tier_param(tier: Option<CacheTier>) -> String {
    match tier {
        Some(CacheTier::Memory) => "memory".to_string(),
        Some(CacheTier::Disk) => "disk".to_string(),
        None => String::new(),
    }
}

/// The sort order, as the form carries it.
fn sort_param(sort: CacheEntrySort) -> String {
    match sort {
        CacheEntrySort::Size => "size".to_string(),
        CacheEntrySort::LastUsed => "last_used".to_string(),
    }
}

/// A parameter, when it is there and not empty.
fn param(params: &HashMap<String, String>, key: &str) -> Option<String> {
    params
        .get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The age of an object, as the table shows it.
fn age_display(created: u64, now: chrono::DateTime<chrono::Utc>, lang: Lang) -> String {
    let Some(created) = chrono::DateTime::from_timestamp(created as i64, 0) else {
        return String::new();
    };
    crate::templates::relative_time(created, now, lang)
}

/// A timestamp, as the table shows it.
fn timestamp_display(seconds: u64) -> String {
    chrono::DateTime::from_timestamp(seconds as i64, 0)
        .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
