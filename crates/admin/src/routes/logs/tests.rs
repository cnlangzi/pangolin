use super::*;
use chrono::Utc;
use pangolin_core::BotLogConfig;
use pangolin_core::CertManager;
use pangolin_core::bot::{
    BotCategory, BotConfigError, BotIdentity, BotRefreshErrorKind, BotVerificationHealth,
    BotVerificationState, BotVerificationStatus,
};
use pangolin_core::bot_log::BotLogEntry;
use pangolin_core::config::{Config, LogConfig};
use pangolin_core::events::AccessLogEntry;
use pangolin_core::supervisor::WriterHealth;
use std::sync::Arc;
use tempfile::TempDir;

/// Build a minimal `App` for the render regression tests.
/// Mirrors the helper in `tests/src/feat_tests.rs` so we
/// don't need a real SQLite path or certs on disk.
fn make_test_app() -> (TempDir, Arc<App>) {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let cfg = Config {
        log: LogConfig {
            bot: BotLogConfig {
                // Keep the knownbots cache inside the temp dir:
                // the verifier's IP lists must not leak between
                // tests (nor into the repo).
                cache_dir: dir.path().join("bot-cache"),
                ..BotLogConfig::default()
            },
            ..LogConfig::default()
        },
        ..Config::default()
    };
    let app = Arc::new(
        App::new(
            db_path.to_str().expect("db path utf8"),
            cfg,
            CertManager::default(),
        )
        .expect("App::new"),
    );
    (dir, app)
}

/// Drive one entry through the bot side-channel so
/// `bot_stats_top_n()` has something to render. Reuses
/// the helper that `BotLogEntry::from_access_log` and the
/// `detect_bot` rules already exercise.
fn record_one_googlebot(app: &App) {
    record_one_googlebot_on(app, "example.com");
}

/// [`record_one_googlebot`] on a named host — the pair table is
/// keyed by `(bot, host)`, so a test that wants many rows needs
/// many hosts.
fn record_one_googlebot_on(app: &App, host: &str) {
    let access = AccessLogEntry {
        timestamp: Utc::now(),
        method: "GET".into(),
        path: "/sitemap.xml".into(),
        host: host.into(),
        status: 200,
        duration_ms: 12,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "66.249.66.1".into(),
        user_agent: Some(
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)".into(),
        ),
        referer: None,
        cache_hit: None,
    };
    let bot = BotIdentity {
        name: "Googlebot".into(),
        vendor: "Google".into(),
        category: BotCategory::SearchEngine,
    };
    let bot_entry =
        BotLogEntry::from_access_log(&access, bot).expect("from_access_log on Googlebot UA");
    // Drive the same path `App::push_access_log` would —
    // bypass the broadcast fan-out (which needs a tokio
    // runtime) and just touch the sinks the render depends on.
    let bot_entry = std::sync::Arc::new(bot_entry);
    app.bot_log_recent.push(bot_entry.clone());
    app.bot_stats.record(&bot_entry);
}

#[tokio::test]
async fn render_bots_with_empty_stats_returns_valid_html() {
    let (_dir, app) = make_test_app();
    let resp = render_bots(&app, "csrf-token", Lang::En)
        .await
        .expect("render_bots should succeed with empty stats");
    assert_eq!(resp.status(), http::StatusCode::OK);

    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("collect body")
        .to_bytes();
    let html = String::from_utf8(body.to_vec()).expect("utf-8");
    // Page shell always renders — even with zero bot traffic.
    assert!(html.contains("Bot logs"), "page title missing: {html}");
    assert!(
        html.contains("<title>Bot logs"),
        "base.html layout not applied: {html}"
    );
    // The log pages hang under the app bar's Logs group, and the
    // group names them by their own title keys (issue #413).
    assert!(
        html.contains("Bot logs</a>"),
        "nav Bot logs link missing: {html}"
    );
    // CSRF / asset placeholders substituted (per docs/admin/template-guide.md).
    assert!(
        !html.contains("__CSRF__"),
        "csrf placeholder leaked: {html}"
    );
    // Empty-state hint visible.
    assert!(
        html.contains("Waiting for bot traffic"),
        "empty placeholder missing: {html}"
    );
}

#[tokio::test]
async fn render_bots_with_stats_renders_top_row() {
    let (_dir, app) = make_test_app();
    record_one_googlebot(&app);

    let resp = render_bots(&app, "csrf-token", Lang::En)
        .await
        .expect("render_bots should succeed with stats");
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("collect body")
        .to_bytes();
    let html = String::from_utf8(body.to_vec()).expect("utf-8");

    // Summary card pinned on top of the page.
    assert!(
        html.contains("Total bot requests"),
        "summary card missing: {html}"
    );
    // Top-N row surfaces the bot we just recorded.
    assert!(html.contains("Googlebot"), "Googlebot not rendered: {html}");
    assert!(html.contains(">1<"), "hits=1 not rendered: {html}");
    // host column rendered (don't pin full URL, just presence).
    assert!(html.contains("example.com"), "host column missing: {html}");
}

// ── The polled summary region (issue #225) ───────────────────────

/// The page's counters are a snapshot; the polled fragment is a
/// *newer* snapshot.
///
/// A gateway under crawler traffic records hits every second, so
/// the numbers the operator reads have to catch up on their own —
/// that is the whole point of the fragment. The test pins the two
/// moments apart: the page is rendered while the log is empty, a
/// hit lands, and the fragment then has to report it while the
/// page still shows the older truth.
#[tokio::test]
async fn bots_summary_fragment_reflects_hits_recorded_after_the_page_render() {
    let (_dir, app) = make_test_app();

    // 1. The page is rendered while no crawler has been seen.
    let page = render_bots(&app, "csrf-token", Lang::En)
        .await
        .expect("render_bots should succeed");
    let page_html = response_html(page).await;
    assert!(
        !page_html.contains("Googlebot"),
        "the page must not show a bot that had not been recorded yet: {page_html}"
    );

    // 2. A crawler hits the gateway.
    record_one_googlebot(&app);

    // 3. The fragment reports the new truth.
    let resp = api_bots_summary(&app, Lang::En)
        .await
        .expect("api_bots_summary should succeed");
    assert_eq!(resp.status(), http::StatusCode::OK);
    let fragment = response_html(resp).await;
    assert!(
        fragment.contains("Googlebot"),
        "the fragment must show the bot recorded after the page render: {fragment}"
    );
    assert!(
        fragment.contains(">1</td>"),
        "the fragment must count the hit recorded after the page render: {fragment}"
    );
}

/// The fragment is a snapshot of live counters, so the browser
/// must not reuse a cached copy of it.
#[tokio::test]
async fn bots_summary_fragment_is_not_cacheable() {
    let (_dir, app) = make_test_app();
    let resp = api_bots_summary(&app, Lang::En)
        .await
        .expect("api_bots_summary should succeed");
    let cache_control = resp
        .headers()
        .get("cache-control")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(
        cache_control, "no-store",
        "a polled aggregate must not be reused from the cache"
    );
}

