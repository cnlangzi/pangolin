//! The edge cache's statistics card and its catalog (issue #418).
//!
//! The card is a fragment rather than a page: it lives on the
//! dashboard and is refreshed through HTMX, so the operator watches
//! the hit rate move without reloading.
//!
//! The catalog is the opposite: a **page** with a table, and the
//! table is a fragment of its own, so a deletion can replace it in
//! place.

use askama::Template;

use crate::i18n::Lang;
use pangolin_core::CacheStats;
use pangolin_core::cache::CacheEntryPage;

/// The cache card — the counters and the "clear the cache" button.
///
/// The counters come straight from the cache's atomics: there is no
/// publishing thread and no snapshot to wait for, so the numbers are
/// the numbers as of the moment the card was rendered.
#[derive(Template)]
#[template(path = "views/dashboard/_cache.html")]
pub struct CacheCardView {
    /// The cache's counters.
    ///
    /// The name matches the dashboard page's field, so the same
    /// fragment serves both surfaces.
    pub cache_stats: CacheStats,
    /// The interface language this card is rendered in.
    pub lang: Lang,
}

/// One row of the catalog table.
///
/// A row is one **cached object**: the URL it was stored for, the
/// tier it sits in, how big it is, how old it is and how often it was
/// served (issue #418).
pub struct CacheEntryRow {
    /// The digest the object is stored under.
    pub digest: String,
    /// The host the object was stored for.
    pub host: String,
    /// The path the object was stored for.
    pub path: String,
    /// The object's address: the host and the path, the way the
    /// operator reads it.
    ///
    /// The confirmations name it: a table of a hundred rows must not
    /// offer a hundred identical "delete this?" questions.
    pub address: String,
    /// The encoding the object was stored for.
    pub encoding: String,
    /// Whether the memory tier holds the object.
    pub in_memory: bool,
    /// Whether the disk tier holds the object.
    pub on_disk: bool,
    /// Whether the object occupies its path's primary slot.
    pub is_primary: bool,
    /// The object's size in bytes.
    pub size: u64,
    /// The object's size, as the operator reads it.
    pub size_display: String,
    /// How old the object is.
    pub age: String,
    /// When the object stays fresh until.
    pub fresh_until: String,
    /// How often the object was served.
    pub hits: u64,
    /// The site that owns the object's host.
    ///
    /// Empty when the host belongs to no site: there is no site to
    /// delete then.
    pub site: String,
    /// The URL that deletes this one object.
    pub purge_entry_url: String,
    /// The URL that deletes this object's path, in every encoding.
    pub purge_path_url: String,
    /// The URL that deletes the site the object's host belongs to.
    pub purge_site_url: String,
}

/// One page of the pagination.
pub struct PageLink {
    /// The page's number — the first page is page 0.
    pub number: usize,
    /// Whether this is the page on screen.
    pub current: bool,
    /// The link to the page.
    pub href: String,
    /// The text the link shows.
    ///
    /// A page number for the pages themselves, "previous" and "next"
    /// for the two that turn the page.
    pub label: String,
}

/// The catalog page.
///
/// The page carries the filters the operator typed and the page of
/// the catalog they are looking at; the table itself is the
/// `views/cache/_entries.html` fragment, included here and
/// rendered on its own by `GET /api/cache/entries` (issue #418).
#[derive(Template)]
#[template(path = "pages/cache.html")]
pub struct CachePageTemplate {
    /// The session's CSRF token.
    pub csrf_token: String,
    /// The sidebar entry the page is.
    pub active_nav: &'static str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
    /// Whether the gateway runs with a cache.
    pub cache_enabled: bool,
    /// Whether the operator filtered the catalog.
    pub filtered: bool,
    /// The host filter the operator typed.
    pub filter_host: String,
    /// The path filter the operator typed.
    pub filter_path: String,
    /// The tier filter: empty, `memory` or `disk`.
    pub filter_tier: String,
    /// The sort order: `size` or `last_used`.
    pub filter_sort: String,
    /// The page of the catalog.
    pub page: CacheEntryPage,
    /// The rows of the page.
    pub rows: Vec<CacheEntryRow>,
    /// The pages the operator can pick.
    pub pages: Vec<PageLink>,
    /// The total size of the matched objects, as the operator reads
    /// it.
    pub total_size_display: String,
}

/// The catalog table.
///
/// The fragment carries the same fields as the page: the delete
/// buttons need the CSRF token, and the pagination needs the filters
/// (issue #418).
#[derive(Template)]
#[template(path = "views/cache/_entries.html")]
pub struct CacheEntriesView {
    /// The session's CSRF token.
    ///
    /// The token is a **field**, not a placeholder the page
    /// substitutes: the table renders the cache's own labels, and a
    /// path that carries the literal `__CSRF__` would have the
    /// session's token written into it (issue #418).
    pub csrf_token: String,
    /// The interface language the fragment is rendered in.
    pub lang: Lang,
    /// Whether the gateway runs with a cache.
    pub cache_enabled: bool,
    /// Whether the operator filtered the catalog.
    pub filtered: bool,
    /// The page of the catalog.
    pub page: CacheEntryPage,
    /// The rows of the page.
    pub rows: Vec<CacheEntryRow>,
    /// The pages the operator can pick.
    pub pages: Vec<PageLink>,
    /// The total size of the matched objects, as the operator reads
    /// it.
    pub total_size_display: String,
}
