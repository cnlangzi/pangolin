//! Logs page template — issue #73.
//!
//! Renders `/logs`, a real-time access log viewer. The page
//! itself contains no server-rendered log entries; the table is
//! populated client-side from the `/api/logs/stream` SSE endpoint
//! via `EventSource`. We only ship the shell + an empty table
//! body that the browser fills.
//!
//! Active-nav: `"logs"` (matches the base.html conditional that
//! highlights the corresponding link).
//!
//! ## `/logs/bots` (searchenginebots stage-2)
//!
//! [`BotLogsTemplate`] renders the bot-only live view at
//! `/logs/bots`. Unlike the generic access log page, this one
//! **server-renders** the top-N `(bot, host)` stats summary card
//! (so the dashboard shows useful state on first paint, before
//! the SSE arrives) and the recent entries table. The SSE stream
//! (`/api/logs/bots/stream`) appends live entries below the
//! server-rendered rows.
//!
//! [`BotLogsSummaryView`] renders the same summary region on its
//! own, for `GET /api/logs/bots/summary` — the page polls that
//! endpoint so the counters do not drift while it is open.
//!
//! ## `/logs/bots/history` (searchenginebots stage-3)
//!
//! [`BotLogsHistoryTemplate`] renders the historical JSONL
//! query view. The page is a full document on every request:
//! the filter form, date sidebar, and pagination are ordinary
//! GETs to `/logs/bots/history`, so a refresh always redraws
//! the sidebar against the date in the URL.
//!
//! [`BotLogsStatsTemplate`] is the sibling page at
//! `/logs/bots/stats`: one UTC file, exact host, bot and URL
//! rollups.
//!
//! ## `/logs/tun` (issue #293)
//!
//! [`TunLogsTemplate`] renders the tun log's live view: the requests
//! that went through a tun, the tunnel-layer failures with their
//! machine-readable classification, and the tunnel nodes coming and
//! going. The page is a static shell — the rows are pushed by the
//! browser's `EventSource('/api/logs/tun/stream')` connection.

use askama::Template;

use crate::i18n::Lang;
use chrono::NaiveDate;
use pangolin_core::access_log::AccessStatusCounts;
use pangolin_core::bot::BotVerificationHealth;
use pangolin_core::bot_log::BotLogEntry;
use pangolin_core::bot_stats::{BotStatsRow, BotStatsSummary};
use pangolin_core::events::AccessLogEntry;
use pangolin_core::referer_log::RefererLogEntry;
use pangolin_core::referer_stats::{RefererStatsRow, RefererStatsSummary};
use pangolin_core::supervisor::WriterHealth;

/// Sub-nav slot for the bot-log pages. The shared sub-nav
/// partial lights up the matching tab.
///
/// Values: `"live"` for `/logs/bots`, `"history"` for
/// `/logs/bots/history`, `"stats"` for `/logs/bots/stats`.
pub mod subnav {
    pub const LIVE: &str = "live";
    pub const HISTORY: &str = "history";
    pub const STATS: &str = "stats";
}

/// The placeholders of the saturation banner: the number of records
/// the in-memory pair table dropped and the cap it dropped them at.
///
/// Both pages render the same banner, so the placeholders live here
/// and not twice — the two texts must not drift apart.
///
/// Both values are numbers, so they are rendered as one type: the
/// template cannot spell the conversion. An array rather than a
/// `Vec`, because the banner is rendered on every page load and the
/// array needs no allocation.
fn saturation_placeholders(dropped: u64, cap: usize) -> [(&'static str, u64); 2] {
    [("n", dropped), ("cap", cap as u64)]
}

/// Full-page template for `GET /logs`.
///
/// Fields mirror the other page templates: `csrf_token` is empty
/// in the rendered output (no forms on this page), `active_nav`
/// lights up the Logs entry in the nav bar.
#[derive(Template)]
#[template(path = "pages/logs.html")]
pub struct LogsTemplate<'a> {
    /// CSRF token for the current session. Included for
    /// consistency with the other page templates; the page has
    /// no forms so it is never actually used in the rendered
    /// HTML.
    #[allow(dead_code)]
    pub csrf_token: String,
    /// Active-nav token. `"logs"` highlights the Logs nav link.
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
    /// The health of the access log's JSONL writer (issue #385).
    ///
    /// The page has to be able to tell "no traffic today" apart from
    /// "the writer is dead": the ring buffer, the SSE tail and the
    /// counters all keep working when the writer task is dead, and
    /// the JSONL file simply stops growing.
    pub writer: WriterHealth,
    /// Sub-nav token. Always [`subnav::LIVE`] for this template;
    /// the sub-nav strip links the three access-log views.
    pub active_subnav: &'a str,
}