/// The fragment marks its own response, so the page can tell it
/// apart from anything else the browser might hand it.
///
/// An expired session makes the admin redirect to `/login`; the
/// browser's XHR follows that redirect and htmx would swap the
/// *login page* into the counters region. The page's
/// `htmx:beforeSwap` guard skips the swap when the marker is
/// missing — so the marker has to be on the response.
#[tokio::test]
async fn bots_summary_fragment_marks_its_own_response() {
    let (_dir, app) = make_test_app();
    let resp = api_bots_summary(&app, Lang::En)
        .await
        .expect("api_bots_summary should succeed");
    assert_eq!(
        resp.headers()
            .get(FRAGMENT_MARKER_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some(BOTS_FRAGMENT_MARKER_VALUE),
        "the fragment must mark its response so the page can recognise it"
    );
}

/// The page and the endpoint render the *same* markup — that is
/// what makes the swap invisible.
///
/// The three polling attributes have to be on the container (not
/// on the content it holds): `innerHTML` replaces the children and
/// keeps the container, so the next poll still fires. `outerHTML`
/// would replace the container with content that carries no
/// polling attributes and the region would freeze after the first
/// refresh.
#[tokio::test]
async fn bots_page_embeds_the_summary_fragment_and_its_poll_attributes() {
    let (_dir, app) = make_test_app();
    record_one_googlebot(&app);

    let page = render_bots(&app, "csrf-token", Lang::En)
        .await
        .expect("render_bots should succeed");
    let page_html = response_html(page).await;

    // The polling attributes, on the container.
    for attribute in [
        "hx-get=\"/api/logs/bots/summary\"",
        "hx-trigger=\"every 30s\"",
        "hx-swap=\"innerHTML\"",
    ] {
        assert!(
            page_html.contains(attribute),
            "the polling attribute {attribute} is missing: {page_html}"
        );
    }

    // The fragment is embedded verbatim — byte-identical to what
    // the endpoint serves, so the swap cannot rearrange the region.
    let resp = api_bots_summary(&app, Lang::En)
        .await
        .expect("api_bots_summary should succeed");
    let fragment = response_html(resp).await;
    assert!(
        !fragment.is_empty(),
        "the fragment must not be empty — an empty one would satisfy the check below trivially"
    );
    assert!(
        page_html.contains(&fragment),
        "the page must embed the polled fragment verbatim"
    );
}

/// The swap has to leave the operator's view intact.
///
/// Two things the browser alone knows: the "Last seen" cells
/// carry only a raw timestamp (the browser renders them in local
/// time), and the table's horizontal scroll lives inside the
/// swapped region. Both have to be restored after the swap — and
/// a response that is not the fragment (the login page an expired
/// session produces) must not be swapped in at all.
#[tokio::test]
async fn bots_page_repaints_and_restores_the_region_after_every_swap() {
    let (_dir, app) = make_test_app();
    let page = render_bots(&app, "csrf-token", Lang::En)
        .await
        .expect("render_bots should succeed");
    let page_html = response_html(page).await;

    // The "Last seen" column is painted by the browser, so the
    // page has to repaint it after every swap — otherwise the
    // column goes blank on the first refresh.
    assert!(
        page_html.contains("document.body.addEventListener(\"htmx:afterSwap\""),
        "the page must repaint the last-seen column after every swap: {page_html}"
    );
    assert!(
        page_html.contains("paintLastSeen();"),
        "the last-seen repaint must be wired to the swap: {page_html}"
    );
    // The horizontal scroll of the table lives inside the swapped
    // region, so it has to be restored.
    assert!(
        page_html.contains("scroller.scrollLeft = summaryScrollLeft"),
        "the table's horizontal scroll must survive the swap: {page_html}"
    );
    // A response that is not the fragment must not be swapped in.
    assert!(
        page_html.contains("getResponseHeader(\"X-Pangolin-Fragment\")"),
        "the page must recognise its own fragment: {page_html}"
    );
    assert!(
        page_html.contains("detail.shouldSwap = false"),
        "the page must refuse a response that is not the fragment: {page_html}"
    );
}

// ── JSONL writer status (issue #219) ───────────────────────────────

/// Render the `/logs/bots` page with a hand-built writer health.
///
/// The supervisor's state lives inside `App`, and nothing in the
/// admin crate can force a writer to die — so the panel is
/// exercised through the template, the same way the verification
/// panel is.
fn render_bots_page_with_writer(writer: WriterHealth) -> String {
    render_bots_page_with(pangolin_core::bot_stats::BotStatsSummary::default(), writer)
}

/// Render the `/logs/bots` page with a hand-built summary and
/// writer health. See [`render_bots_page_with_writer`].
fn render_bots_page_with(
    summary: pangolin_core::bot_stats::BotStatsSummary,
    writer: WriterHealth,
) -> String {
    render_bots_page_in(summary, writer, Lang::En)
}

/// The same page, in a given language.
fn render_bots_page_in(
    summary: pangolin_core::bot_stats::BotStatsSummary,
    writer: WriterHealth,
    lang: Lang,
) -> String {
    let tmpl = BotLogsTemplate {
        csrf_token: "csrf".into(),
        active_nav: "logs-bots",
        active_subnav: subnav::LIVE,
        summary,
        top_rows: vec![],
        health: BotVerificationHealth::default(),
        writer,
        stats_cap: pangolin_core::bot_stats::MAX_UNIQUE_PAIRS,
        lang,
    };
    tmpl.render().expect("BotLogsTemplate render")
}

/// Render the `/logs/referers` page with a hand-built writer
/// health. See [`render_bots_page_with_writer`].
fn render_referers_page_with_writer(writer: WriterHealth) -> String {
    render_referers_page_with(
        pangolin_core::referer_stats::RefererStatsSummary::default(),
        writer,
    )
}

/// Render the `/logs/referers` page with a hand-built summary and
/// writer health. See [`render_bots_page_with_writer`].
fn render_referers_page_with(
    summary: pangolin_core::referer_stats::RefererStatsSummary,
    writer: WriterHealth,
) -> String {
    let tmpl = RefererLogsTemplate {
        csrf_token: "csrf".into(),
        active_nav: "logs-referers",
        active_subnav: referer_subnav::LIVE,
        summary,
        top_rows: vec![],
        sites: vec![],
        filter: RefererHistoryFilter::default(),
        site_domains: vec![],
        site_scoped: false,
        writer,
        stats_cap: pangolin_core::referer_stats::MAX_UNIQUE_PAIRS,
        lang: Lang::En,
    };
    tmpl.render().expect("RefererLogsTemplate render")
}

/// A dead writer has to be visible: "the file stopped growing" and
/// "there was no traffic today" look the same on every other view
/// of the side channel.
#[test]
fn bots_page_shows_a_stopped_jsonl_writer() {
    let html = render_bots_page_with_writer(WriterHealth {
        available: true,
        alive: false,
        restarts: 5,
        window_restarts: 5,
        failed: true,
        dropped: 0,
    });
    assert!(
        html.contains(&Lang::En.tf("common.writer_failed", [("n", 5)])),
        "the failed writer must be visible: {html}"
    );
    assert!(
        html.contains(&Lang::En.tf("common.writer_restarted", [("n", 5)])),
        "the restart count must be visible: {html}"
    );
}

/// The healthy state says so — a panel that always renders the
/// failure text is a panel nobody reads.
#[test]
fn bots_page_shows_a_running_jsonl_writer() {
    let html = render_bots_page_with_writer(WriterHealth {
        available: true,
        alive: true,
        restarts: 0,
        window_restarts: 0,
        failed: false,
        dropped: 0,
    });
    assert!(
        html.contains(">Running<"),
        "the running writer must be visible: {html}"
    );
    assert!(
        !html.contains(">Stopped"),
        "a healthy writer must not render the failure text: {html}"
    );
}

/// A queue that overflowed is worth a line of its own: the
/// entries it dropped are gone for good.
#[test]
fn bots_page_shows_the_dropped_entries() {
    let html = render_bots_page_with_writer(WriterHealth {
        available: true,
        alive: true,
        restarts: 0,
        window_restarts: 0,
        failed: false,
        dropped: 12,
    });
    assert!(
        html.contains(&Lang::En.tf("common.writer_dropped", [("n", 12)])),
        "the dropped entries must be visible: {html}"
    );
}

// ── Pair-table saturation (issue #221) ────────────────────────────

/// A saturated `(bot, host)` table has to be visible: the totals
/// above count the dropped records, the table below does not, and
/// the operator is told how many records went missing and where
/// the complete data is.
#[test]
fn bots_page_shows_the_saturation_banner() {
    let html = render_bots_page_with(
        pangolin_core::bot_stats::BotStatsSummary {
            unique_pairs: 50_000,
            total_records: 50_007,
            total_hits: 50_000,
            dropped_unique_pairs: 7,
        },
        WriterHealth {
            available: true,
            alive: true,
            restarts: 0,
            window_restarts: 0,
            failed: false,
            dropped: 0,
        },
    );
    assert!(
        html.contains("Records omitted from the table and pair count: 7"),
        "the dropped count must be visible: {html}"
    );
    assert!(
        html.contains("50000 bot–host pairs"),
        "the cap must be visible: {html}"
    );
    assert!(
        html.contains("log.bot.dir") && html.contains("bot-YYYY-MM-DD.jsonl"),
        "the JSONL stream must be pointed at: {html}"
    );
}

/// A table that never hit its cap has nothing to warn about: a
/// banner that is always there is a banner nobody reads.
#[test]
fn bots_page_hides_the_saturation_banner_without_drops() {
    let html = render_bots_page_with_writer(WriterHealth {
        available: true,
        alive: true,
        restarts: 0,
        window_restarts: 0,
        failed: false,
        dropped: 0,
    });
    assert!(
        !html.contains("The table reached its limit"),
        "no banner without dropped records: {html}"
    );
}

/// The Chinese page carries the Chinese banner: a translation gap
/// would fall back to English, and the operator would read an
/// English warning on a Chinese page.
#[test]
fn bots_page_shows_the_saturation_banner_in_chinese() {
    let html = render_bots_page_in(
        pangolin_core::bot_stats::BotStatsSummary {
            unique_pairs: 50_000,
            total_records: 50_007,
            total_hits: 50_000,
            dropped_unique_pairs: 7,
        },
        WriterHealth {
            available: true,
            alive: true,
            restarts: 0,
            window_restarts: 0,
            failed: false,
            dropped: 0,
        },
        Lang::ZhCn,
    );
    assert!(
        html.contains("条记录被丢弃"),
        "the Chinese banner must be rendered: {html}"
    );
    assert!(
        !html.contains("The table reached its limit"),
        "the English banner must not leak into the Chinese page: {html}"
    );
}

/// The same banner on the referer page — with the referer's own
/// wording: there the counts are scoped to a site, while the
/// dropped count is process-wide.
#[test]
fn referers_page_shows_the_saturation_banner() {
    let html = render_referers_page_with(
        pangolin_core::referer_stats::RefererStatsSummary {
            unique_pairs: 3,
            total_hits: 12,
            dropped_unique_pairs: 7,
        },
        WriterHealth {
            available: true,
            alive: true,
            restarts: 0,
            window_restarts: 0,
            failed: false,
            dropped: 0,
        },
    );
    assert!(
        html.contains("Records dropped across the gateway: 7"),
        "the dropped count must be visible: {html}"
    );
    assert!(
        html.contains("50000 referrer–host pairs"),
        "the cap must be visible: {html}"
    );
    assert!(
        html.contains("log.referer.dir") && html.contains("referer-YYYY-MM-DD.jsonl"),
        "the JSONL stream must be pointed at: {html}"
    );
}

/// No drops, no banner — on this page too.
#[test]
fn referers_page_hides_the_saturation_banner_without_drops() {
    let html = render_referers_page_with_writer(WriterHealth {
        available: true,
        alive: true,
        restarts: 0,
        window_restarts: 0,
        failed: false,
        dropped: 0,
    });
    assert!(
        !html.contains("The table reached its limit"),
        "no banner without dropped records: {html}"
    );
}

/// The route hands the counter to the page: a table that really
/// hit its cap shows the banner.
#[tokio::test]
async fn bots_page_shows_the_saturation_banner_for_a_saturated_table() {
    let (_dir, app) = make_test_app();
    // Fill the `(bot, host)` table to its cap …
    for i in 0..pangolin_core::bot_stats::MAX_UNIQUE_PAIRS {
        record_one_googlebot_on(&app, &format!("host-{i}.example.com"));
    }
    // … and push one pair past it.
    record_one_googlebot_on(&app, "host-extra.example.com");

    let resp = render_bots(&app, "csrf-token", Lang::En)
        .await
        .expect("render_bots should succeed with a saturated table");
    let html = response_html(resp).await;
    assert!(
        html.contains("Records omitted from the table and pair count: 1"),
        "the saturation must be visible on the page: {html}"
    );
}

/// The scope predicate answers the same way as the plain domain
/// match — the per-host cache must not change a verdict. It is
/// asked twice per host on purpose: the second answer comes from
/// the cache.
#[test]
fn the_scope_predicate_agrees_with_the_domain_match() {
    let domains = vec!["example.com".to_string(), "*.example.net".to_string()];
    let scope = stats_scope_predicate(true, &domains);
    for host in [
        "example.com",
        "www.example.com",
        "shop.example.net",
        "example.net",
        "other.example.org",
    ] {
        let expected = pangolin_core::host_matches_domains(&domains, host);
        assert_eq!(scope(host), expected, "the verdict for {host}");
        assert_eq!(scope(host), expected, "the cached verdict for {host}");
    }
}

/// No site selected ⇒ every row is in scope. The predicate must
/// say so without looking at the domain list.
#[test]
fn the_scope_predicate_accepts_everything_without_a_site() {
    let scope = stats_scope_predicate(false, &[]);
    assert!(scope("example.com"));
    assert!(scope("anything.at.all"));
}

/// The same panel on the referer page.
#[test]
fn referers_page_shows_a_stopped_jsonl_writer() {
    let html = render_referers_page_with_writer(WriterHealth {
        available: true,
        alive: false,
        restarts: 5,
        window_restarts: 5,
        failed: true,
        dropped: 0,
    });
    assert!(
        html.contains(&Lang::En.tf("common.writer_failed", [("n", 5)])),
        "the failed writer must be visible: {html}"
    );
}

/// The referer page shows the healthy state too — the panel is
/// shared, so the two pages cannot drift apart.
#[test]
fn referers_page_shows_a_running_jsonl_writer() {
    let html = render_referers_page_with_writer(WriterHealth {
        available: true,
        alive: true,
        restarts: 0,
        window_restarts: 0,
        failed: false,
        dropped: 0,
    });
    assert!(
        html.contains(">Running<"),
        "the running writer must be visible: {html}"
    );
}

/// The route reads the writer's health out of the app, so the
/// panel shows up on the real page too.
#[tokio::test]
async fn bots_page_says_not_running_when_the_writer_task_was_never_started() {
    let (_dir, app) = make_test_app();
    let resp = render_bots(&app, "csrf-token", Lang::En)
        .await
        .expect("render_bots should succeed");
    let html = response_html(resp).await;
    // The writer task was never started in this test, so the panel
    // says "not running" rather than claiming health.
    assert!(
        html.contains(">Not running<"),
        "the writer status must come from the app: {html}"
    );
}

#[test]
fn logs_template_renders_minimal_shell() {
    // The /logs page itself has no server-side state —
    // regression-test that it still renders after the bot
    // template addition didn't accidentally break it.
    let tmpl = LogsTemplate {
        csrf_token: "csrf".into(),
        active_nav: "logs",
        active_subnav: subnav::LIVE,
        lang: Lang::En,
        writer: WriterHealth {
            available: true,
            alive: false,
            restarts: 0,
            window_restarts: 0,
            failed: false,
            dropped: 0,
        },
    };
    let html = tmpl.render().expect("LogsTemplate render");
    assert!(html.contains("Access logs"));
    assert!(html.contains("EventSource"));
}

/// The `/logs` page shows the access log's JSONL writer status
/// (issue #385).
///
/// The panel is the shared component, so it reads exactly like the
/// bot page's and the referer page's — and the same catalog keys
/// render it. The access log's file is the operator's record of
/// yesterday's traffic: "the writer is dead" and "there was no
/// traffic today" have to be distinguishable.
#[test]
fn logs_page_shows_the_jsonl_writer_status() {
    let tmpl = LogsTemplate {
        csrf_token: "csrf".into(),
        active_nav: "logs",
        active_subnav: subnav::LIVE,
        lang: Lang::En,
        writer: WriterHealth {
            available: true,
            alive: true,
            restarts: 0,
            window_restarts: 0,
            failed: false,
            dropped: 0,
        },
    };
    let html = tmpl.render().expect("LogsTemplate render");
    assert!(
        html.contains(">Running<"),
        "the running writer must be visible: {html}"
    );
}

/// A dead access-log writer has to be visible on `/logs` too: the
/// file simply stops growing, and nothing else on the page says so.
#[test]
fn logs_page_shows_a_stopped_jsonl_writer() {
    let tmpl = LogsTemplate {
        csrf_token: "csrf".into(),
        active_nav: "logs",
        active_subnav: subnav::LIVE,
        lang: Lang::En,
        writer: WriterHealth {
            available: true,
            alive: false,
            restarts: 5,
            window_restarts: 5,
            failed: true,
            dropped: 0,
        },
    };
    let html = tmpl.render().expect("LogsTemplate render");
    assert!(
        html.contains(&Lang::En.tf("common.writer_failed", [("n", 5)])),
        "the failed writer must be visible: {html}"
    );
}

/// The route reads the writer's health out of the app, so the panel
/// shows up on the real page too.
#[tokio::test]
async fn logs_page_says_not_running_when_the_writer_task_was_never_started() {
    let (_dir, app) = make_test_app();
    let resp = render(&app, "csrf-token", Lang::En)
        .await
        .expect("render should succeed");
    let html = response_html(resp).await;
    // The writer task was never started in this test, so the panel
    // says "not running" rather than claiming health.
    assert!(
        html.contains(">Not running<"),
        "the writer status must come from the app: {html}"
    );
}

/// The tun log's page renders and points at its own stream
/// (issue #293). The page is a static shell — the rows come from
/// the SSE connection the browser opens.
#[test]
fn tun_logs_template_renders_minimal_shell() {
    let tmpl = TunLogsTemplate {
        csrf_token: "csrf".into(),
        active_nav: "logs-tun",
        lang: Lang::En,
    };
    let html = tmpl.render().expect("TunLogsTemplate render");
    assert!(html.contains("Tunnel logs"));
    assert!(html.contains("/api/logs/tun/stream"));
    assert!(html.contains("EventSource"));
}

#[test]
fn bot_template_renders_minimal_shell() {
    // Same regression test for the new BotLogsTemplate.
    let tmpl = BotLogsTemplate {
        csrf_token: "csrf".into(),
        active_nav: "logs-bots",
        active_subnav: subnav::LIVE,
        summary: pangolin_core::bot_stats::BotStatsSummary::default(),
        top_rows: vec![],
        health: BotVerificationHealth::default(),
        writer: pangolin_core::supervisor::WriterHealth::default(),
        stats_cap: pangolin_core::bot_stats::MAX_UNIQUE_PAIRS,
        lang: Lang::En,
    };
    let html = tmpl.render().expect("BotLogsTemplate render");
    assert!(html.contains("Bot logs"));
    assert!(html.contains("EventSource"));
    assert!(html.contains("href=\"/logs/bots/history\""));
    assert!(html.contains("href=\"/logs/bots/stats\""));
}

// ── Verification status panel (issue #136) ────────────────────────

/// Render the bot page with a hand-built health snapshot. The
/// admin crate cannot depend on `knownbots`, so the panel is
/// exercised through the pangolin-core plain-data view.
fn render_bots_with_health(health: BotVerificationHealth) -> String {
    let tmpl = BotLogsTemplate {
        csrf_token: "csrf".into(),
        active_nav: "logs-bots",
        active_subnav: subnav::LIVE,
        summary: pangolin_core::bot_stats::BotStatsSummary::default(),
        top_rows: vec![],
        health,
        writer: pangolin_core::supervisor::WriterHealth::default(),
        stats_cap: pangolin_core::bot_stats::MAX_UNIQUE_PAIRS,
        lang: Lang::En,
    };
    tmpl.render().expect("BotLogsTemplate render")
}

/// A failed bot, a healthy bot, and a skipped operator file.
fn health_with_problems() -> BotVerificationHealth {
    BotVerificationHealth {
        bots: vec![
            BotVerificationStatus {
                name: "googlebot".into(),
                vendor: "Google".into(),
                category: BotCategory::SearchEngine,
                state: BotVerificationState::Failed,
                prefixes: 0,
                error_kind: Some(BotRefreshErrorKind::Unreachable),
                error_message: Some("https://example.invalid returned 403 Forbidden".into()),
            },
            BotVerificationStatus {
                name: "healthybot".into(),
                vendor: "Example".into(),
                category: BotCategory::Monitoring,
                state: BotVerificationState::Ready,
                prefixes: 12,
                error_kind: None,
                error_message: None,
            },
        ],
        config_errors: vec![BotConfigError {
            path: "/var/lib/pangolin/cache/conf.d/broken.yaml".into(),
            message: "parse bot config broken.yaml: did not find expected key".into(),
        }],
        rdns_overflow: 0,
        available: true,
    }
}

/// The panel reports the health of the knownbots layer: a bot
/// that cannot be verified is invisible in the traffic log, so
/// the page has to say so.
#[tokio::test]
async fn render_bots_shows_the_verification_status_panel() {
    let (_dir, app) = make_test_app();
    let resp = render_bots(&app, "csrf-token", Lang::En)
        .await
        .expect("render_bots should succeed");
    let html = response_html(resp).await;

    assert!(
        html.contains("Verification status"),
        "verification panel missing: {html}"
    );
    // The three counts, each labelled.
    assert!(html.contains("Ready ·"), "ready count missing: {html}");
    assert!(
        html.contains("Not downloaded ·"),
        "cold count missing: {html}"
    );
    assert!(html.contains(" Failed"), "failed count missing: {html}");
    // No list was ever downloaded in a test process, so the
    // URL-backed bots are cold — and cold means "this bot's
    // traffic would never reach this page".
    assert!(html.contains("googlebot"), "cold bot missing: {html}");
    assert!(
        html.contains(">cold</td>"),
        "cold state not rendered: {html}"
    );
}

/// A failed bot whose IP list is still loaded keeps verifying
/// from the cache. The row says so — otherwise the operator reads
/// "failed" as "this bot's traffic is not being logged".
#[test]
fn verification_panel_reports_the_prefixes_still_in_use() {
    let mut health = health_with_problems();
    health.bots[0].prefixes = 42;
    let html = render_bots_with_health(health);

    assert!(
        html.contains("42 prefixes still loaded"),
        "the cached prefix count missing: {html}"
    );
    assert!(
        html.contains("https://example.invalid returned 403 Forbidden"),
        "the failure message must survive: {html}"
    );
}

/// A failed bot shows its failure kind and message; a config
/// error shows its path and message; a healthy bot is not
/// listed at all.
#[test]
fn verification_panel_lists_failures_and_config_errors_only() {
    let html = render_bots_with_health(health_with_problems());

    assert!(html.contains("Verification status"));
    // The failed bot, its kind and its message.
    assert!(html.contains("googlebot"), "failed bot missing: {html}");
    assert!(html.contains("unreachable"), "failure kind missing: {html}");
    assert!(
        html.contains("https://example.invalid returned 403 Forbidden"),
        "failure message missing: {html}"
    );
    assert!(
        html.contains(">failed</td>"),
        "failed state missing: {html}"
    );
    // The skipped operator file.
    assert!(
        html.contains("/var/lib/pangolin/cache/conf.d/broken.yaml"),
        "config error path missing: {html}"
    );
    assert!(
        html.contains("did not find expected key"),
        "config error message missing: {html}"
    );
    // A healthy bot is represented by the counts, not by a row.
    assert!(
        !html.contains("healthybot"),
        "healthy bot must not be listed: {html}"
    );
    // No overflow → no overflow line.
    assert!(
        !html.contains(Lang::En.t("bots.rdns_dropped_before").as_ref()),
        "overflow line must be hidden at zero: {html}"
    );
}

/// Nothing to report → the panel says so instead of showing an
/// empty table.
#[test]
fn verification_panel_says_all_lists_loaded_when_healthy() {
    let health = BotVerificationHealth {
        bots: vec![BotVerificationStatus {
            name: "googlebot".into(),
            vendor: "Google".into(),
            category: BotCategory::SearchEngine,
            state: BotVerificationState::Ready,
            prefixes: 42,
            error_kind: None,
            error_message: None,
        }],
        config_errors: vec![],
        rdns_overflow: 0,
        available: true,
    };
    let html = render_bots_with_health(health);

    assert!(html.contains("Verification status"));
    assert!(
        html.contains("All IP lists loaded"),
        "healthy panel must say so: {html}"
    );
    assert!(
        !html.contains(">failed</td>"),
        "no failure row expected: {html}"
    );
}

/// The dropped-lookup count is only worth the operator's
/// attention when it is non-zero.
#[test]
fn verification_panel_shows_the_rdns_overflow_only_when_non_zero() {
    let mut health = health_with_problems();
    health.rdns_overflow = 7;
    let html = render_bots_with_health(health);

    assert!(
        html.contains(Lang::En.t("bots.rdns_dropped_before").as_ref()),
        "overflow line missing: {html}"
    );
    assert!(html.contains(">7<"), "overflow count missing: {html}");
}

/// No verifier attached → the panel says the status is
/// unavailable instead of claiming everything is fine.
#[test]
fn verification_panel_reports_an_unavailable_status() {
    let html = render_bots_with_health(BotVerificationHealth::default());
    assert!(
        html.contains("Verification status unavailable"),
        "unavailable status missing: {html}"
    );
    assert!(
        !html.contains("All IP lists loaded"),
        "must not claim health: {html}"
    );
}

// ── Not-ready badge (issue #158) ─────────────────────────────────

/// The badge on the panel header states how many bot address
/// lists are not ready — a bot whose list is missing fails closed,
/// so its traffic never reaches the log below.
#[test]
fn verification_panel_badges_the_bot_lists_that_are_not_ready() {
    let health = BotVerificationHealth {
        bots: vec![
            BotVerificationStatus {
                name: "coldbot".into(),
                vendor: "Example".into(),
                category: BotCategory::Monitoring,
                state: BotVerificationState::Cold,
                prefixes: 0,
                error_kind: None,
                error_message: None,
            },
            BotVerificationStatus {
                name: "failedbot".into(),
                vendor: "Example".into(),
                category: BotCategory::Monitoring,
                state: BotVerificationState::Failed,
                prefixes: 0,
                error_kind: Some(BotRefreshErrorKind::Unreachable),
                error_message: Some("vendor refused us".into()),
            },
            BotVerificationStatus {
                name: "readybot".into(),
                vendor: "Example".into(),
                category: BotCategory::Monitoring,
                state: BotVerificationState::Ready,
                prefixes: 12,
                error_kind: None,
                error_message: None,
            },
        ],
        config_errors: vec![],
        rdns_overflow: 0,
        available: true,
    };
    let html = render_bots_with_health(health);

    assert!(
        html.contains("data-not-ready=\"2\""),
        "the not-ready badge missing: {html}"
    );
    assert!(
        html.contains(Lang::En.t("bots.not_ready_label").as_ref()),
        "the badge label missing: {html}"
    );
    // The count is rendered as the badge's own number …
    assert!(
        html.contains(&format!(">2</span> {}", Lang::En.t("bots.not_ready_label"))),
        "the badge count missing: {html}"
    );
    // … and the badge states the consequence.
    assert!(
        html.contains("qualify for a rate-limit exemption."),
        "the badge tooltip missing: {html}"
    );
}

/// A single not-ready bot is badged with a count of one — the
/// badge counts, it does not merely warn.
#[test]
fn verification_panel_badge_counts_a_single_not_ready_bot() {
    let html = render_bots_with_health(health_with_problems());

    assert!(
        html.contains("data-not-ready=\"1\""),
        "the not-ready badge missing: {html}"
    );
    assert!(
        html.contains(Lang::En.t("bots.not_ready_label").as_ref()),
        "the badge label missing: {html}"
    );
}

/// A failed bot whose cached prefix set is still loaded keeps
/// verifying — it is *not* fail-closed. It is still counted as
/// not ready, because its refresh failed and that has to stay
/// visible; the badge's tooltip says verification may be unavailable for
/// exactly this case.
#[test]
fn verification_panel_badge_counts_a_failed_bot_that_still_holds_its_cache() {
    let mut health = health_with_problems();
    health.bots[0].prefixes = 42;
    let html = render_bots_with_health(health);

    assert!(
        html.contains("data-not-ready=\"1\""),
        "a failed refresh must stay visible: {html}"
    );
    // The row still tells the operator the cached list is in use,
    // so the badge cannot be read as "this bot is gone".
    assert!(
        html.contains("42 prefixes still loaded"),
        "the cached prefix count missing: {html}"
    );
}

/// Every list loaded → no badge. The panel keeps saying `All IP
/// lists loaded`; a badge here would contradict it.
#[test]
fn verification_panel_omits_the_badge_when_every_list_is_loaded() {
    let health = BotVerificationHealth {
        bots: vec![BotVerificationStatus {
            name: "googlebot".into(),
            vendor: "Google".into(),
            category: BotCategory::SearchEngine,
            state: BotVerificationState::Ready,
            prefixes: 42,
            error_kind: None,
            error_message: None,
        }],
        config_errors: vec![],
        rdns_overflow: 0,
        available: true,
    };
    let html = render_bots_with_health(health);

    assert!(html.contains("All IP lists loaded"));
    assert!(
        !html.contains("data-not-ready"),
        "no badge when every list is loaded: {html}"
    );
    assert!(
        !html.contains(Lang::En.t("bots.not_ready_label").as_ref()),
        "no badge when every list is loaded: {html}"
    );
}

/// No verifier attached → no badge. The panel says the status is
/// unavailable; it must not claim that a list is missing.
#[test]
fn verification_panel_omits_the_badge_without_a_verifier() {
    let html = render_bots_with_health(BotVerificationHealth::default());

    assert!(
        !html.contains("data-not-ready"),
        "no badge without a verifier: {html}"
    );
    assert!(
        !html.contains(Lang::En.t("bots.not_ready_label").as_ref()),
        "no badge without a verifier: {html}"
    );
}

/// A broken operator config file is not a missing address list —
/// the count is about lists, so the badge stays hidden and the
/// file is still listed in the table.
#[test]
fn verification_panel_omits_the_badge_for_a_config_error_alone() {
    let mut health = health_with_problems();
    health
        .bots
        .retain(|b| b.state == BotVerificationState::Ready);
    let html = render_bots_with_health(health);

    assert!(
        html.contains("did not find expected key"),
        "the config error must still be listed: {html}"
    );
    assert!(
        !html.contains("data-not-ready"),
        "a config error is not a missing address list: {html}"
    );
}

// ── /logs/bots/history (stage-3) ─────────────────────────────────

/// Build a `BotLogEntry` directly with a static bot identity +
/// the supplied host / path / timestamp. Used by the history
/// tests to seed JSONL files without going through the writer.
fn bot_entry_with(
    name: &'static str,
    vendor: &'static str,
    host: &str,
    path: &str,
    ts_offset_ms: i64,
) -> BotLogEntry {
    let access = AccessLogEntry {
        timestamp: Utc::now() + chrono::Duration::milliseconds(ts_offset_ms),
        method: "GET".into(),
        path: path.into(),
        host: host.into(),
        status: 200,
        duration_ms: 5,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "10.0.0.1".into(),
        user_agent: Some("Mozilla/5.0 (compatible; testbot)".into()),
        referer: None,
        cache_hit: None,
    };
    let identity = BotIdentity {
        name: name.into(),
        vendor: vendor.into(),
        category: BotCategory::SearchEngine,
    };
    BotLogEntry::from_access_log(&access, identity).unwrap()
}

/// Write a JSONL file for `date` under a tempdir. Returns the
/// dir so the caller can wire it into the `App` config.
fn seed_history_file(
    date: chrono::NaiveDate,
    entries: &[BotLogEntry],
) -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().expect("tempdir");
    let bot_dir = dir.path().join("bots");
    std::fs::create_dir_all(&bot_dir).unwrap();
    let path = pangolin_core::bot_log::file_path_for(&bot_dir, date);
    let mut body = String::new();
    for e in entries {
        body.push_str(&serde_json::to_string(e).unwrap());
        body.push('\n');
    }
    std::fs::write(&path, body).unwrap();
    (dir, bot_dir)
}

/// Build an `App` whose `log.bot.dir` points at `bot_dir`. Same
/// skeleton as `make_test_app` but with the dir redirected —
/// `App::new` doesn't touch `log.bot.dir` on startup (the writer
/// creates it lazily on first write), so swapping the config
/// field is enough to make the history reader see the seeded
/// files.
fn make_test_app_with_bot_dir(bot_dir: std::path::PathBuf) -> (TempDir, Arc<App>) {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let cfg = Config {
        log: LogConfig {
            bot: BotLogConfig {
                dir: bot_dir,
                ..BotLogConfig::default()
            },
            ..LogConfig::default()
        },
        ..Config::default()
    };
    let app = Arc::new(
        App::new(
            db_path.to_str().expect("db path utf8"),
            cfg,
            CertManager::default(),
        )
        .expect("App::new"),
    );
    (dir, app)
}

#[test]
fn parse_history_params_empty_input_yields_defaults() {
    let p = parse_history_params(b"");
    assert_eq!(p.page, 0); // caller (build_history_page) clamps to 1
    assert_eq!(p.status, None);
    assert!(!p.exact);
    assert!(p.filter.bot_name.is_empty());
    assert!(p.filter.host.is_empty());
    assert!(p.filter.path.is_empty());
    assert!(p.filter.method.is_empty());
    assert!(p.filter.client_ip.is_empty());
}

#[test]
fn parse_history_params_accepts_exact_markers() {
    // Stats sets `exact=1` on its entries links. The History
    // form leaves `exact` off (substring matching). Anything
    // other than `1` / `true` must keep substring matching so
    // a typo'd URL can't silently lose rows.
    let on: &[&[u8]] = &[b"exact=1", b"exact=true"];
    for v in on {
        let p = parse_history_params(v);
        assert!(p.exact, "expected exact=true for {v:?}");
    }
    let off: &[&[u8]] = &[b"exact=0", b"exact=false", b"exact=yes", b"exact=on"];
    for v in off {
        let p = parse_history_params(v);
        assert!(!p.exact, "expected exact=false for {v:?}");
    }
}

#[test]
fn parse_history_params_round_trips_every_filter() {
    let blob = b"date=2026-09-19&bot=Googlebot&host=example.com&path=/sitemap&status=404&method=POST&client_ip=66.249&page=3";
    let p = parse_history_params(blob);
    assert_eq!(p.filter.date, "2026-09-19");
    assert_eq!(p.filter.bot_name, "Googlebot");
    assert_eq!(p.filter.host, "example.com");
    assert_eq!(p.filter.path, "/sitemap");
    assert_eq!(p.status, Some(404));
    assert_eq!(p.filter.method, "POST");
    assert_eq!(p.filter.client_ip, "66.249");
    assert_eq!(p.page, 3);
}

#[test]
fn parse_history_params_drops_invalid_status() {
    // "abc" isn't a u16 — must round-trip the raw value into
    // `filter.status` so the input doesn't blank on re-render,
    // but `status: Option<u16>` stays None so the filter
    // isn't applied.
    let p = parse_history_params(b"status=abc");
    assert_eq!(p.status, None);
    assert_eq!(p.filter.status, "abc");
}

#[test]
fn parse_history_params_ignores_unknown_keys() {
    let p = parse_history_params(b"date=2026-09-19&csrf=junk&page=2");
    assert_eq!(p.filter.date, "2026-09-19");
    assert_eq!(p.page, 2);
}

#[test]
fn parse_history_params_decodes_url_escapes() {
    let p = parse_history_params(b"host=api%2Eexample%2Ecom&path=%2Fapi%2Fv1%2Flist");
    assert_eq!(p.filter.host, "api.example.com");
    assert_eq!(p.filter.path, "/api/v1/list");
}

#[test]
fn build_history_url_preserves_all_filters() {
    let filter = crate::templates::logs::BotHistoryFilter {
        date: "2026-09-19".into(),
        bot_name: "Googlebot".into(),
        host: "example.com".into(),
        path: "/sitemap.xml".into(),
        status: "".into(),
        method: "GET".into(),
        client_ip: "".into(),
    };
    let url = build_history_url(&filter, 3, Some(404), false);
    assert!(url.starts_with("/logs/bots/history?"));
    assert!(url.contains("date=2026-09-19"));
    assert!(url.contains("bot=Googlebot"));
    assert!(url.contains("host=example.com"));
    assert!(url.contains("path=%2Fsitemap.xml"));
    assert!(url.contains("status=404"));
    assert!(url.contains("method=GET"));
    assert!(
        !url.contains("client_ip="),
        "empty filter should be omitted"
    );
    assert!(url.contains("page=3"));
    assert!(
        !url.contains("exact="),
        "exact=0 should be omitted, not encoded"
    );
}