/// Full-page template for `GET /logs/tun` (issue #293).
///
/// The tun log's live view: the requests that went through a tun, the
/// tunnel-layer failures with their machine-readable classification,
/// and the tunnel nodes coming and going.
///
/// The page has **no** server-side state: the rows arrive over the
/// `EventSource('/api/logs/tun/stream')` connection the browser opens
/// once the page loads, so the struct carries the standard three
/// fields only.
#[derive(Template)]
#[template(path = "pages/logs_tun.html")]
pub struct TunLogsTemplate<'a> {
    /// CSRF token for the current session. Same convention as
    /// [`LogsTemplate`]: not used in the rendered HTML (no forms).
    #[allow(dead_code)]
    pub csrf_token: String,
    /// Active-nav token. `"logs-tun"` highlights the Tun Log nav
    /// link.
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

/// Full-page template for `GET /logs/bots` (searchenginebots
/// stage-2 / live view).
///
/// Server-renders the top-N bot summary so the dashboard shows
/// meaningful state on first paint (before the SSE client-side
/// tail delivers recent entries). The empty-row placeholder at
/// the bottom of the recent table is replaced as soon as the
/// `EventSource('/api/logs/bots/stream')` connection starts
/// pushing frames.
///
/// `active_subnav` is `"live"` so the sub-nav bar in
/// [`pages/logs_bots.html`](askama::Template::render) highlights
/// the Live tab.
#[derive(Template)]
#[template(path = "pages/logs_bots.html")]
pub struct BotLogsTemplate<'a> {
    /// CSRF token for the current session. Same convention as
    /// [`LogsTemplate`]: not used in the rendered HTML (no forms).
    #[allow(dead_code)]
    pub csrf_token: String,
    /// Active-nav token. `"logs-bots"` highlights the Bots nav
    /// link (added in stage-2 to `base.html`).
    pub active_nav: &'a str,
    /// Sub-nav token. Always [`subnav::LIVE`] for this template;
    /// included as a field (rather than hard-coded in the
    /// template) so the conditional `{% if active_subnav == ... %}`
    /// matches the History page's pattern without a divergent
    /// branch.
    pub active_subnav: &'a str,
    /// Pre-rendered summary numbers (`unique_pairs`,
    /// `total_records`, `total_hits`, `dropped_unique_pairs`).
    pub summary: BotStatsSummary,
    /// Top-N rows by hit count, already sorted by
    /// `BotStats::top_n`.
    pub top_rows: Vec<BotStatsRow>,
    /// Health of the knownbots verification layer (issue #136).
    ///
    /// A bot whose IP list was never downloaded fails closed, so its
    /// traffic never reaches this page — the panel is what tells the
    /// operator "the crawler is real, our list is not".
    pub health: BotVerificationHealth,
    /// Health of the JSONL writer task (issue #219).
    ///
    /// The panel is the only place that tells "no crawler traffic
    /// today" apart from "the writer died": every other view of the
    /// side channel keeps working when the writer task is dead.
    ///
    /// `available` is always `true` here — the bot log is always on
    /// (issue #117) — and the field exists so the shared panel
    /// fragment can guard itself.
    pub writer: WriterHealth,
    /// The hard cap on the in-memory `(bot, host)` pair table
    /// (`pangolin_core::bot_stats::MAX_UNIQUE_PAIRS`).
    ///
    /// The saturation banner quotes it, so the number in the text is
    /// the number the code enforces — a bump of the constant shows up
    /// on the page without a translation change.
    pub stats_cap: usize,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

/// The polled summary region of `/logs/bots` — the three summary
/// cards, the saturation banner and the top-N `(bot, host)` table.
///
/// The page includes the same partial (`views/bots/_summary.html`),
/// and `GET /api/logs/bots/summary` renders it on its own: the page
/// polls that endpoint every 30 s so the counters behind the
/// region do not drift away from the truth while the operator
/// watches it.
///
/// The two renders must produce **byte-identical** markup, or the
/// swap would rearrange the region under the operator's eyes. That
/// is why this struct carries exactly the fields the partial reads
/// — `summary`, `top_rows`, `stats_cap` and `lang` — and why the
/// page and the endpoint share the one template file.
///
/// See docs/design/bot-log.md — "The summary region refreshes itself".
#[derive(Template)]
#[template(path = "views/bots/_summary.html")]
pub struct BotLogsSummaryView {
    /// The process-lifetime counters behind the cards.
    pub summary: BotStatsSummary,
    /// The top-N rows, hits descending.
    pub top_rows: Vec<BotStatsRow>,
    /// The hard cap on the in-memory `(bot, host)` pair table. The
    /// saturation banner quotes it, so the number in the text is the
    /// number the code enforces.
    pub stats_cap: usize,
    /// The interface language this fragment is rendered in.
    pub lang: Lang,
}