#[test]
fn build_history_url_omits_empty_filters() {
    let filter = crate::templates::logs::BotHistoryFilter {
        date: "2026-09-19".into(),
        ..Default::default()
    };
    let url = build_history_url(&filter, 1, None, false);
    assert_eq!(url, "/logs/bots/history?date=2026-09-19&page=1");
}

#[test]
fn build_history_url_carries_exact_when_set() {
    // Regression pin: when stats sends the user to History
    // via `detail_entries_url`, every subsequent pagination
    // / date-sidebar click must keep `exact=1`, otherwise the
    // row count silently grows back to substring matching.
    let filter = crate::templates::logs::BotHistoryFilter {
        date: "2026-09-19".into(),
        host: "example.com".into(),
        path: "/".into(),
        ..Default::default()
    };
    let url = build_history_url(&filter, 2, None, true);
    assert!(
        url.contains("exact=1"),
        "exact=1 must survive pagination: {url}"
    );
}

#[tokio::test]
async fn render_bots_history_with_empty_dir_renders_empty_state() {
    let dir = TempDir::new().expect("tempdir");
    let bot_dir = dir.path().join("bots");
    std::fs::create_dir_all(&bot_dir).unwrap();
    let (_dir, app) = make_test_app_with_bot_dir(bot_dir);

    let resp = render_bots_history(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("render_bots_history should succeed on empty dir");
    assert_eq!(resp.status(), http::StatusCode::OK);

    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("collect body")
        .to_bytes();
    let html = String::from_utf8(body.to_vec()).expect("utf-8");

    // Page shell — header + sub-nav.
    assert!(html.contains("Bot logs"), "page title missing: {html}");
    assert!(html.contains("<title>Bot logs"));
    // Sub-nav: Live link is present but History tab is the active one.
    assert!(html.contains("Live</a>"), "Live sub-nav missing: {html}");
    assert!(
        html.contains("History</a>"),
        "History sub-nav missing: {html}"
    );
    // CSRF / asset placeholders substituted (per docs/admin/template-guide.md).
    assert!(!html.contains("__CSRF__"), "csrf leaked: {html}");
    // Empty-state hint visible — no files yet.
    assert!(
        html.contains("No JSONL files yet"),
        "empty-state hint missing: {html}"
    );
}

#[tokio::test]
async fn render_bots_history_renders_filtered_rows() {
    let today = chrono::Utc::now().date_naive();
    let entries = vec![
        bot_entry_with("Googlebot", "Google", "a.example.com", "/sitemap.xml", 0),
        bot_entry_with("Googlebot", "Google", "b.example.com", "/sitemap.xml", 1000),
        bot_entry_with("bingbot", "Microsoft", "c.example.org", "/robots.txt", 2000),
    ];
    let (_file_dir, bot_dir) = seed_history_file(today, &entries);
    let (_app_dir, app) = make_test_app_with_bot_dir(bot_dir);

    let resp = render_bots_history(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("render_bots_history should succeed");
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("collect body")
        .to_bytes();
    let html = String::from_utf8(body.to_vec()).expect("utf-8");

    // Summary line — 3 entries after filter, page 1 of 1.
    assert!(html.contains("Showing"), "summary line missing: {html}");
    assert!(html.contains("3</span>"), "total count missing: {html}");
    // Rows surface the seeded bots.
    assert!(html.contains("Googlebot"), "Googlebot row missing: {html}");
    assert!(html.contains("bingbot"), "bingbot row missing: {html}");
    assert!(html.contains("a.example.com"), "host missing: {html}");
    // Date sidebar lists today as a full-page link.
    assert!(
        html.contains(&format!("href=\"/logs/bots/history?date={today}")),
        "date sidebar missing today: {html}"
    );
    assert!(
        !html.contains("hx-"),
        "history page must reload instead of swapping a fragment: {html}"
    );
}

#[tokio::test]
async fn render_bots_history_passes_through_filter_params() {
    let today = chrono::Utc::now().date_naive();
    let entries = vec![
        bot_entry_with("Googlebot", "Google", "a.example.com", "/sitemap.xml", 0),
        bot_entry_with("Googlebot", "Google", "b.example.com", "/other", 1000),
    ];
    let (_file_dir, bot_dir) = seed_history_file(today, &entries);
    let (_app_dir, app) = make_test_app_with_bot_dir(bot_dir);

    let blob = b"bot=Googlebot&path=sitemap&page=1";
    let resp = render_bots_history(&app, "csrf-token", blob, Lang::En)
        .await
        .expect("render_bots_history should accept filter params");
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("collect body")
        .to_bytes();
    let html = String::from_utf8(body.to_vec()).expect("utf-8");

    // Filter inputs are echoed back.
    assert!(
        html.contains("value=\"Googlebot\""),
        "bot filter not echoed: {html}"
    );
    assert!(
        html.contains("value=\"sitemap\""),
        "path filter not echoed: {html}"
    );
    // Only one entry matches `path=sitemap` (the other is
    // /other), so total_after_filter must be 1.
    assert!(
        html.contains(">1</span>"),
        "expected 1 entry after filter: {html}"
    );
}

#[tokio::test]
async fn history_summary_helpers_handle_zero_total() {
    let s = crate::templates::logs::BotHistorySummary::default();
    assert_eq!(s.start_row(), 0);
    assert_eq!(s.end_row(), 0);
    assert_eq!(s.file_size_human(), "0 B");
}

#[tokio::test]
async fn history_summary_helpers_handle_full_page() {
    let s = crate::templates::logs::BotHistorySummary {
        total_after_filter: 1234,
        page: 3,
        page_size: 50,
        total_pages: 25,
        file_bytes: 3_200_000,
        prev_url: Some("/x".into()),
        next_url: Some("/y".into()),
        error: None,
    };
    // page 3, size 50 → start = 101, end = 150.
    assert_eq!(s.start_row(), 101);
    assert_eq!(s.end_row(), 150);
    assert_eq!(s.file_size_human(), "3.05 MB");
}

#[tokio::test]
async fn history_summary_human_bytes_bucketing() {
    let cases = [
        (0u64, "0 B"),
        (512, "512 B"),
        (1024, "1.00 KB"),
        (1536, "1.50 KB"),
        (1024 * 1024, "1.00 MB"),
        (1024u64.pow(3), "1.00 GB"),
        (1024u64.pow(4), "1.00 TB"),
        (1024u64.pow(5), "1024 TB"), // saturates at TB
    ];
    for (n, want) in cases {
        let s = crate::templates::logs::BotHistorySummary {
            file_bytes: n,
            ..Default::default()
        };
        assert_eq!(s.file_size_human(), want, "for n={n}");
    }
}

// ── Full-page navigation + page-clamp regression pins ──────────

/// Date sidebar hrefs are full-page GETs that keep the other
/// filters. A partial link (`?date=` only) drops the host when
/// the operator opens the day in a new tab.
#[tokio::test]
async fn history_page_date_links_keep_filters() {
    let today = chrono::Utc::now().date_naive();
    let (_file_dir, bot_dir) = seed_history_file(
        today,
        &[bot_entry_with("Googlebot", "Google", "x.com", "/", 0)],
    );
    let (_app_dir, app) = make_test_app_with_bot_dir(bot_dir);
    let resp = render_bots_history(&app, "csrf-token", b"bot=Googlebot&host=x.com", Lang::En)
        .await
        .expect("render_bots_history should succeed");
    let html = response_html(resp).await;
    assert!(
        has_href(
            &html,
            &format!("/logs/bots/history?date={today}&bot=Googlebot&host=x.com&page=1")
        ),
        "date link must carry bot and host: {html}"
    );
    assert!(
        !html.contains("hx-"),
        "history page must not use HTMX: {html}"
    );
}

/// Prev reloads the history page itself. The previous version
/// fetched `/api/bots/history`, and a refresh of that URL
/// showed only the table fragment.
#[tokio::test]
async fn history_pagination_links_reload_the_page() {
    let today = chrono::Utc::now().date_naive();
    // 60 entries → page_size=50 → total_pages=2. Land on
    // page 2 so the Prev button is the only one rendered
    // (no Next because we're on the last page).
    let entries: Vec<BotLogEntry> = (0..60)
        .map(|i| bot_entry_with("Googlebot", "Google", "x.com", &format!("/p{i}"), i * 1000))
        .collect();
    let (_file_dir, bot_dir) = seed_history_file(today, &entries);
    let (_app_dir, app) = make_test_app_with_bot_dir(bot_dir);

    let resp = render_bots_history(&app, "csrf-token", b"page=2", Lang::En)
        .await
        .expect("render_bots_history should succeed");
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("collect body")
        .to_bytes();
    let html = String::from_utf8(body.to_vec()).expect("utf-8");

    // The Prev link lives in the pagination block. The date
    // sidebar links to the same URL (page 1 of the same day), so
    // the block is searched on its own — otherwise the sidebar
    // would satisfy the assertion even if Prev pointed
    // somewhere else.
    let pagination = pagination_block(&html);
    assert!(
        has_href(
            pagination,
            &format!("/logs/bots/history?date={today}&page=1")
        ),
        "Prev href must reload /logs/bots/history with page=1: {pagination}"
    );
    assert!(
        !html.contains("/api/bots/history"),
        "pagination must not point at a fragment endpoint: {html}"
    );
}

/// Display-clamp regression pin: `?page=999999` with a
/// 3-page dataset must snap the rendered summary to page 3
/// so the operator doesn't end up stranded on "Page 999999
/// of 3" with a useless Prev button.
#[tokio::test]
async fn history_page_clamps_oversized_page_param() {
    let today = chrono::Utc::now().date_naive();
    // 60 entries → with page_size=50, total_pages=2.
    let entries: Vec<BotLogEntry> = (0..60)
        .map(|i| bot_entry_with("Googlebot", "Google", "x.com", &format!("/p{i}"), i * 1000))
        .collect();
    let (_file_dir, bot_dir) = seed_history_file(today, &entries);
    let (_app_dir, app) = make_test_app_with_bot_dir(bot_dir);

    // page=999999 → must clamp to 2 (the last real page).
    let resp = render_bots_history(&app, "csrf-token", b"page=999999", Lang::En)
        .await
        .expect("render_bots_history should succeed");
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("collect body")
        .to_bytes();
    let html = String::from_utf8(body.to_vec()).expect("utf-8");
    // Summary line shows "Page 2 of 2", not "Page 999999 of 2".
    assert!(
        html.contains(
            "Page <span class=\"font-semibold\">2</span> of <span class=\"font-semibold\">2</span>"
        ),
        "page not display-clamped to total_pages: {html}"
    );
    // Prev URL points to page 1 (the snapped-to-last-page minus 1).
    assert!(
        html.contains("page=1"),
        "expected prev URL with page=1: {html}"
    );
    // No next button (we're on the last page).
    assert!(
        !html.contains("page=3"),
        "unexpected page=3 in URL — page clamp broken: {html}"
    );
}

/// On a clean query, `summary.error` is `None` and the
/// error banner is not rendered. Pin both ends.
#[tokio::test]
async fn history_page_no_error_banner_on_success() {
    let today = chrono::Utc::now().date_naive();
    let (_file_dir, bot_dir) = seed_history_file(
        today,
        &[bot_entry_with("Googlebot", "Google", "x.com", "/", 0)],
    );
    let (_app_dir, app) = make_test_app_with_bot_dir(bot_dir);
    let resp = render_bots_history(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("render_bots_history should succeed");
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("collect body")
        .to_bytes();
    let html = String::from_utf8(body.to_vec()).expect("utf-8");
    assert!(
        !html.contains(Lang::En.t("bots.query_failed").as_ref()),
        "error banner should not render on success: {html}"
    );
}

/// Stats is its own page. A date starts at the host picker.
/// A host opens that day's crawl summary: the lead bot, status
/// counts, crawl files, then bots and paths. Non-200 paths and
/// the crawl files sit above the healthy path list. A bot opens
/// its paths with non-200 first. A path opens the bots that hit
/// it. History stays the row list.
#[tokio::test]
async fn history_stats_page_rolls_up_selected_host() {
    let today = chrono::Utc::now().date_naive();
    let mut gone = bot_entry_with("googlebot", "Google", "a.com", "/gone", 4_000);
    gone.status = 404;
    let mut old = bot_entry_with("googlebot", "Google", "a.com", "/old", 5_000);
    old.status = 301;
    let mut boom = bot_entry_with("googlebot", "Google", "a.com", "/boom", 8_000);
    boom.status = 500;
    let mut sitemap = bot_entry_with("googlebot", "Google", "a.com", "/sitemap.xml", 6_000);
    sitemap.status = 404;
    let entries = vec![
        bot_entry_with("googlebot", "Google", "a.com", "/x", 0),
        bot_entry_with("googlebot", "Google", "a.com", "/x", 1_000),
        bot_entry_with("googlebot", "Google", "a.com", "/y", 2_000),
        bot_entry_with("bingbot", "Microsoft", "a.com", "/x", 3_000),
        bot_entry_with("bingbot", "Microsoft", "a.com", "/shared", 0),
        bot_entry_with("bingbot", "Microsoft", "b.com", "/only-b", 0),
        bot_entry_with("googlebot", "Google", "a.com", "/robots.txt", 7_000),
        sitemap,
        gone,
        old,
        boom,
    ];
    let (_file_dir, bot_dir) = seed_history_file(today, &entries);
    let (_app_dir, app) = make_test_app_with_bot_dir(bot_dir);

    let detail = render_bots_history(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("detail render");
    let detail_html = response_html(detail).await;
    assert!(
        detail_html.contains("id=\"bots-history-result\""),
        "detail list missing: {detail_html}"
    );
    assert!(
        !detail_html.contains("id=\"bots-stats-panel\""),
        "detail view must not render the stats panel: {detail_html}"
    );
    assert!(
        detail_html.contains("href=\"/logs/bots/stats"),
        "history page must link to the stats module: {detail_html}"
    );
    assert!(
        !detail_html.contains("view=stats"),
        "history page must not embed the stats view: {detail_html}"
    );

    let day = render_bots_stats(
        &app,
        "csrf-token",
        format!("date={today}").as_bytes(),
        Lang::En,
    )
    .await
    .expect("stats render for the whole file");
    let day_html = response_html(day).await;
    assert!(
        !day_html.contains("By bot") && !day_html.contains("Needs attention"),
        "a date alone should stay on the host picker: {day_html}"
    );
    assert!(
        !day_html.contains("Trend"),
        "the selected date should not expand into more dates: {day_html}"
    );
    assert!(
        day_html.contains("Hosts in this file") && day_html.contains("b.com"),
        "the host picker should list every host before one is chosen: {day_html}"
    );

    let query = format!("date={today}&host=a.com");
    let stats = render_bots_stats(&app, "csrf-token", query.as_bytes(), Lang::En)
        .await
        .expect("stats render");
    let html = response_html(stats).await;
    assert!(
        html.contains("id=\"bots-stats-panel\""),
        "stats panel missing: {html}"
    );
    assert!(
        !html.contains("id=\"bots-history-result\""),
        "stats view must not render the detail table: {html}"
    );
    assert!(
        has_href(&html, &format!("/logs/bots/stats?date={today}&host=a.com")),
        "stats date link must keep the selected host: {html}"
    );
    assert!(
        html.contains("<title>Bot logs — Stats"),
        "stats page must be its own document: {html}"
    );
    assert!(
        !html.contains("hx-"),
        "stats page must reload instead of swapping a fragment: {html}"
    );
    assert!(
        // The host name is matched with its markup: a bare
        // "b.com" would also match the "abuseipdb.com" of the
        // IP-lookup menu the layout now carries (issue #149).
        !html.contains("Hosts in this file") && !html.contains(">b.com</a>"),
        "the host picker should leave once a host is selected: {html}"
    );
    assert!(
        html.contains(&format!("href=\"/logs/bots/stats?date={today}\"")),
        "All hosts should return to the picker: {html}"
    );
    assert!(
        !html.contains("name=\"host\""),
        "host dropdown duplicates the host table: {html}"
    );
    assert!(
        html.contains("By bot") && html.contains("By path"),
        "both dimensions missing: {html}"
    );
    assert!(
        !html.contains("Trend"),
        "host selection should not bring the date chart back: {html}"
    );
    assert!(
        html.contains("id=\"stats-focus\"") && html.contains("googlebot"),
        "the summary should lead with Googlebot: {html}"
    );
    assert!(
        html.contains("id=\"stats-404\">2<")
            && html.contains("id=\"stats-301\">1<")
            && html.contains("id=\"stats-5xx\">1<"),
        "status counts should be paths, split by 404, 301, and 5xx: {html}"
    );
    assert!(
        html.contains("Needs attention")
            && html.contains("/robots.txt")
            && html.contains("/sitemap.xml")
            && html.contains("/gone"),
        "crawl files and non-200 paths should sit in Needs attention: {html}"
    );
    assert!(html.contains("/x"), "selected host path missing: {html}");
    assert!(html.contains("/y"), "second path missing: {html}");
    assert!(
        html.contains("googlebot 2"),
        "repeat crawls of one path should merge under that bot: {html}"
    );
    assert!(
        has_href(
            &html,
            &format!("/logs/bots/stats?date={today}&host=a.com&bot=googlebot")
        ),
        "a bot row should open that bot's paths: {html}"
    );
    assert!(
        has_href(
            &html,
            &format!("/logs/bots/stats?date={today}&host=a.com&path=%2Fx")
        ),
        "a path row should open the bots on that path: {html}"
    );
    assert!(
        !html.contains("/only-b"),
        "other host's path leaked into the selected-host rollup: {html}"
    );

    let narrowed = format!("date={today}&host=a.com&bot=googlebot");
    let filtered = render_bots_stats(&app, "csrf-token", narrowed.as_bytes(), Lang::En)
        .await
        .expect("bot path-detail render");
    let filtered_html = response_html(filtered).await;
    assert!(
        filtered_html.contains("Paths")
            && filtered_html.contains("/x")
            && filtered_html.contains("/y"),
        "bot drill should list that bot's paths: {filtered_html}"
    );
    assert!(
        !filtered_html.contains("/shared") && !filtered_html.contains("By bot"),
        "bot drill should leave the summary and the other bot's paths: {filtered_html}"
    );
    let boom_at = filtered_html.find(">/boom</a>").expect("404-class path");
    let x_at = filtered_html.find(">/x</a>").expect("healthy path");
    assert!(
        boom_at < x_at,
        "non-200 paths should lead the bot's path list"
    );
    assert!(
        filtered_html.contains("Back to a.com")
            && has_href(
                &filtered_html,
                &format!("/logs/bots/stats?date={today}&host=a.com")
            ),
        "a bot drill should link back to the host summary: {filtered_html}"
    );
    assert!(
        filtered_html.contains("from=googlebot"),
        "opening a path from a bot should remember that bot for Back: {filtered_html}"
    );

    let nested = format!("date={today}&host=a.com&path=%2Fgone&from=googlebot");
    let nested_page = render_bots_stats(&app, "csrf-token", nested.as_bytes(), Lang::En)
        .await
        .expect("path opened from a bot");
    let nested_html = response_html(nested_page).await;
    assert!(
        nested_html.contains("Back to googlebot")
            && has_href(
                &nested_html,
                &format!("/logs/bots/stats?date={today}&host=a.com&bot=googlebot")
            ),
        "Back from a nested path should return to that bot: {nested_html}"
    );
    assert!(
        !filtered_html.contains("Hosts in this file") && !filtered_html.contains("host=b.com"),
        "a drilled host should not bring the host picker back: {filtered_html}"
    );

    let path_drill = format!("date={today}&host=a.com&path=%2Fx");
    let path_page = render_bots_stats(&app, "csrf-token", path_drill.as_bytes(), Lang::En)
        .await
        .expect("path bot-detail render");
    let path_html = response_html(path_page).await;
    assert!(
        path_html.contains("Bots")
            && path_html.contains("googlebot")
            && path_html.contains("bingbot"),
        "path drill should list the bots that hit it: {path_html}"
    );
    assert!(
        path_html.contains("Back to a.com"),
        "a path drill should link back to the host summary: {path_html}"
    );
    assert!(
        !path_html.contains("/y") && !path_html.contains("By path"),
        "path drill should not keep the path summary or other paths: {path_html}"
    );
    assert!(
        has_href(
            &path_html,
            &format!("/logs/bots/stats?date={today}&host=a.com&bot=googlebot&from=%2Fx")
        ),
        "a bot in the path drill should open that bot's paths and remember the path: {path_html}"
    );
}

/// `?view=stats` used to be a mode of the history page. It now
/// redirects so a saved link opens the stats module with the
/// same date, host, and bot.
#[tokio::test]
async fn history_view_stats_redirects_to_stats_page() {
    let (_dir, app) = make_test_app();
    let resp = render_bots_history(
        &app,
        "csrf-token",
        b"view=stats&date=2026-10-01&host=a.com&bot=Googlebot",
        Lang::En,
    )
    .await
    .expect("redirect");
    assert_eq!(resp.status(), http::StatusCode::FOUND);
    let loc = resp
        .headers()
        .get(http::header::LOCATION)
        .expect("location")
        .to_str()
        .expect("location utf-8");
    assert_eq!(
        loc,
        "/logs/bots/stats?date=2026-10-01&host=a.com&bot=googlebot"
    );
}

/// Regression pin for the entries-link inconsistency: clicking
/// "entries" from a stats URL row should open History with
/// `exact=1` so the row count the operator just clicked does
/// not balloon with substring matches.
///
/// Without `exact=1` a `/` row would list every path that day,
/// and `a.com` would also list `data.com` — the operator would
/// see five Googlebot rows when they clicked the one with two
/// and lose trust in the numbers.
#[tokio::test]
async fn stats_entries_link_opens_history_with_exact_match() {
    let today = chrono::Utc::now().date_naive();
    let entries = vec![
        bot_entry_with("Googlebot", "Google", "a.com", "/", 0),
        bot_entry_with("Googlebot", "Google", "a.com", "/x", 1000),
        bot_entry_with("Googlebot", "Google", "a.com", "/xyz", 2000),
        bot_entry_with("Googlebot", "Google", "data.com", "/", 3000),
    ];
    let (_file_dir, bot_dir) = seed_history_file(today, &entries);
    let (_app_dir, app) = make_test_app_with_bot_dir(bot_dir);

    // Step 1: render the stats page and grab the "entries"
    // URL on the path row for `/`. The stats rows for
    // Googlebot on host `a.com` cover the three a.com paths;
    // the URL for `/` must point at History with `exact=1`.
    let stats_query = format!("date={today}&host=a.com&bot=Googlebot");
    let stats = render_bots_stats(&app, "csrf-token", stats_query.as_bytes(), Lang::En)
        .await
        .expect("stats render");
    let stats_html = response_html(stats).await;
    // Each entries link is `href="...">entries</a>` — find the
    // first one whose href carries `path=` (the path drill's
    // entries links, not the host picker).
    let entries_url = stats_html
        .split("href=\"")
        .filter_map(|s| {
            // Take the href up to the next quote, then look
            // for the `>entries</a>` literal later in the
            // same chunk to confirm we found a real entries
            // link rather than the `From`/`Back` summary
            // links that share `path=` in their query.
            let href_end = s.find('"')?;
            let href = &s[..href_end];
            if href.contains("/logs/bots/history?") && s.contains(">entries</a>") {
                Some(href.to_string())
            } else {
                None
            }
        })
        .next()
        .unwrap_or_else(|| {
            panic!(
                "no entries link in stats page; HTML snippet:\n{}\n\nlast 4000: {}",
                &stats_html[..stats_html.len().min(2000)],
                &stats_html[stats_html.len().saturating_sub(4000)..]
            )
        });
    assert!(
        entries_url.contains("exact=1"),
        "stats entries link must carry exact=1: {entries_url}"
    );
    assert!(
        entries_url.contains("/logs/bots/history?"),
        "entries link must land on /logs/bots/history: {entries_url}"
    );

    // Step 2: follow the URL. History must show only the
    // exact (a.com, /) row, not the four other matching rows.
    // The rendered HTML uses an entity for the query-string `&`;
    // the browser decodes it before sending, so we do the same
    // before handing the string to the route.
    let query = entries_url.split_once('?').map(|(_, q)| q).unwrap_or("");
    let query = decode_amp(query);
    let resp = render_bots_history(&app, "csrf-token", query.as_bytes(), Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    // The single exact (a.com, /) entry — exactly one row.
    assert!(
        html.contains("Showing") && html.contains(">1</span>"),
        "exact match should return one row, got: {html}"
    );
    assert!(
        !html.contains("data.com"),
        "host=data.com must not appear under host=a.com"
    );
    assert!(
        !html.contains("/x") && !html.contains("/xyz"),
        "paths /x and /xyz must not appear under path=/"
    );
}

/// Symmetry check: the History form leaves `exact` off so
/// free-text host/path searches keep their substring
/// semantics. A `host=a` filter must still surface
/// `data.com`.
#[tokio::test]
async fn history_form_keeps_substring_match_for_host_filter() {
    let today = chrono::Utc::now().date_naive();
    let entries = vec![
        bot_entry_with("Googlebot", "Google", "a.com", "/", 0),
        bot_entry_with("Googlebot", "Google", "data.com", "/", 1000),
    ];
    let (_file_dir, bot_dir) = seed_history_file(today, &entries);
    let (_app_dir, app) = make_test_app_with_bot_dir(bot_dir);

    let resp = render_bots_history(&app, "csrf-token", b"host=a&path=/", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        html.contains(">2</span>"),
        "substring match should return both rows, got: {html}"
    );
    assert!(html.contains("data.com"));
    assert!(html.contains("a.com"));
}

async fn response_html(resp: Response<Full<Bytes>>) -> String {
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("collect body")
        .to_bytes();
    String::from_utf8(body.to_vec()).expect("utf-8")
}

/// Whether the fragment carries `url` as an `href`.
///
/// The `&` between the query parameters is escaped by the
/// template engine, and askama changed the spelling of that
/// escape — askama 0.12 wrote the named entity (`&amp;`), askama
/// 0.16 writes the decimal character reference (`&#38;`). Both
/// spell the same character, so either is accepted; a URL that is
/// not escaped at all matches neither.
fn has_href(html: &str, url: &str) -> bool {
    escaped_amp_spellings(url)
        .iter()
        .any(|spelling| html.contains(&format!("href=\"{spelling}\"")))
}

/// The two spellings askama writes an escaped `&` in.
///
/// The one place in this module that knows about the spelling:
/// a query string is decoded with [`decode_amp`] and an `href` is
/// matched with [`has_href`], and both go through here.
const AMP_SPELLINGS: [&str; 2] = ["&amp;", "&#38;"];

/// The URL with its `&` written the way askama escapes it — once
/// per spelling.
fn escaped_amp_spellings(url: &str) -> Vec<String> {
    AMP_SPELLINGS
        .iter()
        .map(|amp| url.replace('&', amp))
        .collect()
}

/// The query string with the escaped `&` decoded, the way the
/// browser decodes it before it sends the form.
fn decode_amp(query: &str) -> String {
    AMP_SPELLINGS
        .iter()
        .fold(query.to_string(), |acc, amp| acc.replace(amp, "&"))
}

/// The pagination block of the page — the part that carries the
/// Prev/Next links.
///
/// The date sidebar links to the same URL the pagination does
/// (page 1 of the same day), so an assertion over the whole page
/// cannot tell the two apart; the block is cut out by its
/// `data-pagination` hook.
fn pagination_block(html: &str) -> &str {
    let at = html
        .find("data-pagination")
        .expect("the page has a pagination block");
    &html[at..]
}

// ---- Referer log page tests ----

/// Build an `App` from `cfg`, in a throwaway directory.
///
/// The skeleton every referer-page test needs: a tempdir that
/// holds the database, and an `App` built from the configuration.
fn make_test_app_with_config(cfg: Config) -> (TempDir, Arc<App>) {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app = Arc::new(
        App::new(
            db_path.to_str().expect("db path utf8"),
            cfg,
            CertManager::default(),
        )
        .expect("App::new"),
    );
    (dir, app)
}

/// Build an `App` whose `log.referer.dir` points at `referer_dir`.
/// Same skeleton as `make_test_app_with_bot_dir` — the writer
/// creates the directory lazily, so swapping the config field is
/// enough for the history reader to see the seeded files.
fn make_test_app_with_referer_dir(referer_dir: std::path::PathBuf) -> (TempDir, Arc<App>) {
    let cfg = Config {
        log: LogConfig {
            referer: pangolin_core::RefererLogConfig {
                dir: referer_dir,
                ..pangolin_core::RefererLogConfig::default()
            },
            ..LogConfig::default()
        },
        ..Config::default()
    };
    make_test_app_with_config(cfg)
}

/// Build an `App` from a configuration that still carries the
/// retired `log.referer.enabled` key.
///
/// The referer log is always on (issue #227), so the loader
/// ignores the key and the pages have no "disabled" state.
fn make_test_app_with_retired_referer_key(referer_dir: std::path::PathBuf) -> (TempDir, Arc<App>) {
    let mut cfg = Config::from_str("log:\n  referer:\n    enabled: false\n")
        .expect("an old config must still parse");
    // The loader merges the `NGX_*` environment layer, so the
    // knobs are pinned here rather than read from the YAML.
    cfg.log.referer.recent = 200;
    cfg.log.referer.capacity = 1000;
    cfg.log.referer.dir = referer_dir;
    make_test_app_with_config(cfg)
}

/// Seed a site with the given domains and reload the index so
/// the site selector and the site scoping see it.
async fn seed_site_with_domains(app: &Arc<App>, name: &str, domains: &[&str]) {
    let now = chrono::Utc::now();
    let site = pangolin_core::types::Site {
        name: name.into(),
        backend: "http://127.0.0.1:8080".into(),
        enabled: true,
        created_at: now,
        updated_at: now,
        host_mode: pangolin_core::types::HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    {
        // The writes run on the blocking pool, under one connection
        // (issue #254).
        let domains = domains
            .iter()
            .map(|d| (*d).to_string())
            .collect::<Vec<String>>();
        let name = name.to_string();
        app.with_db_res(move |db| {
            pangolin_core::db::upsert_site(db, &site)?;
            for d in &domains {
                let domain = pangolin_core::types::Domain {
                    domain: d.clone(),
                    site_name: name.clone(),
                    enabled: true,
                    auto_issue: false,
                    dns_provider: None,
                    challenge_kind: None,
                    created_at: now,
                };
                pangolin_core::db::upsert_domain(db, &domain)?;
            }
            Ok(())
        })
        .await
        .expect("the seed write ran");
    }
    app.reload_indexes().await;
}

/// Build a referer row for the tests.
fn referer_entry(
    referer_host: &str,
    host: &str,
    path: &str,
    ip: &str,
    ts: chrono::DateTime<chrono::Utc>,
) -> pangolin_core::referer_log::RefererLogEntry {
    pangolin_core::referer_log::RefererLogEntry::from_access_log(
        &pangolin_core::events::AccessLogEntry {
            timestamp: ts,
            method: "GET".into(),
            path: path.into(),
            host: host.into(),
            status: 200,
            duration_ms: 12,
            backend: "direct:127.0.0.1:8080".into(),
            client_ip: ip.into(),
            user_agent: Some("Mozilla/5.0".into()),
            referer: None,
            cache_hit: None,
        },
        &pangolin_core::RefererHit {
            referer: format!("https://{referer_host}{path}"),
            referer_host: referer_host.into(),
        },
    )
}

/// Write `entries` into `referer_dir` as the JSONL file for `date`.
fn seed_referer_file(
    referer_dir: &std::path::Path,
    date: chrono::NaiveDate,
    entries: &[pangolin_core::referer_log::RefererLogEntry],
) {
    std::fs::create_dir_all(referer_dir).unwrap();
    let path = pangolin_core::referer_log::file_path_for(referer_dir, date);
    let mut body = String::new();
    for e in entries {
        body.push_str(&serde_json::to_string(e).unwrap());
        body.push('\n');
    }
    std::fs::write(&path, body).unwrap();
}

#[tokio::test]
async fn render_referers_with_empty_stats_returns_valid_html() {
    let (_dir, app) = make_test_app();
    let resp = render_referers(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("render_referers should succeed");
    assert_eq!(resp.status(), http::StatusCode::OK);

    let html = response_html(resp).await;
    assert!(html.contains("Referral logs"), "page title missing: {html}");
    assert!(
        html.contains("<title>Referral logs"),
        "base.html layout not applied: {html}"
    );
    assert!(
        html.contains("Referral logs</a>"),
        "nav Referral logs link missing: {html}"
    );
    assert!(html.contains("<code>Referer</code>"), "HTTP header renamed");
    assert!(!html.contains("__CSRF__"), "csrf placeholder leaked");
    assert!(
        html.contains("Waiting for external referral traffic"),
        "empty placeholder missing: {html}"
    );
    // The live page opens the referer SSE stream.
    assert!(
        html.contains("/api/logs/referers/stream"),
        "referer SSE endpoint not wired: {html}"
    );
}

#[tokio::test]
async fn render_referers_history_with_empty_dir_renders_empty_state() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    let resp = render_referers_history(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("history render");
    assert_eq!(resp.status(), http::StatusCode::OK);

    let html = response_html(resp).await;
    assert!(html.contains("Referral logs"), "page title missing: {html}");
    assert!(
        html.contains("No JSONL files yet"),
        "empty date sidebar missing: {html}"
    );
    assert!(
        html.contains("No entries match the current filter"),
        "empty result placeholder missing: {html}"
    );
}

#[tokio::test]
async fn render_referers_history_renders_filtered_rows() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir.clone());
    let day = chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let ts = chrono::Utc::now();
    seed_referer_file(
        &referer_dir,
        day,
        &[
            referer_entry("news.example.org", "example.com", "/a", "1.1.1.1", ts),
            referer_entry("blog.example.org", "example.com", "/b", "1.1.1.2", ts),
        ],
    );

    let resp = render_referers_history(
        &app,
        "csrf-token",
        b"referer_host=news.example.org",
        Lang::En,
    )
    .await
    .expect("history render");
    let html = response_html(resp).await;
    assert!(html.contains("news.example.org"), "row missing: {html}");
    assert!(
        !html.contains("blog.example.org"),
        "unmatched row leaked into the page: {html}"
    );
}

#[tokio::test]
async fn render_referers_stats_rolls_up_the_selected_referrer() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir.clone());
    let day = chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let ts = chrono::Utc::now();
    seed_referer_file(
        &referer_dir,
        day,
        &[
            referer_entry("news.example.org", "example.com", "/a", "1.1.1.1", ts),
            referer_entry("news.example.org", "example.com", "/a", "1.1.1.2", ts),
            referer_entry("news.example.org", "example.com", "/b", "1.1.1.3", ts),
            referer_entry("blog.example.org", "example.com", "/c", "1.1.1.4", ts),
        ],
    );

    let resp = render_referers_stats(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("stats render");
    let html = response_html(resp).await;
    assert!(
        html.contains("news.example.org"),
        "referrer row missing: {html}"
    );
    assert!(
        html.contains("blog.example.org"),
        "referrer row missing: {html}"
    );
    // 3 hits from news.example.org, 2 distinct visitors.
    assert!(html.contains(">3</td>"), "hit count missing: {html}");
    assert!(
        html.contains(">2</td>"),
        "distinct visitor count missing: {html}"
    );
}

/// R10: a site owning two domains aggregates its rows into one
/// entry per referrer host, and the history page lists rows for
/// either domain.
#[tokio::test]
async fn referer_pages_scope_to_one_site_and_aggregate_its_domains() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir.clone());
    seed_site_with_domains(&app, "web", &["example.com", "www.example.com"]).await;
    seed_site_with_domains(&app, "shop", &["shop.example.net"]).await;

    let day = chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let ts = chrono::Utc::now();
    seed_referer_file(
        &referer_dir,
        day,
        &[
            referer_entry("news.example.org", "example.com", "/a", "1.1.1.1", ts),
            referer_entry("news.example.org", "www.example.com", "/b", "1.1.1.2", ts),
            referer_entry(
                "news.example.org",
                "shop.example.net",
                "/shop-only",
                "1.1.1.3",
                ts,
            ),
        ],
    );

    // Stats: the site scope keeps the two rows that belong to
    // `web` and drops the `shop` one — and the two remaining
    // rows land in ONE referrer row (2 hits), not two.
    let resp = render_referers_stats(&app, "csrf-token", b"site=web", Lang::En)
        .await
        .expect("stats render");
    let html = response_html(resp).await;
    assert!(
        html.contains(">2</td>"),
        "the two domains of the site must aggregate into one row: {html}"
    );
    assert!(
        !html.contains("/shop-only"),
        "a row of another site leaked into the scoped stats: {html}"
    );
    // The site selector offers both sites.
    assert!(
        html.contains("<option value=\"web\""),
        "site option missing"
    );
    assert!(
        html.contains("<option value=\"shop\""),
        "site option missing: {html}"
    );

    // History: the site scope keeps the rows of either domain.
    let resp = render_referers_history(&app, "csrf-token", b"site=web", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(html.contains(">example.com<"), "row missing: {html}");
    assert!(html.contains(">www.example.com<"), "row missing: {html}");
    assert!(
        !html.contains(">shop.example.net<"),
        "a row of another site leaked into the scoped history: {html}"
    );
}

/// The referer log is always on (issue #227), so the pages have
/// no "disabled" state left.
///
/// The config still carries the retired `log.referer.enabled:
/// false` — the loader ignores it, and the pages render their
/// ordinary content instead of a "feature disabled" panel.
#[tokio::test]
async fn referer_pages_never_say_the_feature_is_disabled() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_retired_referer_key(referer_dir);

    // Each page renders its own content, not a "feature disabled"
    // panel. The markers are the regions the panel used to
    // replace: before the retirement the disabled branch took the
    // whole page, so none of them was there.
    for (html, marker) in [
        (
            response_html(
                render_referers(&app, "csrf-token", b"", Lang::En)
                    .await
                    .expect("live render"),
            )
            .await,
            "referers-summary",
        ),
        (
            response_html(
                render_referers_history(&app, "csrf-token", b"", Lang::En)
                    .await
                    .expect("history render"),
            )
            .await,
            "referers-history-form",
        ),
        (
            response_html(
                render_referers_stats(&app, "csrf-token", b"", Lang::En)
                    .await
                    .expect("stats render"),
            )
            .await,
            "action=\"/logs/referers/stats\"",
        ),
    ] {
        assert!(
            html.contains(marker),
            "the ordinary page must render, not a disabled notice: {html}"
        );
        assert!(
            html.contains("Referral logs"),
            "the ordinary page must render: {html}"
        );
    }
}

/// The live page's site scope: "All sites" shows every row, a
/// selected site shows only the rows that landed on one of its
/// domains.
#[tokio::test]
async fn referer_live_page_scopes_the_summary_to_the_selected_site() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    seed_site_with_domains(&app, "web", &["example.com", "www.example.com"]).await;
    seed_site_with_domains(&app, "shop", &["shop.example.net"]).await;

    // Two referral rows, one per site.
    let entry = pangolin_core::events::AccessLogEntry {
        timestamp: chrono::Utc::now(),
        method: "GET".into(),
        path: "/a".into(),
        host: "example.com".into(),
        status: 200,
        duration_ms: 5,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "1.1.1.1".into(),
        user_agent: None,
        referer: None,
        cache_hit: None,
    };
    let hit = pangolin_core::RefererHit {
        referer: "https://news.example.org/a".into(),
        referer_host: "news.example.org".into(),
    };
    app.push_referer_log(&entry, &hit);

    let mut shop_entry = entry.clone();
    shop_entry.host = "shop.example.net".into();
    app.push_referer_log(&shop_entry, &hit);

    // "All sites" — every row is in scope, including the one
    // that landed on the other site.
    let resp = render_referers(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("live render");
    let html = response_html(resp).await;
    assert!(
        html.contains("news.example.org"),
        "the referrer row must show with no site selected: {html}"
    );
    assert!(
        html.contains("shop.example.net"),
        "with no site selected, every site's rows must show: {html}"
    );

    // A selected site narrows the scope to that site's domains.
    let resp = render_referers(&app, "csrf-token", b"site=web", Lang::En)
        .await
        .expect("live render");
    let html = response_html(resp).await;
    assert!(
        html.contains("news.example.org"),
        "the referrer row must still show for the site's own domain: {html}"
    );
    assert!(
        !html.contains("shop.example.net"),
        "a row of another site leaked into the scoped live page: {html}"
    );
}

#[test]
fn referer_date_links_stay_on_their_own_page() {
    let dates = vec![chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap()];
    let filter = RefererHistoryFilter {
        date: "2026-10-01".into(),
        site: "web".into(),
        ..RefererHistoryFilter::default()
    };

    let history = referer_date_links(&dates, &filter, RefererPage::History);
    assert_eq!(history.len(), 1);
    assert!(history[0].active);
    assert!(
        history[0].href.starts_with("/logs/referers/history?"),
        "history sidebar link left the history page: {}",
        history[0].href
    );
    assert!(history[0].href.contains("site=web"));
    assert!(history[0].href.contains("page=1"));

    let stats = referer_date_links(&dates, &filter, RefererPage::Stats);
    assert!(
        stats[0].href.starts_with("/logs/referers/stats?"),
        "stats sidebar link left the stats page: {}",
        stats[0].href
    );
    assert!(stats[0].href.contains("site=web"));
}

#[test]
fn parse_referer_params_reads_every_filter() {
    let p = parse_referer_params(
        b"date=2026-10-01&site=web&referer_host=news&host=example.com&path=%2Fa&status=404&method=get&client_ip=1.2.3.4&page=3",
    );
    assert_eq!(p.filter.date, "2026-10-01");
    assert_eq!(p.filter.site, "web");
    assert_eq!(p.filter.referer_host, "news");
    assert_eq!(p.filter.host, "example.com");
    assert_eq!(p.filter.path, "/a");
    assert_eq!(p.filter.status, "404");
    assert_eq!(p.filter.method, "get");
    assert_eq!(p.filter.client_ip, "1.2.3.4");
    assert_eq!(p.page, 3);
}

#[test]
fn parse_referer_params_empty_input_yields_defaults() {
    let p = parse_referer_params(b"");
    assert!(p.filter.date.is_empty());
    assert!(p.filter.site.is_empty());
    assert!(p.filter.referer_host.is_empty());
    assert!(p.filter.host.is_empty());
    assert!(p.filter.path.is_empty());
    assert!(p.filter.status.is_empty());
    assert!(p.filter.method.is_empty());
    assert!(p.filter.client_ip.is_empty());
    // The page defaults to 1.
    assert_eq!(p.page, 1);
}

#[test]
fn parse_referer_params_clamps_an_oversized_page() {
    let p = parse_referer_params(b"page=999999999");
    assert_eq!(p.page, REFERRER_HISTORY_MAX_PAGE);
    let p = parse_referer_params(b"page=0");
    assert_eq!(p.page, 1);
}

/// A `?site=` that names no site must NOT widen the live page to
/// "All sites": the history/stats pages scope such a value to an
/// empty domain set and show nothing, so the live page has to
/// agree. Otherwise the operator sees every site's traffic on one
/// page and no traffic on the others.
#[tokio::test]
async fn referer_live_page_shows_no_rows_for_an_unknown_site() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    seed_site_with_domains(&app, "web", &["example.com"]).await;

    let entry = pangolin_core::events::AccessLogEntry {
        timestamp: chrono::Utc::now(),
        method: "GET".into(),
        path: "/a".into(),
        host: "example.com".into(),
        status: 200,
        duration_ms: 5,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "1.1.1.1".into(),
        user_agent: None,
        referer: None,
        cache_hit: None,
    };
    let hit = pangolin_core::RefererHit {
        referer: "https://news.example.org/a".into(),
        referer_host: "news.example.org".into(),
    };
    app.push_referer_log(&entry, &hit);

    // No site selected → every row is in scope.
    let resp = render_referers(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("live render");
    let html = response_html(resp).await;
    assert!(
        html.contains("news.example.org"),
        "without a site every row must show: {html}"
    );

    // An unknown site → no row is in scope.
    let resp = render_referers(&app, "csrf-token", b"site=nosuchsite", Lang::En)
        .await
        .expect("live render");
    let html = response_html(resp).await;
    assert!(
        !html.contains("news.example.org"),
        "an unknown site must not widen the view to all sites: {html}"
    );
}

/// The cross-links between the history and stats pages carry the
/// current filters — the site scope above all. Dropping them
/// silently widens the operator's view to every site.
#[tokio::test]
async fn referer_pages_cross_link_with_the_site_scope_intact() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    seed_site_with_domains(&app, "web", &["example.com"]).await;

    let resp = render_referers_history(&app, "csrf-token", b"site=web&referer_host=news", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        html.contains("/logs/referers/stats?date=") && html.contains("site=web"),
        "the history→stats link must keep the site scope: {html}"
    );
    assert!(
        html.contains("referer_host=news"),
        "the history→stats link must keep the other filters: {html}"
    );

    let resp = render_referers_stats(&app, "csrf-token", b"site=web&referer_host=news", Lang::En)
        .await
        .expect("stats render");
    let html = response_html(resp).await;
    assert!(
        html.contains("/logs/referers/history?date=") && html.contains("site=web"),
        "the stats→history link must keep the site scope: {html}"
    );
}

/// The stats page applies the `status` / `method` / `client_ip`
/// filters it keeps in its URL — and its "Apply" button must not
/// drop them.
#[tokio::test]
async fn referer_stats_page_applies_and_keeps_the_status_filter() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir.clone());
    let day = chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let ts = chrono::Utc::now();
    let mut not_found = referer_entry("news.example.org", "example.com", "/a", "1.1.1.1", ts);
    not_found.status = 404;
    seed_referer_file(
        &referer_dir,
        day,
        &[
            not_found,
            referer_entry("blog.example.org", "example.com", "/b", "1.1.1.2", ts),
        ],
    );

    let resp = render_referers_stats(&app, "csrf-token", b"date=2026-10-01&status=404", Lang::En)
        .await
        .expect("stats render");
    let html = response_html(resp).await;
    assert!(
        html.contains("news.example.org"),
        "the matching referrer must show: {html}"
    );
    assert!(
        !html.contains("blog.example.org"),
        "a referrer the status filter excludes must not show: {html}"
    );
    // The form's Apply button carries the filter forward.
    assert!(
        html.contains("name=\"status\" value=\"404\""),
        "the stats form must carry the status filter: {html}"
    );
}

// ---- The polled summary region (`/api/logs/referers/summary`) ----

/// Record one external referral in the live counters.
fn push_referer_hit(app: &Arc<App>, referer_host: &str, host: &str) {
    let entry = pangolin_core::events::AccessLogEntry {
        timestamp: chrono::Utc::now(),
        method: "GET".into(),
        path: "/a".into(),
        host: host.into(),
        status: 200,
        duration_ms: 5,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "1.1.1.1".into(),
        user_agent: None,
        referer: None,
        cache_hit: None,
    };
    let hit = pangolin_core::RefererHit {
        referer: format!("https://{referer_host}/a"),
        referer_host: referer_host.into(),
    };
    app.push_referer_log(&entry, &hit);
}

/// The polled fragment carries the counters as they are *now*: the
/// page ships a snapshot, the fragment a fresh one.
#[tokio::test]
async fn referers_summary_fragment_reflects_hits_recorded_after_the_page_render() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    seed_site_with_domains(&app, "web", &["example.com"]).await;

    // The page is rendered before any referral arrives.
    let resp = render_referers(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("live render");
    let page_html = response_html(resp).await;
    assert!(
        !page_html.contains("news.example.org"),
        "the page must not show a referral that has not happened yet: {page_html}"
    );

    // A referral lands.
    push_referer_hit(&app, "news.example.org", "example.com");

    // The fragment carries it …
    let resp = api_referers_summary(&app, b"", Lang::En)
        .await
        .expect("summary fragment");
    assert_eq!(resp.status(), http::StatusCode::OK);
    let fragment = response_html(resp).await;
    assert!(
        fragment.contains("news.example.org"),
        "the fragment must carry the referral recorded after the page render: {fragment}"
    );
    // … while the page that was already rendered does not.
    assert!(
        !page_html.contains("news.example.org"),
        "the rendered page must not change under the operator's feet: {page_html}"
    );
}