impl BotLogsSummaryView {
    /// The placeholders of the saturation banner. See
    /// [`saturation_placeholders`].
    pub fn saturation_args(&self) -> [(&'static str, u64); 2] {
        saturation_placeholders(self.summary.dropped_unique_pairs, self.stats_cap)
    }
}

impl BotLogsTemplate<'_> {
    /// The placeholders of the saturation banner. See
    /// [`saturation_placeholders`].
    pub fn saturation_args(&self) -> [(&'static str, u64); 2] {
        saturation_placeholders(self.summary.dropped_unique_pairs, self.stats_cap)
    }
}

/// Echo of the current filter form values, so the page can
/// re-populate the inputs on first paint (and the pagination
/// controls can preserve them across page navigation).
///
/// All fields are `String` so an empty form serialises as `""`
/// rather than `None`. Askama field access in templates uses
/// `filter.field` directly — keeping this struct flat avoids
/// a nested `{{ filter.bot_name }}` everywhere.
#[derive(Clone, Debug, Default)]
pub struct BotHistoryFilter {
    pub date: String,
    pub bot_name: String,
    pub host: String,
    pub path: String,
    pub status: String,
    pub method: String,
    pub client_ip: String,
}

/// Pagination metadata surfaced next to the table ("Showing
/// 1-200 of 1,234 entries · page 1 / 7") and embedded in the
/// pagination control's hidden inputs.
///
/// `prev_url` / `next_url` are pre-computed by
/// [`crate::routes::logs::build_history_page`] so the template
/// doesn't need to construct query strings (askama method calls
/// can't take additional arguments). `None` means "no button
/// rendered for that direction".
///
/// Each URL is a full `/logs/bots/history` GET with the current
/// filters baked in. Following it reloads the whole page,
/// including the date sidebar.
#[derive(Clone, Debug, Default)]
pub struct BotHistorySummary {
    /// Total entries after filtering (== before pagination).
    pub total_after_filter: usize,
    /// 1-based current page.
    pub page: usize,
    /// Page size in rows.
    pub page_size: usize,
    /// Total pages. `0` when the filter matches no rows so the
    /// UI can show "no matches" instead of a 0/0 fraction.
    pub total_pages: usize,
    /// Size of the source JSONL file in bytes. Shown in the
    /// date sidebar; `0` when the file doesn't exist.
    pub file_bytes: u64,
    /// Page-route URL for `page - 1` (e.g.
    /// `/logs/bots/history?...&page=N`), with all current
    /// filter values baked in. `None` when already on page 1.
    /// Used for Prev/Next `<a href=...>`.
    pub prev_url: Option<String>,
    /// Page-route URL for `page + 1`, with all current filter
    /// values baked in. `None` when already on the last page.
    /// Used for Prev/Next `<a href=...>`.
    pub next_url: Option<String>,
    /// Human-readable error message when the query failed (file
    /// read error, spawn_blocking panic, etc.). `None` on
    /// success. The template renders this as a red banner above
    /// the table so the operator can distinguish "no data" from
    /// "query crashed".
    pub error: Option<String>,
}

impl BotHistorySummary {
    /// 1-based start row of the current page (clamped to 0 when
    /// the page is past the end or there are no matches).
    pub fn start_row(&self) -> usize {
        if self.total_after_filter == 0 {
            return 0;
        }
        (self.page - 1) * self.page_size + 1
    }

    /// 1-based end row of the current page (clamped to the
    /// total when the page is partial).
    pub fn end_row(&self) -> usize {
        if self.total_after_filter == 0 {
            return 0;
        }
        let end = self.page * self.page_size;
        end.min(self.total_after_filter)
    }

    /// Human-readable file size, e.g. `"3.2 MB"`. Used by the
    /// summary line so an operator can spot a 50 MB day at a
    /// glance. Returns `"0 B"` for an empty / missing file —
    /// matches the page-wide convention of "0 == no data".
    pub fn file_size_human(&self) -> String {
        format_bytes(self.file_bytes)
    }
}

/// Format a byte count as e.g. `"3.2 MB"`. Used by the history
/// summary; could be reused by the certs page (which has the
/// same need) but kept private until a second caller appears
/// (premature public surface = noise).
fn format_bytes(n: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        // Bytes — never fractional.
        format!("{} B", n)
    } else if v >= 100.0 {
        format!("{:.0} {}", v, UNITS[i])
    } else if v >= 10.0 {
        format!("{:.1} {}", v, UNITS[i])
    } else {
        format!("{:.2} {}", v, UNITS[i])
    }
}

/// Full-page template for `GET /logs/bots/history` (stage-3).
///
/// The page handler reads the day's JSONL, applies the filters,
/// paginates, and ships the result inline — the page renders in
/// one round-trip with no client-side SSE / JS dependency.
///
/// Filter changes, date clicks, and pagination are full-page
/// GETs. The date sidebar is rebuilt on each response, so the
/// highlighted day and the links' query strings match the URL.
#[derive(Template)]
#[template(path = "pages/logs_bots_history.html")]
pub struct BotLogsHistoryTemplate<'a> {
    #[allow(dead_code)]
    pub csrf_token: String,
    /// Top-level nav. Same `"logs-bots"` token as the live page so
    /// the Bots entry stays highlighted across both sub-tabs.
    pub active_nav: &'a str,
    /// Sub-nav token. [`subnav::HISTORY`].
    pub active_subnav: &'a str,
    /// One link per JSONL file, newest first. `href` already
    /// carries the current filters with that file's date, so a
    /// click reloads the page without dropping host or bot.
    pub date_links: Vec<BotHistoryDateLink>,
    /// Current filter values (echoed back into the form inputs).
    pub filter: BotHistoryFilter,
    /// Pagination summary.
    pub summary: BotHistorySummary,
    /// Entries for the current page, newest-first.
    pub entries: Vec<BotLogEntry>,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