/// The poll carries the site scope: the fragment must describe the
/// same slice as the page, never a wider one.
#[tokio::test]
async fn referers_summary_fragment_keeps_the_selected_site_scope() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    seed_site_with_domains(&app, "web", &["example.com"]).await;
    seed_site_with_domains(&app, "shop", &["shop.example.net"]).await;

    // One referral per site.
    push_referer_hit(&app, "news.example.org", "example.com");
    push_referer_hit(&app, "blog.example.org", "shop.example.net");

    // The selected site keeps its own row and drops the other's.
    let resp = api_referers_summary(&app, b"site=web", Lang::En)
        .await
        .expect("summary fragment");
    let fragment = response_html(resp).await;
    assert!(
        fragment.contains("news.example.org"),
        "the scoped fragment must carry the site's own row: {fragment}"
    );
    assert!(
        !fragment.contains("blog.example.org"),
        "another site's row leaked into the scoped fragment: {fragment}"
    );

    // An unknown site must not widen the view to "all sites" — it
    // stays scoped, and a scoped view with no domains has no rows.
    let resp = api_referers_summary(&app, b"site=nosuchsite", Lang::En)
        .await
        .expect("summary fragment");
    let fragment = response_html(resp).await;
    assert!(
        !fragment.contains("news.example.org") && !fragment.contains("blog.example.org"),
        "an unknown site must show no rows at all: {fragment}"
    );
}