/// Full-page template for `GET /logs/bots/stats`.
///
/// The sidebar picks one UTC file. The page then breaks that file
/// into bots and paths. A path row's entries link jumps to History.
#[derive(Template)]
#[template(path = "pages/logs_bots_stats.html")]
pub struct BotLogsStatsTemplate<'a> {
    #[allow(dead_code)]
    pub csrf_token: String,
    pub active_nav: &'a str,
    /// Sub-nav token. [`subnav::STATS`].
    pub active_subnav: &'a str,
    /// One link per JSONL file. Href stays on `/logs/bots/stats`
    /// and keeps the selected host and bot.
    pub date_links: Vec<BotHistoryDateLink>,
    pub filter: BotHistoryFilter,
    pub stats: BotHistoryStatsPage,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

/// One UTC log file in the history date sidebar.
#[derive(Clone, Debug)]
pub struct BotHistoryDateLink {
    pub date: NaiveDate,
    /// Full-page URL for this file on the page that owns the sidebar.
    pub href: String,
    /// `true` when this file is the one the page is showing.
    pub active: bool,
}

/// One host inside the selected UTC file, with the link that selects it.
#[derive(Clone, Debug)]
pub struct BotStatsHostRow {
    pub host: String,
    pub hits: u64,
    pub distinct_bots: usize,
    pub page_url: String,
}

/// One bot in the selected file, optionally narrowed to one host.
#[derive(Clone, Debug)]
pub struct BotStatsBotRow {
    pub bot_name: String,
    pub bot_vendor: String,
    pub hits: u64,
    pub unique_urls: usize,
    pub last_status: u16,
    pub last_seen: String,
    pub selected: bool,
    /// Opens this bot's path list.
    pub page_url: String,
    /// Raw History rows for this bot. On a path drill, `path` is included.
    pub entries_url: String,
}

/// One path in the selected file, with every bot that hit it.
#[derive(Clone, Debug)]
pub struct BotStatsUrlRow {
    pub host: String,
    /// Single bot when the row belongs to one bot; empty when several share the path.
    pub bot_name: String,
    /// `"googlebot 2 · bingbot 1"`, hits descending.
    pub bots_label: String,
    pub path: String,
    pub hits: u64,
    pub last_status: u16,
    /// Summary row: crawl file or a non-200 last status.
    pub attention: bool,
    /// Opens the bots that hit this path.
    pub page_url: String,
    /// Raw History rows for this path.
    pub entries_url: String,
}

/// The bot the summary leads with. Googlebot when it crawled
/// this host today, otherwise the bot with the most hits.
#[derive(Clone, Debug, Default)]
pub struct BotStatsFocus {
    pub bot_name: String,
    pub hits: u64,
    pub unique_urls: usize,
    pub last_status: u16,
}

/// `/robots.txt` or `/sitemap.xml` on the selected host today.
#[derive(Clone, Debug, Default)]
pub struct BotStatsSeoFile {
    pub path: String,
    pub seen: bool,
    pub last_status: u16,
    pub page_url: String,
}

/// Stats panel for one UTC log file.
///
/// The file name is the date. With neither bot nor path set, the
/// page shows both summary tables. A bot opens that bot's paths.
/// A path opens the bots that hit it, with hits counted on that
/// path only.
#[derive(Clone, Debug, Default)]
pub struct BotHistoryStatsPage {
    pub hosts: Vec<BotStatsHostRow>,
    pub bots: Vec<BotStatsBotRow>,
    /// Healthy paths on the summary. On a bot drill, every path,
    /// non-200 first.
    pub urls: Vec<BotStatsUrlRow>,
    /// Crawl files and non-200 paths. Empty on a drill page.
    pub attention: Vec<BotStatsUrlRow>,
    pub url_total: usize,
    /// Healthy paths before the display limit.
    pub healthy_total: usize,
    pub paths_404: usize,
    pub paths_301: usize,
    pub paths_5xx: usize,
    pub focus: BotStatsFocus,
    pub robots: BotStatsSeoFile,
    pub sitemap: BotStatsSeoFile,
    pub urls_capped: bool,
    pub file_bytes: u64,
    /// Stats URL for this file with the host filter cleared.
    pub clear_host_page_url: String,
    /// Both summary tables for this file and host.
    pub summary_page_url: String,
    /// One step above the current drill.
    pub back_url: String,
    /// `Back to blog.example.com`, `Back to googlebot`, or `Back to /x`.
    pub back_label: String,
    pub error: Option<String>,
}

impl BotHistoryStatsPage {
    /// Same byte buckets as [`BotHistorySummary::file_size_human`].
    pub fn file_size_human(&self) -> String {
        format_bytes(self.file_bytes)
    }
}

// ── Referer log pages (inbound external referrals) ───────────────

/// Sub-nav slot for the referer-log pages. The shared sub-nav
/// partial lights up the matching tab.
///
/// Values: `"live"` for `/logs/referers`, `"history"` for
/// `/logs/referers/history`, `"stats"` for `/logs/referers/stats`.
pub mod referer_subnav {
    pub const LIVE: &str = "live";
    pub const HISTORY: &str = "history";
    pub const STATS: &str = "stats";
}

/// One site in the site selector.
///
/// The site — not the hostname — is the unit of the analysis: a
/// referral from `www.example.com` to `example.com` is internal to
/// the site that owns both domains, and a request for
/// `x.example.com` belongs to the site that owns the wildcard. The
/// selector therefore scopes the view to a *set* of domains, not to
/// one host.
#[derive(Clone, Debug)]
pub struct SiteOption {
    /// The site's name (the `sites.name` column).
    pub name: String,
    /// `true` when this site is the selected one.
    pub selected: bool,
    /// The site's configured domains — exact FQDNs and wildcard
    /// literals. Rendered as a hint under the selector and used by
    /// the live page's client-side filter.
    pub domains: Vec<String>,
}

/// Echo of the current referer filter form values.
#[derive(Clone, Debug, Default)]
pub struct RefererHistoryFilter {
    pub date: String,
    /// The selected site. Empty means "every site".
    pub site: String,
    pub referer_host: String,
    pub host: String,
    pub path: String,
    pub status: String,
    pub method: String,
    pub client_ip: String,
}

/// Pagination metadata for the referer history page — same shape as
/// [`BotHistorySummary`], kept separate so the two pages can evolve
/// independently.
#[derive(Clone, Debug, Default)]
pub struct RefererHistorySummary {
    pub total_after_filter: usize,
    pub page: usize,
    pub page_size: usize,
    pub total_pages: usize,
    pub file_bytes: u64,
    pub prev_url: Option<String>,
    pub next_url: Option<String>,
    pub error: Option<String>,
}

impl RefererHistorySummary {
    /// 1-based start row of the current page (clamped to 0 when the
    /// page is past the end or there are no matches).
    pub fn start_row(&self) -> usize {
        if self.total_after_filter == 0 {
            return 0;
        }
        (self.page - 1) * self.page_size + 1
    }

    /// 1-based end row of the current page.
    pub fn end_row(&self) -> usize {
        if self.total_after_filter == 0 {
            return 0;
        }
        let end = self.page * self.page_size;
        end.min(self.total_after_filter)
    }

    /// Human-readable file size, e.g. `"3.2 MB"`.
    pub fn file_size_human(&self) -> String {
        format_bytes(self.file_bytes)
    }
}

/// One UTC log file in the referer history date sidebar.
#[derive(Clone, Debug)]
pub struct RefererHistoryDateLink {
    pub date: NaiveDate,
    /// Full-page URL for this file on the page that owns the sidebar.
    pub href: String,
    /// `true` when this file is the one the page is showing.
    pub active: bool,
}

/// One referrer host in the selected day, with its landing paths.
#[derive(Clone, Debug)]
pub struct RefererStatsHostRow {
    /// Lowercased hostname of the external referrer.
    pub referer_host: String,
    /// Number of referral hits.
    pub hits: u64,
    /// Number of distinct visitor IPs behind this referrer.
    pub distinct_client_ips: usize,
    /// Landing paths this referrer delivered, hits descending.
    pub paths: Vec<RefererStatsPathRow>,
    /// Most-recent hit for this referrer.
    pub last_seen: String,
}

/// One landing path in the selected day.
#[derive(Clone, Debug)]
pub struct RefererStatsPathRow {
    pub path: String,
    pub hits: u64,
    pub last_seen: String,
}

/// Stats panel for one UTC referer-log file.
///
/// One row per referrer host: hit count, distinct visitor IPs, the
/// landing paths it delivered and the last time it was seen.
#[derive(Clone, Debug, Default)]
pub struct RefererHistoryStatsPage {
    /// Referrer hosts, hits descending.
    pub hosts: Vec<RefererStatsHostRow>,
    /// Landing paths across all referrers, hits descending. Truncated
    /// to the display limit.
    pub paths: Vec<RefererStatsPathRow>,
    /// Distinct landing paths before the display limit.
    pub path_total: usize,
    pub total_hits: u64,
    pub distinct_referer_hosts: usize,
    pub distinct_client_ips: usize,
    /// `true` when new paths were dropped past the internal cap.
    pub paths_capped: bool,
    pub file_bytes: u64,
    pub error: Option<String>,
}

impl RefererHistoryStatsPage {
    /// Same byte buckets as [`RefererHistorySummary::file_size_human`].
    pub fn file_size_human(&self) -> String {
        format_bytes(self.file_bytes)
    }
}