/// The page polls the summary region and ships exactly the markup
/// the fragment returns — the swap must neither flicker nor jump.
#[tokio::test]
async fn referers_page_embeds_the_summary_fragment_and_its_poll_attributes() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    seed_site_with_domains(&app, "web", &["example.com"]).await;

    let resp = render_referers(&app, "csrf-token", b"site=web", Lang::En)
        .await
        .expect("live render");
    let page_html = response_html(resp).await;

    // The poll carries the site scope and replaces the region's
    // content — not the region itself, or the poll would stop
    // after the first swap.
    assert!(
        page_html.contains("hx-get=\"/api/logs/referers/summary?site=web\""),
        "the poll must carry the site scope: {page_html}"
    );
    assert!(
        page_html.contains("hx-trigger=\"every 30s\""),
        "the summary region must be polled: {page_html}"
    );
    assert!(
        page_html.contains("hx-swap=\"innerHTML\""),
        "the poll must replace the region's content: {page_html}"
    );

    // The page's markup is the fragment's markup, byte for byte.
    let resp = api_referers_summary(&app, b"site=web", Lang::En)
        .await
        .expect("summary fragment");
    let fragment = response_html(resp).await;
    assert!(
        page_html.contains(&fragment),
        "the page must embed the polled fragment verbatim: {page_html}"
    );

    // A swapped-in "Last seen" cell starts out blank — the
    // timestamp is only an attribute until the client formats it.
    assert!(
        page_html.contains("htmx:afterSwap"),
        "the page must repaint the last-seen column after every swap: {page_html}"
    );
    // The page skips the swap when the response is not the
    // fragment: an expired session answers with the login page.
    assert!(
        page_html.contains("htmx:beforeSwap") && page_html.contains("shouldSwap = false"),
        "the page must not swap a response that is not the fragment: {page_html}"
    );
}

/// The polled fragment carries the saturation banner too — it is
/// part of the region the poll replaces, so the endpoint's view
/// must render it the way the page does.
#[test]
fn referers_summary_fragment_shows_the_saturation_banner() {
    let tmpl = RefererLogsSummaryView {
        summary: pangolin_core::referer_stats::RefererStatsSummary {
            unique_pairs: 3,
            total_hits: 12,
            dropped_unique_pairs: 7,
        },
        top_rows: vec![],
        stats_cap: pangolin_core::referer_stats::MAX_UNIQUE_PAIRS,
        lang: Lang::En,
    };
    let html = tmpl.render().expect("RefererLogsSummaryView render");
    assert!(
        html.contains("Records dropped across the gateway: 7"),
        "the dropped count must be visible in the fragment: {html}"
    );
    assert!(
        html.contains("50000 referrer–host pairs"),
        "the cap must be visible in the fragment: {html}"
    );
}

/// The polled fragment marks its own response, so the page can
/// tell it apart from anything else the browser hands it.
///
/// An expired session makes the admin redirect to `/login`; the
/// browser's XHR follows that redirect and htmx would swap the
/// *login page* into the counters region. The page's
/// `htmx:beforeSwap` guard skips the swap when the marker is
/// missing — so the marker has to be on the response.
#[tokio::test]
async fn referers_summary_fragment_marks_its_own_response() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    let resp = api_referers_summary(&app, b"", Lang::En)
        .await
        .expect("api_referers_summary should succeed");
    assert_eq!(
        resp.headers()
            .get(FRAGMENT_MARKER_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some(REFERRERS_FRAGMENT_MARKER_VALUE),
        "the fragment must mark its own response"
    );
}

/// The polled fragment must carry the "Last seen" timestamp as an
/// attribute: the cell's text is written by the client, so an
/// attribute-less cell renders blank after every poll.
#[tokio::test]
async fn referers_summary_fragment_carries_the_last_seen_timestamp() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    seed_site_with_domains(&app, "web", &["example.com"]).await;
    push_referer_hit(&app, "news.example.org", "example.com");

    let resp = api_referers_summary(&app, b"", Lang::En)
        .await
        .expect("summary fragment");
    let fragment = response_html(resp).await;
    assert!(
        fragment.contains("news.example.org"),
        "the fragment must carry the referral: {fragment}"
    );
    // One attribute per row, and no empty value: the cell's text
    // is written by the client from this attribute.
    assert_eq!(
        fragment.matches("data-last-seen=\"").count(),
        1,
        "every row must carry the last-seen attribute: {fragment}"
    );
    let stamp = fragment
        .split("data-last-seen=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the last-seen attribute must carry a value");
    assert!(
        !stamp.is_empty(),
        "the last-seen attribute must not be empty: {fragment}"
    );
}

/// The polled fragment carries live aggregates — a cached copy
/// would keep showing a value the counters have moved past.
#[tokio::test]
async fn referers_summary_fragment_is_never_cached() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);

    let resp = api_referers_summary(&app, b"", Lang::En)
        .await
        .expect("summary fragment");
    assert_eq!(resp.status(), http::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        resp.headers()
            .get(http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
}

/// A site name that carries a `&` must not split the poll's query
/// string: the scope would be read as "the site before the `&`",
/// which names no site — and the view would silently widen.
#[tokio::test]
async fn referers_poll_url_encodes_the_site_scope() {
    let dir = TempDir::new().expect("tempdir");
    let referer_dir = dir.path().join("referers");
    let (_keep, app) = make_test_app_with_referer_dir(referer_dir);
    seed_site_with_domains(&app, "a&b", &["example.com"]).await;
    push_referer_hit(&app, "news.example.org", "example.com");

    let resp = render_referers(&app, "csrf-token", b"site=a%26b", Lang::En)
        .await
        .expect("live render");
    let page_html = response_html(resp).await;
    assert!(
        page_html.contains("hx-get=\"/api/logs/referers/summary?site=a%26b\""),
        "the site scope must be percent-encoded in the poll URL: {page_html}"
    );

    // … and the endpoint reads it back as the very same site, so
    // the site's own row stays in scope.
    let resp = api_referers_summary(&app, b"site=a%26b", Lang::En)
        .await
        .expect("summary fragment");
    let fragment = response_html(resp).await;
    assert!(
        fragment.contains("news.example.org"),
        "the encoded site scope must resolve to the same site: {fragment}"
    );
}

// ── The access log's history + stats pages (issue #403) ─────────────

/// Build an `App` whose `log.access_log_dir` points at
/// `access_dir`. The writer creates the directory lazily, so
/// swapping the config field is enough for the history reader to see
/// the seeded files.
fn make_test_app_with_access_dir(access_dir: std::path::PathBuf) -> (TempDir, Arc<App>) {
    let cfg = Config {
        log: LogConfig {
            access_log_dir: access_dir,
            ..LogConfig::default()
        },
        ..Config::default()
    };
    make_test_app_with_config(cfg)
}

/// The day the access-page tests read.
fn access_day() -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(2026, 10, 1).expect("a valid date")
}

/// Build an access-log row for the tests.
fn access_entry(
    host: &str,
    path: &str,
    status: u16,
    ip: &str,
    ts: chrono::DateTime<chrono::Utc>,
) -> pangolin_core::AccessLogEntry {
    pangolin_core::AccessLogEntry {
        timestamp: ts,
        method: "GET".into(),
        path: path.into(),
        host: host.into(),
        status,
        duration_ms: 12,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: ip.into(),
        user_agent: Some("curl/8.0".into()),
        referer: None,
        cache_hit: None,
    }
}

/// Write the rows into the day's JSONL file.
fn seed_access_file(
    access_dir: &std::path::Path,
    date: chrono::NaiveDate,
    entries: &[pangolin_core::AccessLogEntry],
) {
    std::fs::create_dir_all(access_dir).unwrap();
    let path = pangolin_core::access_log::file_path_for(access_dir, date);
    let mut body = String::new();
    for e in entries {
        body.push_str(&serde_json::to_string(e).unwrap());
        body.push('\n');
    }
    std::fs::write(&path, body).unwrap();
}