/// Full-page template for `GET /logs/referers` (live view).
///
/// Server-renders the top-N `(referer_host, host)` summary so the
/// page shows useful state on first paint, before the SSE
/// client-side tail delivers recent rows.
#[derive(Template)]
#[template(path = "pages/logs_referers.html")]
pub struct RefererLogsTemplate<'a> {
    /// CSRF token for the current session. Same convention as
    /// [`LogsTemplate`]: not used in the rendered HTML (no forms).
    #[allow(dead_code)]
    pub csrf_token: String,
    /// Active-nav token. `"logs-referers"` highlights the Referers
    /// nav link.
    pub active_nav: &'a str,
    /// Sub-nav token. Always [`referer_subnav::LIVE`].
    pub active_subnav: &'a str,
    /// Pre-rendered summary numbers.
    pub summary: RefererStatsSummary,
    /// Top-N rows by hit count, already scoped to the selected site.
    pub top_rows: Vec<RefererStatsRow>,
    /// The site selector.
    pub sites: Vec<SiteOption>,
    /// Current filter values — the live page only uses `site`, but
    /// the shared site-selector partial reads `filter.site`, so the
    /// struct is the same one the history / stats pages use.
    pub filter: RefererHistoryFilter,
    /// The selected site's domain literals — handed to the live
    /// tail's client-side filter.
    pub site_domains: Vec<String>,
    /// `true` when a site is selected, so the live tail's
    /// client-side filter scopes its rows. `false` ⇒ "All sites".
    ///
    /// Separate from `site_domains.is_empty()`: a `?site=` naming a
    /// site that does not exist resolves to an empty domain list,
    /// but the scope is still *on* — the page then shows no rows
    /// rather than every site's rows.
    pub site_scoped: bool,
    /// Health of the JSONL writer task (issue #219).
    ///
    /// The referer log is always on (issue #227), so `available` is
    /// `true` — the page always shows the writer's status.
    pub writer: WriterHealth,
    /// The hard cap on the in-memory `(referer_host, host)` pair
    /// table (`pangolin_core::referer_stats::MAX_UNIQUE_PAIRS`).
    ///
    /// The saturation banner quotes it, so the number in the text is
    /// the number the code enforces — a bump of the constant shows up
    /// on the page without a translation change.
    pub stats_cap: usize,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

impl RefererLogsTemplate<'_> {
    /// The placeholders of the saturation banner. See
    /// [`saturation_placeholders`].
    pub fn saturation_args(&self) -> [(&'static str, u64); 2] {
        saturation_placeholders(self.summary.dropped_unique_pairs, self.stats_cap)
    }

    /// The selected site's domain literals as a space-separated
    /// list, for the live table's `data-site-domains` attribute.
    ///
    /// A domain literal never contains a space, so the separator is
    /// unambiguous. An empty list means "all sites" — no filtering.
    pub fn site_domains_attr(&self) -> String {
        self.site_domains.join(" ")
    }

    /// The site scope for the summary poll's URL, percent-encoded.
    ///
    /// The poll has to carry the scope explicitly: htmx does not
    /// inherit the page's query string, and the site selector is a
    /// sibling form rather than an ancestor of the polled region. A
    /// raw site name would break the query string on a `&` and widen
    /// the operator's view to "all sites", so the value is encoded
    /// here and decoded by the endpoint.
    pub fn site_scope_query(&self) -> String {
        urlencoding::encode(&self.filter.site).into_owned()
    }
}

/// The polled summary region of `/logs/referers`
/// (`GET /api/logs/referers/summary`).
///
/// Renders the same partial the live page inlines, so the swapped-in
/// markup is byte-for-byte the markup the page shipped. The struct
/// carries only what the partial reads — the counters, the top-N
/// rows, the cap the saturation banner quotes and the language — so
/// the two renders cannot drift apart.
#[derive(Template)]
#[template(path = "views/referers/_summary.html")]
pub struct RefererLogsSummaryView {
    /// The scoped counters.
    pub summary: RefererStatsSummary,
    /// The scoped top-N rows, already truncated to `REFERRER_TOP_N`.
    pub top_rows: Vec<RefererStatsRow>,
    /// The hard cap on the in-memory `(referer_host, host)` pair
    /// table — the saturation banner quotes it.
    pub stats_cap: usize,
    /// The interface language this fragment is rendered in.
    pub lang: Lang,
}