/// The history page lists the rows of the selected day.
#[tokio::test]
async fn access_history_page_renders_the_rows_of_the_day() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[
            access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts),
            access_entry("b.example.com", "/beta", 404, "2.2.2.2", ts),
        ],
    );

    let resp = render_access_history(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("history render");
    assert_eq!(resp.status(), http::StatusCode::OK);
    let html = response_html(resp).await;
    assert!(html.contains("/alpha"), "row missing: {html}");
    assert!(html.contains("/beta"), "row missing: {html}");
    assert!(html.contains("a.example.com"), "host missing: {html}");
    assert!(
        html.contains("2</span>"),
        "the summary must count both rows: {html}"
    );
}

/// Every filter narrows the rows the page shows.
#[tokio::test]
async fn access_history_page_filters_the_rows() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[
            access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts),
            access_entry("b.example.com", "/beta", 404, "2.2.2.2", ts),
        ],
    );

    let resp = render_access_history(&app, "csrf-token", b"host=b.example.com", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(html.contains("/beta"), "the matching row must show: {html}");
    assert!(
        !html.contains("/alpha"),
        "the unmatched row must not show: {html}"
    );
}

/// A missing day file is an empty page, not an error banner.
#[tokio::test]
async fn access_history_page_without_a_file_shows_the_empty_state() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir);
    let resp = render_access_history(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("history render");
    assert_eq!(resp.status(), http::StatusCode::OK);
    let html = response_html(resp).await;
    assert!(
        html.contains("No JSONL files yet"),
        "the empty date sidebar must show: {html}"
    );
    assert!(
        html.contains("No entries match the current filter"),
        "the empty result must show: {html}"
    );
    assert!(
        !html.contains(Lang::En.t("logs.query_failed").as_ref()),
        "a missing file is not an error: {html}"
    );
}

/// The site scope keeps the rows of another site out.
#[tokio::test]
async fn access_pages_scope_to_one_site() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    seed_site_with_domains(&app, "web", &["a.example.com", "*.a.example.com"]).await;
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[
            access_entry("a.example.com", "/in", 200, "1.1.1.1", ts),
            access_entry("x.a.example.com", "/wildcard", 200, "1.1.1.1", ts),
            access_entry("b.example.com", "/out", 200, "1.1.1.1", ts),
        ],
    );

    let resp = render_access_history(&app, "csrf-token", b"site=web", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        html.contains("/wildcard"),
        "the site's row must show: {html}"
    );
    assert!(
        !html.contains("/out"),
        "another site's row must not show: {html}"
    );

    // Without a scope every row shows.
    let resp = render_access_history(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(html.contains("/out"), "every site's row must show: {html}");
}

/// The pages are linked by the `Live | History | Stats` strip, and
/// each page marks its own tab.
#[tokio::test]
async fn access_pages_carry_the_subnav() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir);

    // The live page links to the two new pages.
    let resp = render(&app, "csrf-token", Lang::En)
        .await
        .expect("live render");
    let html = response_html(resp).await;
    assert!(
        html.contains("/logs/access/history"),
        "the live page must link the history page: {html}"
    );
    assert!(
        html.contains("/logs/access/stats"),
        "the live page must link the stats page: {html}"
    );

    // The history page marks its own tab.
    let resp = render_access_history(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        html.contains("/logs/access/stats"),
        "the history page must link the stats page: {html}"
    );
    assert!(
        html.contains("border-accent-500"),
        "the active tab must be marked: {html}"
    );

    // The stats page marks its own tab.
    let resp = render_access_stats(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("stats render");
    let html = response_html(resp).await;
    assert!(
        html.contains("/logs/access/history"),
        "the stats page must link the history page: {html}"
    );
}

/// The stats page rolls the day up per host and per path.
#[tokio::test]
async fn access_stats_page_rolls_up_the_day() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[
            access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts),
            access_entry("a.example.com", "/alpha", 404, "1.1.1.2", ts),
            access_entry("b.example.com", "/beta", 500, "2.2.2.2", ts),
        ],
    );

    let resp = render_access_stats(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("stats render");
    assert_eq!(resp.status(), http::StatusCode::OK);
    let html = response_html(resp).await;
    assert!(html.contains("a.example.com"), "host row missing: {html}");
    assert!(html.contains("b.example.com"), "host row missing: {html}");
    assert!(html.contains("/alpha"), "path row missing: {html}");
    assert!(html.contains("/beta"), "path row missing: {html}");
    // The status classes: /alpha was hit twice (200 + 404).
    assert!(
        html.contains(">1</td>") && html.contains(">2</td>"),
        "the status-class counts must show: {html}"
    );
}

/// A stats row opens the raw rows of that host and path.
#[tokio::test]
async fn access_stats_page_links_to_the_raw_rows() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts)],
    );

    let resp = render_access_stats(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("stats render");
    let html = response_html(resp).await;
    assert!(
        html.contains("exact=1"),
        "the drill-down must ask for an exact match: {html}"
    );
    assert!(
        html.contains("/logs/access/history?date="),
        "the drill-down must open the history page: {html}"
    );
}

/// The two pages cross-link with every filter preserved.
#[tokio::test]
async fn access_pages_cross_link_with_the_filters_intact() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts)],
    );

    let resp = render_access_history(&app, "csrf-token", b"site=web&host=a.example.com", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        html.contains("/logs/access/stats?date="),
        "the history page must link the stats page: {html}"
    );
    assert!(
        html.contains("site=web"),
        "the site scope must survive the cross-link: {html}"
    );
    assert!(
        html.contains("host=a.example.com"),
        "the host filter must survive the cross-link: {html}"
    );
}

/// The date sidebar lists the days that have a file and keeps the
/// filters.
#[tokio::test]
async fn access_date_sidebar_lists_the_days_with_the_filters() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    let older = access_day() - chrono::Duration::days(1);
    seed_access_file(
        &access_dir,
        access_day(),
        &[access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts)],
    );
    seed_access_file(
        &access_dir,
        older,
        &[access_entry("a.example.com", "/beta", 200, "1.1.1.1", ts)],
    );

    let resp = render_access_history(&app, "csrf-token", b"host=a.example.com", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        html.contains("2026-09-30"),
        "the older day must show: {html}"
    );
    assert!(
        html.contains("2026-10-01"),
        "the newer day must show: {html}"
    );
    // The newest day comes first.
    let newer_at = html.find("2026-10-01").expect("the newer day");
    let older_at = html.find("2026-09-30").expect("the older day");
    assert!(
        newer_at < older_at,
        "the newest day must come first: {html}"
    );
    // The filter survives the date click.
    assert!(
        html.contains("host=a.example.com"),
        "the filter must survive the date click: {html}"
    );
}

/// The parameter parser reads every filter of the access pages.
#[test]
fn parse_access_params_reads_every_filter() {
    let p = parse_access_params(
        b"date=2026-10-01&site=web&host=a.example.com&path=%2Falpha&status=404&method=GET&client_ip=1.1.1.1&user_agent=curl&page=3",
    );
    assert_eq!(p.filter.date, "2026-10-01");
    assert_eq!(p.filter.site, "web");
    assert_eq!(p.filter.host, "a.example.com");
    assert_eq!(p.filter.path, "/alpha");
    assert_eq!(p.filter.status, "404");
    assert_eq!(p.filter.method, "GET");
    assert_eq!(p.filter.client_ip, "1.1.1.1");
    assert_eq!(p.filter.user_agent, "curl");
    assert_eq!(p.page, 3);
}

/// `exact=1` is the private channel between the stats page and the
/// history page; nothing else sets it.
#[test]
fn parse_access_params_reads_the_exact_marker() {
    assert!(parse_access_params(b"exact=1").exact);
    assert!(parse_access_params(b"exact=true").exact);
    for value in ["0", "false", "yes", "on", ""] {
        let raw = format!("exact={value}");
        assert!(
            !parse_access_params(raw.as_bytes()).exact,
            "exact={value} must not switch the exact match on"
        );
    }
}

/// An oversized page number is clamped.
#[test]
fn parse_access_params_clamps_an_oversized_page() {
    let p = parse_access_params(b"page=99999999");
    assert_eq!(p.page, ACCESS_HISTORY_MAX_PAGE);
    let p = parse_access_params(b"page=0");
    assert_eq!(p.page, 1);
}

/// A status that is not a number matches no row — the page must not
/// 400, and it must not silently widen the view to the whole day.
#[tokio::test]
async fn access_history_page_shows_no_results_for_an_invalid_status() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts)],
    );

    let resp = render_access_history(&app, "csrf-token", b"status=2xx", Lang::En)
        .await
        .expect("history render");
    assert_eq!(resp.status(), http::StatusCode::OK);
    let html = response_html(resp).await;
    assert!(
        html.contains("No entries match the current filter"),
        "an invalid status must match no row: {html}"
    );
    assert!(
        !html.contains("/alpha"),
        "an invalid status must not widen the view: {html}"
    );
    assert!(
        !html.contains(Lang::En.t("logs.query_failed").as_ref()),
        "an invalid status is not an error: {html}"
    );
}

/// A GET form encodes a space as `+`. The parser must decode it as a
/// space, or a user agent like `curl/8.0 (x86_64)` never matches a
/// row — the filter would silently find nothing.
#[test]
fn access_filters_decode_a_plus_as_a_space() {
    let params = parse_access_params(b"user_agent=curl%2F8.0+%28x86_64%29");
    assert_eq!(
        params.filter.user_agent, "curl/8.0 (x86_64)",
        "the form's `+` is a space"
    );

    // A `+` the operator really meant stays a `+`: the browser sends
    // it as `%2B`, and the percent-decoder keeps it.
    let params = parse_access_params(b"path=%2Fa%2Bb");
    assert_eq!(params.filter.path, "/a+b");
}

/// The stats page's drill-down keeps the filters that were active, so
/// the rows it lists add up to the number the operator clicked.
#[test]
fn access_stats_drill_down_keeps_the_active_filters() {
    let filter = AccessHistoryFilter {
        date: "2026-10-01".into(),
        site: "web".into(),
        host: "a.example.com".into(),
        path: String::new(),
        status: "404".into(),
        method: "POST".into(),
        client_ip: "1.1.1.1".into(),
        user_agent: "curl/8.0 (x86_64)".into(),
        exact: false,
    };
    let url = access_entries_url(&filter, "b.example.com", "/alpha");
    let query = url.split_once('?').map(|(_, q)| q).expect("a query string");

    // The link must survive a round trip through the parser.
    let parsed = parse_access_params(query.as_bytes());
    assert_eq!(parsed.filter.date, "2026-10-01");
    assert_eq!(parsed.filter.site, "web");
    assert_eq!(
        parsed.filter.host, "b.example.com",
        "the row's own host wins"
    );
    assert_eq!(parsed.filter.path, "/alpha");
    assert_eq!(parsed.filter.status, "404");
    assert_eq!(parsed.filter.method, "POST");
    assert_eq!(parsed.filter.client_ip, "1.1.1.1");
    assert_eq!(parsed.filter.user_agent, "curl/8.0 (x86_64)");
    assert!(
        parsed.exact,
        "the drill-down must match by equality, not by substring"
    );

    // The day-wide path rows have no host of their own, so they fall
    // back to the page's host filter and stay in its scope.
    let url = access_entries_url(&filter, "", "/alpha");
    let query = url.split_once('?').map(|(_, q)| q).expect("a query string");
    let parsed = parse_access_params(query.as_bytes());
    assert_eq!(
        parsed.filter.host, "a.example.com",
        "the day-wide row must stay in the page's host scope"
    );
}

/// The history page's link to the stats page keeps the exact-match
/// flag: a page that matched by equality must not cross over to a
/// wider substring rollup.
#[tokio::test]
async fn access_pages_cross_link_with_the_exact_match_intact() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts)],
    );

    let resp = render_access_history(&app, "csrf-token", b"path=%2Falpha&exact=1", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        html.contains("/logs/access/stats?") && html.contains("exact=1"),
        "the stats link must keep the exact match: {html}"
    );
}

/// The filter form round-trips the exact-match flag: editing one
/// field of a drill-down must not silently widen the others.
#[tokio::test]
async fn access_history_page_round_trips_the_exact_match() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts)],
    );

    let resp = render_access_history(&app, "csrf-token", b"host=a.example.com&exact=1", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        html.contains("<input type=\"hidden\" name=\"exact\" value=\"1\">"),
        "the form must carry the exact flag: {html}"
    );

    // Without it, the form is a plain substring search.
    let resp = render_access_history(&app, "csrf-token", b"host=a.example.com", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        !html.contains("<input type=\"hidden\" name=\"exact\" value=\"1\">"),
        "a substring search must not claim to be exact: {html}"
    );
}

/// The stats page lists a bounded number of paths under each host, so
/// a scanned day cannot make the response megabytes large.
#[tokio::test]
async fn access_stats_page_caps_the_paths_it_lists_under_a_host() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    let paths: Vec<pangolin_core::AccessLogEntry> = (0..12)
        .map(|i| {
            access_entry(
                "a.example.com",
                &format!("/scan-{i:02}"),
                404,
                "1.1.1.1",
                ts,
            )
        })
        .collect();
    seed_access_file(&access_dir, access_day(), &paths);

    let resp = render_access_stats(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("stats render");
    let html = response_html(resp).await;
    assert!(
        html.contains("and 2 more"),
        "the page must say how many paths it left out: {html}"
    );

    // The host's own list is capped; the day-wide table below keeps
    // every distinct path, because that table is the day's rollup.
    let (host_section, path_section) = html.split_once("By path").expect("the by-path section");
    assert!(
        host_section.contains("/scan-00") && host_section.contains("/scan-09"),
        "the top paths must still be listed: {host_section}"
    );
    assert!(
        !host_section.contains("/scan-10"),
        "the host's path list must be capped: {host_section}"
    );
    assert!(
        path_section.contains("/scan-11"),
        "the by-path table keeps the day's paths: {path_section}"
    );
}

/// A site that is not in the index stays the visible selection: the
/// scope is still on, and the operator must see which one they asked
/// for instead of the browser falling back to "All sites".
#[tokio::test]
async fn access_pages_keep_an_unknown_site_selected() {
    let dir = TempDir::new().expect("tempdir");
    let access_dir = dir.path().join("access");
    let (_keep, app) = make_test_app_with_access_dir(access_dir.clone());
    let ts = chrono::Utc::now();
    seed_access_file(
        &access_dir,
        access_day(),
        &[access_entry("a.example.com", "/alpha", 200, "1.1.1.1", ts)],
    );

    let resp = render_access_history(&app, "csrf-token", b"site=ghost", Lang::En)
        .await
        .expect("history render");
    let html = response_html(resp).await;
    assert!(
        html.contains("<option value=\"ghost\" selected>ghost</option>"),
        "the unknown site must stay selected: {html}"
    );
    assert!(
        !html.contains("/alpha"),
        "an unknown site owns no domain, so it matches no row: {html}"
    );
}