impl RefererLogsSummaryView {
    /// The placeholders of the saturation banner — the same helper
    /// the live page uses, so the two renders quote the same numbers.
    pub fn saturation_args(&self) -> [(&'static str, u64); 2] {
        saturation_placeholders(self.summary.dropped_unique_pairs, self.stats_cap)
    }
}

/// Full-page template for `GET /logs/referers/history`.
///
/// The page handler reads the day's JSONL, applies the filters,
/// paginates, and ships the result inline — the page renders in
/// one round-trip with no client-side SSE / JS dependency.
#[derive(Template)]
#[template(path = "pages/logs_referers_history.html")]
pub struct RefererLogsHistoryTemplate<'a> {
    #[allow(dead_code)]
    pub csrf_token: String,
    /// Top-level nav. Same `"logs-referers"` token as the live page.
    pub active_nav: &'a str,
    /// Sub-nav token. [`referer_subnav::HISTORY`].
    pub active_subnav: &'a str,
    /// One link per JSONL file, newest first.
    pub date_links: Vec<RefererHistoryDateLink>,
    /// The site selector.
    pub sites: Vec<SiteOption>,
    /// Current filter values (echoed back into the form inputs).
    pub filter: RefererHistoryFilter,
    /// Pagination summary.
    pub summary: RefererHistorySummary,
    /// Entries for the current page, newest-first.
    pub entries: Vec<RefererLogEntry>,
    /// Link to the same day's rollup on the stats page, with every
    /// current filter (including the site scope) carried over.
    pub stats_url: String,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

/// Full-page template for `GET /logs/referers/stats`.
///
/// The sidebar picks one UTC file; the page then breaks that file
/// into referrer hosts and their landing paths.
#[derive(Template)]
#[template(path = "pages/logs_referers_stats.html")]
pub struct RefererLogsStatsTemplate<'a> {
    #[allow(dead_code)]
    pub csrf_token: String,
    pub active_nav: &'a str,
    /// Sub-nav token. [`referer_subnav::STATS`].
    pub active_subnav: &'a str,
    /// One link per JSONL file.
    pub date_links: Vec<RefererHistoryDateLink>,
    /// The site selector.
    pub sites: Vec<SiteOption>,
    pub filter: RefererHistoryFilter,
    pub stats: RefererHistoryStatsPage,
    /// Link to the same day's raw rows on the history page, with every
    /// current filter (including the site scope) carried over.
    pub history_url: String,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

impl RefererLogsStatsTemplate<'_> {
    /// The filters the stats rollup applies but the stats form does
    /// not expose as visible inputs, as `(name, value)` pairs.
    ///
    /// The form carries them as hidden inputs so its "Apply" button
    /// does not silently drop a filter the operator set through the
    /// URL (or through the date sidebar, which keeps them).
    pub fn carried_filters(&self) -> Vec<(&'static str, &str)> {
        vec![
            ("referer_host", &self.filter.referer_host),
            ("host", &self.filter.host),
            ("path", &self.filter.path),
            ("status", &self.filter.status),
            ("method", &self.filter.method),
            ("client_ip", &self.filter.client_ip),
        ]
    }
}

// ── Access log pages (the per-day JSONL archive) ─────────────────────
//
// The access log's live view is the oldest of the three side
// channels, and it is the only one whose live page sits at the
// channel's own URL (`/logs`). The two new pages hang off it
// through the same `Live | History | Stats` strip the bot and the
// referer logs use.

/// Echo of the current access-history filter form values.
#[derive(Clone, Debug, Default)]
pub struct AccessHistoryFilter {
    pub date: String,
    /// The selected site. Empty means "every site".
    pub site: String,
    pub host: String,
    pub path: String,
    pub status: String,
    pub method: String,
    pub client_ip: String,
    pub user_agent: String,
    /// `true` when `host` / `path` match by equality instead of by
    /// substring. The stats page's drill-down links set it; the
    /// filter form round-trips it, so an operator who edits one
    /// field does not silently widen the other.
    pub exact: bool,
}

/// Pagination metadata for the access history page — same shape as
/// [`RefererHistorySummary`], kept separate so the two pages can
/// evolve independently.
#[derive(Clone, Debug, Default)]
pub struct AccessHistorySummary {
    pub total_after_filter: usize,
    pub page: usize,
    pub page_size: usize,
    pub total_pages: usize,
    pub file_bytes: u64,
    pub prev_url: Option<String>,
    pub next_url: Option<String>,
    /// The technical detail of a failed read (the OS error text).
    /// `None` on success.
    pub error_detail: Option<String>,
    /// `true` when the blocking read panicked. The message is
    /// catalog-backed; the panic itself goes to the server log.
    pub error_internal: bool,
}

impl AccessHistorySummary {
    /// Did the query fail? The banner says so; the summary line and
    /// the empty state stay quiet, so a failed read never reads as
    /// "this day had no traffic".
    pub fn has_error(&self) -> bool {
        self.error_detail.is_some() || self.error_internal
    }
}

impl AccessHistorySummary {
    /// 1-based start row of the current page (clamped to 0 when the
    /// page is past the end or there are no matches).
    pub fn start_row(&self) -> usize {
        if self.total_after_filter == 0 {
            return 0;
        }
        (self.page - 1) * self.page_size + 1
    }

    /// 1-based end row of the current page.
    pub fn end_row(&self) -> usize {
        if self.total_after_filter == 0 {
            return 0;
        }
        let end = self.page * self.page_size;
        end.min(self.total_after_filter)
    }

    /// Human-readable file size, e.g. `"3.2 MB"`.
    pub fn file_size_human(&self) -> String {
        format_bytes(self.file_bytes)
    }
}

/// One UTC log file in the access history date sidebar.
#[derive(Clone, Debug)]
pub struct AccessHistoryDateLink {
    pub date: NaiveDate,
    /// Full-page URL for this file on the page that owns the sidebar.
    pub href: String,
    /// `true` when this file is the one the page is showing.
    pub active: bool,
}

/// One host in the selected day, with the paths it served.
#[derive(Clone, Debug)]
pub struct AccessStatsHostRow {
    /// The host the request targeted.
    pub host: String,
    /// Number of requests for this host.
    pub hits: u64,
    /// Number of distinct visitor IPs behind this host.
    pub distinct_client_ips: usize,
    /// The paths this host served, hits descending. Capped for
    /// display — see [`Self::paths_total`].
    pub paths: Vec<AccessStatsPathRow>,
    /// How many distinct paths the host served. Larger than
    /// `paths.len()` when the list was truncated for display.
    pub paths_total: usize,
    /// The status-code families of this host's rows.
    pub status_counts: AccessStatusCounts,
    /// Most-recent request for this host.
    pub last_seen: String,
    /// The status of the most-recent request.
    pub last_status: u16,
}

impl AccessStatsHostRow {
    /// How many of the host's paths the list does not show.
    pub fn paths_hidden(&self) -> usize {
        self.paths_total.saturating_sub(self.paths.len())
    }
}

/// One path in the selected day.
#[derive(Clone, Debug)]
pub struct AccessStatsPathRow {
    pub path: String,
    /// Number of requests for this path.
    pub hits: u64,
    /// Number of distinct visitor IPs behind this path.
    pub distinct_client_ips: usize,
    /// The status-code families of this path's rows.
    pub status_counts: AccessStatusCounts,
    /// Most-recent request for this path.
    pub last_seen: String,
    /// The status of the most-recent request.
    pub last_status: u16,
    /// Opens the raw rows of this path on the history page.
    pub entries_url: String,
}

/// Stats panel for one UTC access-log file.
///
/// One row per host: hit count, distinct visitor IPs, the paths it
/// served, the status-code families and the last time it was seen.
/// The path table below aggregates the paths across every host.
#[derive(Clone, Debug, Default)]
pub struct AccessHistoryStatsPage {
    /// Hosts, hits descending.
    pub hosts: Vec<AccessStatsHostRow>,
    /// Paths across all hosts, hits descending. Truncated to the
    /// display limit.
    pub paths: Vec<AccessStatsPathRow>,
    /// Distinct paths before the display limit.
    pub path_total: usize,
    pub total_hits: u64,
    pub distinct_hosts: usize,
    pub distinct_client_ips: usize,
    /// `true` when new paths were dropped past the internal cap.
    pub paths_capped: bool,
    /// `true` when a visitor count stopped at its cap.
    pub clients_capped: bool,
    /// `true` when new hosts were dropped past the internal cap.
    pub hosts_capped: bool,
    pub file_bytes: u64,
    /// The technical detail of a failed read (the OS error text).
    /// `None` on success.
    pub error_detail: Option<String>,
    /// `true` when the blocking read panicked.
    pub error_internal: bool,
}

impl AccessHistoryStatsPage {
    /// Same byte buckets as [`AccessHistorySummary::file_size_human`].
    pub fn file_size_human(&self) -> String {
        format_bytes(self.file_bytes)
    }

    /// Did the query fail? See [`AccessHistorySummary::has_error`].
    pub fn has_error(&self) -> bool {
        self.error_detail.is_some() || self.error_internal
    }
}

/// Full-page template for `GET /logs/access/history`.
///
/// The page handler reads the day's JSONL, applies the filters,
/// paginates, and ships the result inline — the page renders in one
/// round-trip with no client-side SSE / JS dependency.
#[derive(Template)]
#[template(path = "pages/logs_access_history.html")]
pub struct AccessLogsHistoryTemplate<'a> {
    #[allow(dead_code)]
    pub csrf_token: String,
    /// Top-level nav. The same `"logs"` token as the live page.
    pub active_nav: &'a str,
    /// Sub-nav token. [`subnav::HISTORY`].
    pub active_subnav: &'a str,
    /// Where the shared filter form submits to.
    pub filter_action: &'a str,
    /// Where the shared filter form's "reset" link goes.
    pub filter_reset: &'a str,
    /// One link per JSONL file, newest first.
    pub date_links: Vec<AccessHistoryDateLink>,
    /// The site selector.
    pub sites: Vec<SiteOption>,
    /// Current filter values (echoed back into the form inputs).
    pub filter: AccessHistoryFilter,
    /// Pagination summary.
    pub summary: AccessHistorySummary,
    /// Entries for the current page, newest-first.
    pub entries: Vec<AccessLogEntry>,
    /// Link to the same day's rollup on the stats page, with every
    /// current filter (including the site scope) carried over.
    pub stats_url: String,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

/// Full-page template for `GET /logs/access/stats`.
///
/// The sidebar picks one UTC file; the page then breaks that file
/// into hosts and paths.
#[derive(Template)]
#[template(path = "pages/logs_access_stats.html")]
pub struct AccessLogsStatsTemplate<'a> {
    #[allow(dead_code)]
    pub csrf_token: String,
    pub active_nav: &'a str,
    /// Sub-nav token. [`subnav::STATS`].
    pub active_subnav: &'a str,
    /// Where the shared filter form submits to.
    pub filter_action: &'a str,
    /// Where the shared filter form's "reset" link goes.
    pub filter_reset: &'a str,
    /// One link per JSONL file.
    pub date_links: Vec<AccessHistoryDateLink>,
    /// The site selector.
    pub sites: Vec<SiteOption>,
    pub filter: AccessHistoryFilter,
    pub stats: AccessHistoryStatsPage,
    /// Link to the same day's raw rows on the history page, with every
    /// current filter (including the site scope) carried over.
    pub history_url: String,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}
