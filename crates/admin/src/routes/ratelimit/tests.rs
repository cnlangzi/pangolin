use super::*;
use pangolin_core::CertManager;
use pangolin_core::config::Config;
use pangolin_core::ratelimit::{ClientGeo, LimitDecision};
use pangolin_core::types::{HostMode, Site};
use tempfile::TempDir;

fn form(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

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

/// A site whose request limit is 1, so the second request of a
/// client is throttled.
async fn seed_limited_site(app: &Arc<App>) {
    let site = Site {
        name: "a".into(),
        backend: "http://127.0.0.1:8080".into(),
        enabled: true,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    let policy = RateLimitPolicy {
        enabled: true,
        req_limit: 1,
        req_window_secs: 60,
        page_limit: 0,
        page_window_secs: 3600,
        ip_capacity: 256,
        throttle_capacity: 256,
        throttle_secs: 600,
        custom_429_body: None,
        custom_403_body: None,
    };
    {
        // The writes run on the blocking pool, under one connection
        // (issue #254).
        app.with_db_res(move |db| {
            pangolin_core::db::upsert_site(db, &site)?;
            pangolin_core::db::upsert_site_rate_limit(db, "a", &policy)?;
            Ok(())
        })
        .await
        .expect("the seed write ran");
    }
    app.reload_indexes().await;
}

/// Drive a client over the request limit of the seeded site.
async fn throttle(app: &Arc<App>, client: std::net::IpAddr, geo: ClientGeo<'_>) {
    let cfg = app.indexes.load_full().limits.get("a").cloned().unwrap();
    assert_eq!(
        app.rate_limiter
            .check("a", &cfg, Some(client), None, Some("/"), geo),
        LimitDecision::Allow
    );
    assert!(
        matches!(
            app.rate_limiter
                .check("a", &cfg, Some(client), None, Some("/"), geo),
            LimitDecision::Throttled { .. }
        ),
        "the client must be throttled"
    );
}

/// A site whose request limit is 1 **and** whose bot-limited list
/// holds `googlebot` — so a request that carries that bot
/// identity is counted like any other client and is throttled
/// (issue #131).
async fn seed_bot_limited_site(app: &Arc<App>) {
    seed_limited_site(app).await;
    {
        // The write runs on the blocking pool (issue #254).
        let bots = BTreeSet::from(["googlebot".to_string()]);
        app.with_db_res(move |db| pangolin_core::db::set_site_rate_limit_bots(db, "a", &bots))
            .await
            .expect("the write ran");
    }
    app.reload_indexes().await;
}

/// Drive a client that claims a bot identity over the request
/// limit of the seeded site.
async fn throttle_as_bot(app: &Arc<App>, client: std::net::IpAddr, bot: &str) {
    let cfg = app.indexes.load_full().limits.get("a").cloned().unwrap();
    assert_eq!(
        app.rate_limiter.check(
            "a",
            &cfg,
            Some(client),
            Some(bot),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(
        matches!(
            app.rate_limiter.check(
                "a",
                &cfg,
                Some(client),
                Some(bot),
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Throttled { .. }
        ),
        "the bot must be throttled"
    );
}

/// Wait until the *published* snapshot carries the rejected client
/// with the expected number of rejections.
///
/// The publisher thread rebuilds the snapshot once per second, so
/// a render right after the rejection can still miss it.
async fn wait_for_published(app: &Arc<App>, ip: &str, rejections: u64) {
    for _ in 0..50 {
        let snap = app.ratelimit_snapshot();
        let row = snap.top_over.iter().find(|c| c.ip == ip);
        if let Some(row) = row
            && row.rule_blocks + row.throttled == rejections
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the rejected client never reached the published snapshot");
}

/// The body of a response, as a string.
async fn html_of(resp: Response<Full<Bytes>>) -> String {
    let bytes = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The column labels of the table that follows `marker`, in order.
///
/// `marker` is a heading of the table — the head of the table is
/// the first `<thead` *after* it.
fn table_headers(html: &str, marker: &str) -> Vec<String> {
    let at = html
        .find(marker)
        .unwrap_or_else(|| panic!("no {marker} in the fragment"));
    let thead = html[at..]
        .find("<thead")
        .map(|i| at + i)
        .expect("the table has a head");
    let head = &html[thead..];
    let end = head.find("</thead>").expect("a closed table head");
    head[..end]
        .split("<th ")
        .skip(1)
        .map(|cell| {
            let open = cell.find('>').expect("a closed header cell");
            let close = cell[open..].find("</th>").expect("a closed header cell");
            cell[open + 1..open + close].trim().to_string()
        })
        .collect()
}

/// The markup of the `<tr>` that carries `marker`.
fn row_with<'a>(html: &'a str, marker: &str) -> &'a str {
    let at = html
        .find(marker)
        .unwrap_or_else(|| panic!("no row with {marker} in the fragment"));
    let start = html[..at].rfind("<tr").expect("the row opens with a <tr>");
    let end = html[at..].find("</tr>").expect("the row is closed") + at;
    &html[start..end]
}

/// The cells of a row, in order.
fn cells_of(row: &str) -> Vec<&str> {
    let mut cells = Vec::new();
    let mut rest = row;
    while let Some(open) = rest.find("<td") {
        let after = &rest[open..];
        let close = after.find("</td>").expect("the cell is closed");
        cells.push(&after[..close]);
        rest = &after[close..];
    }
    cells
}

/// The markup inside the `<div>` that opens at `start`.
///
/// The divs nest, so the end of the element is found by counting
/// them — a `find("</div>")` would stop at the first *inner* div
/// and miss most of the element.
fn div_body(html: &str, start: usize) -> &str {
    // The scan is byte-wise: a byte offset can land in the
    // middle of a multi-byte character, and the tags are ASCII.
    let bytes = html.as_bytes();
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<div") {
            depth += 1;
            i += "<div".len();
            continue;
        }
        if bytes[i..].starts_with(b"</div>") {
            depth -= 1;
            if depth == 0 {
                return &html[start..i];
            }
            i += "</div>".len();
            continue;
        }
        i += 1;
    }
    panic!("the div is not closed");
}

#[tokio::test]
async fn the_over_limit_table_shows_the_geo_the_status_and_the_first_block_time() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.9".parse().unwrap();
    throttle(
        &app,
        client,
        ClientGeo {
            country: Some("JP"),
            region: Some("13"),
        },
    )
    .await;
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    assert!(html.contains("data-ip=\"198.51.100.9\""), "{html}");
    assert!(html.contains("data-country=\"JP\""), "{html}");
    assert!(html.contains("data-region=\"13\""), "{html}");
    // The status badge — the client was rejected with 429.
    assert!(html.contains(">429</span>"), "{html}");
    // The total number of rejections. The attribute is checked,
    // not the cell text: the per-site table renders its 429 cell
    // with the very same classes, so the text alone would also
    // match that cell.
    assert!(html.contains("data-rejections=\"1\""), "{html}");
    // The relative time of the first rejection ("0s ago", "1s ago", …).
    assert!(html.contains("s ago"), "{html}");
    // The absolute timestamp stays available in the cell's title.
    // The search is scoped to the row under test, and the *last*
    // title of that row is the one of the first-blocked cell — the
    // lookup button of the client-IP cell carries a title of its
    // own, and it comes first.
    let row = row_with(&html, "data-ip=\"198.51.100.9\"");
    let at = row
        .rfind("title=\"")
        .expect("the first-blocked cell has a title");
    let stamp = &row[at + "title=\"".len()..];
    let end = stamp.find('"').expect("the title attribute is closed");
    let stamp = &stamp[..end];
    let parsed = chrono::DateTime::parse_from_rfc3339(stamp)
        .expect("the title carries an RFC3339 timestamp");
    let drift = (chrono::Utc::now() - parsed.with_timezone(&chrono::Utc)).num_seconds();
    assert!(
        drift.abs() <= 60,
        "the title must be the moment of the first rejection: {stamp}"
    );

    // The full page carries the same table — it includes the
    // fragment, so the columns are there on the first paint too.
    let page = html_of(render(&app, "csrf", None, Lang::En).await.expect("render")).await;
    for column in ["Country", "Region", "Status", "Rejections", "First blocked"] {
        assert!(
            page.contains(column),
            "the page must have a {column} column: {page}"
        );
    }
    assert!(page.contains(">429</span>"), "{page}");
}

#[tokio::test]
async fn a_client_without_a_geo_renders_an_em_dash() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.10".parse().unwrap();
    throttle(&app, client, ClientGeo::default()).await;
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    assert!(html.contains("data-country=\"\""), "{html}");
    assert!(html.contains("data-region=\"\""), "{html}");
    // The country and the region cells render an em dash. The
    // cells are checked one by one — the Bot column renders an em
    // dash too, so a plain count over the whole fragment would
    // not say *which* cells are empty.
    let row = row_with(&html, "data-ip=\"198.51.100.10\"");
    let cells = cells_of(row);
    // Site, Client IP, User-Agent, Bot, Bad Bots, Country, Region, …
    assert!(cells[5].contains('—'), "{row}");
    assert!(cells[6].contains('—'), "{row}");
}

/// A throttled known bot is shown with its name, and its client-IP
/// cell carries the lookup hooks (issue #134, R3–R6, R13).
#[tokio::test]
async fn the_over_limit_table_shows_the_bot_name_and_the_lookup_hooks() {
    let (_dir, app) = make_test_app();
    seed_bot_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.40".parse().unwrap();
    throttle_as_bot(&app, client, "googlebot").await;
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    // The column order — the Bot column sits right after the
    // client IP (R3), and the User-Agent column right after that
    // (issue #149, R7).
    assert_eq!(
        table_headers(&html, Lang::En.t("ratelimit.top_over_title").as_ref()),
        vec![
            "Site",
            "Client IP",
            "User-Agent",
            "Bot",
            "Bad bots",
            "Country",
            "Region",
            "Status",
            "Rejections",
            "First blocked"
        ]
    );

    // The row carries the name (R5) and renders it as a blue chip
    // (R4).
    let row = row_with(&html, "data-bot=\"googlebot\"");
    assert!(row.contains("bg-blue-100"), "{row}");
    assert!(row.contains(">googlebot</span>"), "{row}");

    // The client-IP cell carries the lookup hooks and the two
    // result placeholders (R6, R13).
    let cell = cells_of(row)[1];
    assert!(cell.contains("data-asn-ip=\"198.51.100.40\""), "{cell}");
    assert_eq!(cell.matches("data-asn-trigger").count(), 1, "{cell}");
    assert!(cell.contains("data-asn-geo"), "{cell}");
    assert!(cell.contains("data-asn-asn"), "{cell}");
    // The tooltip says that the address leaves the operator's
    // browser (R11).
    assert!(
        cell.contains("sends this address to ipwhois.app or ipinfo.io"),
        "{cell}"
    );
}

/// A client that is not a verified known bot has no name — the Bot
/// column renders a muted em dash and no chip (issue #134, R4).
#[tokio::test]
async fn a_client_without_a_bot_renders_an_em_dash_in_the_bot_column() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.41".parse().unwrap();
    throttle(&app, client, ClientGeo::default()).await;
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    let row = row_with(&html, "data-bot=\"\"");
    assert!(!row.contains("bg-blue-100"), "{row}");
    // Site, Client IP, User-Agent, Bot, …
    let cells = cells_of(row);
    assert!(cells[3].contains('—'), "{row}");
    assert!(!cells[3].contains("bg-blue-100"), "{row}");
}

/// The over-limit table shows what the IP reputation library said
/// about the client (issue #141).
///
/// The verdict is recorded by the proxy after the limiter decided
/// to throttle the client; the table renders it as a badge whose
/// colour is keyed off the verdict code.
#[tokio::test]
async fn the_over_limit_table_shows_the_reputation_verdict() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.50".parse().unwrap();
    throttle(&app, client, ClientGeo::default()).await;
    app.rate_limiter.record_rejection_details(
        "a",
        None,
        client,
        None,
        Some(pangolin_core::BadbotVerdict::BadAddress),
    );
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    let row = row_with(&html, "data-ip=\"198.51.100.50\"");
    assert!(
        row.contains("data-badbot=\"bad_address\""),
        "the verdict code must be on the row: {row}"
    );
    assert!(
        row.contains(">bad address</span>"),
        "the verdict must be rendered as a badge: {row}"
    );
}

/// The dashboard's live "blocked clients" table shows the bot name
/// and the lookup hooks too (issue #134, R3–R6).
#[tokio::test]
async fn the_dashboard_blocked_table_shows_the_bot_column() {
    let (_dir, app) = make_test_app();
    seed_bot_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.42".parse().unwrap();
    throttle_as_bot(&app, client, "googlebot").await;
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_blocked(&app, Lang::En).await.expect("api_blocked")).await;
    // The column order — the Bot column sits right after the
    // client IP (R3), and the User-Agent column right after that
    // (issue #149, R7).
    assert_eq!(
        table_headers(&html, "Blocked clients"),
        vec![
            "Client IP",
            "User-Agent",
            "Bot",
            "Bad bots",
            "Site",
            "403",
            "429",
            "Last seen"
        ]
    );

    let row = row_with(&html, "data-bot=\"googlebot\"");
    assert!(row.contains("bg-blue-100"), "{row}");
    assert!(row.contains(">googlebot</span>"), "{row}");

    // The client-IP cell carries the lookup hooks (R6).
    let cell = cells_of(row)[0];
    assert!(cell.contains("data-asn-ip=\"198.51.100.42\""), "{cell}");
    assert_eq!(cell.matches("data-asn-trigger").count(), 1, "{cell}");
    assert!(cell.contains("data-asn-geo"), "{cell}");
    assert!(cell.contains("data-asn-asn"), "{cell}");
}

/// The empty state of the "top over-limit clients" table spans the
/// ten columns of the table (issue #149).
#[tokio::test]
async fn the_empty_over_limit_table_spans_every_column() {
    let (_dir, app) = make_test_app();
    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    assert!(html.contains("colspan=\"10\""), "{html}");
}

/// The over-limit table shows the user agent of the rejected
/// client (issue #149, R7–R9).
#[tokio::test]
async fn the_over_limit_table_shows_the_user_agent() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.70".parse().unwrap();
    throttle(&app, client, ClientGeo::default()).await;
    // The gateway records the header of the request it rejected.
    app.rate_limiter
        .record_rejection_details("a", None, client, Some("scraper/1.0"), None);
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    // The raw value rides on the row (R9).
    let row = row_with(&html, "data-ip=\"198.51.100.70\"");
    assert!(row.contains("data-ua=\"scraper/1.0\""), "{row}");
    // The cell carries the value and its title (R8).
    let cell = cells_of(row)[2];
    assert!(cell.contains("title=\"scraper/1.0\""), "{cell}");
    assert!(cell.contains(">scraper/1.0</span>"), "{cell}");
}

/// A client that never sent a user agent renders the dash of the
/// table it belongs to (issue #149, R8).
#[tokio::test]
async fn a_client_without_a_user_agent_renders_an_em_dash() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.71".parse().unwrap();
    throttle(&app, client, ClientGeo::default()).await;
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    let row = row_with(&html, "data-ip=\"198.51.100.71\"");
    assert!(row.contains("data-ua=\"\""), "{row}");
    // The dash of the over-limit table.
    let cell = cells_of(row)[2];
    assert!(cell.contains("text-slate-400"), "{cell}");
    assert!(cell.contains('—'), "{cell}");
}

/// The dashboard's live "blocked clients" table shows the user
/// agent too (issue #149, R7–R9).
#[tokio::test]
async fn the_dashboard_blocked_table_shows_the_user_agent() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.72".parse().unwrap();
    throttle(&app, client, ClientGeo::default()).await;
    app.rate_limiter
        .record_rejection_details("a", None, client, Some("scraper/1.0"), None);
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_blocked(&app, Lang::En).await.expect("api_blocked")).await;
    let row = row_with(&html, "data-ua=\"scraper/1.0\"");
    assert!(row.contains("data-ua=\"scraper/1.0\""), "{row}");
    let cell = cells_of(row)[1];
    assert!(cell.contains("title=\"scraper/1.0\""), "{cell}");
}

/// The escape askama 0.16 writes for the HTML-special characters:
/// the decimal character references, where askama 0.12 wrote the
/// named entities (`&quot;`, `&amp;`).
///
/// The one place in this module that knows the spelling, so the
/// next escaper change is a one-line edit.
const ESCAPED_QUOTE: &str = "&#34;";
const ESCAPED_AMPERSAND: &str = "&#38;";

/// A user agent with characters that need HTML escaping is
/// escaped — the header is client-controlled, so a quote in it
/// must not break the markup (issue #149).
///
/// The spelling is askama 0.16's — see [`ESCAPED_QUOTE`]. The pin
/// moves with the escaper, so this assertion fails on the askama
/// 0.12 tree.
#[tokio::test]
async fn a_user_agent_with_html_characters_is_escaped() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.75".parse().unwrap();
    throttle(&app, client, ClientGeo::default()).await;
    app.rate_limiter.record_rejection_details(
        "a",
        None,
        client,
        Some(r#"Mozilla/5.0 "<script>" & "x""#),
        None,
    );
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    let row = row_with(&html, "data-ip=\"198.51.100.75\"");
    assert!(row.contains(ESCAPED_QUOTE), "{row}");
    assert!(row.contains(ESCAPED_AMPERSAND), "{row}");
    assert!(!row.contains("<script>"), "{row}");
}

/// The client-IP cell carries the button that opens the IP-lookup
/// menu — and the address itself stays plain text (issue #149,
/// R10, R16).
#[tokio::test]
async fn the_client_ip_cell_carries_the_lookup_menu_button() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.73".parse().unwrap();
    throttle(&app, client, ClientGeo::default()).await;
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    let row = row_with(&html, "data-ip=\"198.51.100.73\"");
    let cell = cells_of(row)[1];
    // The dropdown button carries the address of its row.
    assert!(
        cell.contains("data-ip-menu-toggle"),
        "the IP cell must carry the menu button: {cell}"
    );
    assert!(
        cell.contains("data-ip=\"198.51.100.73\""),
        "the menu button must carry the address of the row: {cell}"
    );
    // The address is not a link — the menu offers several
    // destinations, so the address cannot be one of them.
    assert!(
        !cell.contains("<a "),
        "the address must stay plain text: {cell}"
    );
    // The magnifier button is kept (R16).
    assert!(cell.contains("data-asn-trigger"), "{cell}");
}

/// The dashboard's blocked-client row renders the four cells that
/// the shared macros produce — and renders them as **markup**.
///
/// The fragment calls the macros as block calls; askama 0.15
/// turned `{% call %}` into a block call, so a call site that
/// lost its `{% endcall %}` does not compile at all. What these
/// assertions pin is the other half: the macro's own markup
/// reaches the row, cell by cell. A cell that came out escaped
/// would not be a `<td>` at all — the cell list would shift, and
/// the first cell would be the site's.
///
/// The user agent is client-controlled, so the cell has to escape
/// it. The spelling is askama 0.16's (`&#34;`); the askama 0.12
/// tree wrote `&quot;`, so this assertion fails there — it is the
/// pin that moves with the escaper.
#[tokio::test]
async fn the_dashboard_blocked_row_renders_the_macro_cells() {
    let (_dir, app) = make_test_app();
    seed_bot_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.76".parse().unwrap();
    throttle_as_bot(&app, client, "googlebot").await;
    app.rate_limiter
        .record_rejection_details("a", None, client, Some(r#"scraper/"1.0""#), None);
    app.rate_limiter.record_rejection_details(
        "a",
        None,
        client,
        None,
        Some(pangolin_core::BadbotVerdict::BadAddress),
    );
    wait_for_published(&app, &client.to_string(), 1).await;

    let html = html_of(api_blocked(&app, Lang::En).await.expect("api_blocked")).await;
    let row = row_with(&html, "data-ip=\"198.51.100.76\"");
    // Client IP, User-Agent, Bot, Bad Bots, Site, 403, 429, Last
    // seen — the four leading cells come from the shared macros.
    let cells = cells_of(row);
    assert_eq!(cells.len(), 8, "{row}");
    // The client-IP cell carries the address and the button that
    // opens the IP-lookup menu.
    assert!(cells[0].contains("data-asn-ip=\"198.51.100.76\""), "{row}");
    assert!(
        cells[0].contains("data-ip-menu-toggle"),
        "the IP cell must carry the menu button: {row}"
    );
    // The user-agent cell carries the agent the client sent, and
    // escapes it — a raw quote would end the attribute.
    assert!(
        cells[1].contains(&format!("scraper/{ESCAPED_QUOTE}1.0{ESCAPED_QUOTE}")),
        "{row}"
    );
    assert!(!row.contains(r#"scraper/"1.0""#), "{row}");
    // The bot cell carries the name of the verified known bot.
    assert!(cells[2].contains(">googlebot</span>"), "{row}");
    // The reputation cell carries the verdict of the library.
    assert!(
        cells[3].contains("data-badbot=\"bad_address\""),
        "the verdict must be on the cell: {row}"
    );
}

/// The menu offers the four IP-intelligence sites (issue #149,
/// R11).
#[tokio::test]
async fn the_lookup_menu_offers_the_four_ip_intelligence_sites() {
    let (_dir, app) = make_test_app();
    let page = html_of(render(&app, "csrf", None, Lang::En).await.expect("render")).await;
    for template in [
        "https://ipinsights.io/ip/{ip}",
        "https://viz.greynoise.io/ips/{ip}",
        "https://www.abuseipdb.com/check/{ip}",
        "https://scamalytics.com/ip/{ip}",
    ] {
        assert!(
            page.contains(template),
            "the menu must offer {template}: {page}"
        );
    }
    // Every entry opens in a new tab, without handing the opened
    // page a reference to the admin UI.
    assert_eq!(
        page.matches("rel=\"noopener noreferrer\"").count(),
        4,
        "every menu entry must carry the rel: {page}"
    );
    assert_eq!(
        page.matches("target=\"_blank\"").count(),
        4,
        "every menu entry must open in a new tab: {page}"
    );
}

/// The panel lives **outside** the region the tables refresh every
/// two seconds — otherwise the menu would be destroyed while the
/// operator reads it (issue #149, R13).
#[tokio::test]
async fn the_lookup_menu_panel_is_outside_the_refreshed_region() {
    let (_dir, app) = make_test_app();
    let page = html_of(render(&app, "csrf", None, Lang::En).await.expect("render")).await;
    let region = page
        .find("<div id=\"ratelimit-sites\"")
        .expect("the region");
    let body = div_body(&page, region);
    assert!(
        !body.contains("data-ip-menu-panel"),
        "the panel must not live inside the refreshed region: {page}"
    );
    // It is on the page all the same.
    assert!(page.contains("data-ip-menu-panel"), "{page}");
}

#[tokio::test]
async fn the_status_and_the_rejections_count_both_kinds_of_rejection() {
    let (_dir, app) = make_test_app();
    seed_limited_site(&app).await;
    let client: std::net::IpAddr = "198.51.100.20".parse().unwrap();

    // A blacklisted client is rejected with 403.
    let cidr = client.to_string();
    let rule = IpRule {
        id: rule_id(GLOBAL_SCOPE, RuleKind::Blacklist, &cidr),
        scope: GLOBAL_SCOPE.into(),
        kind: RuleKind::Blacklist,
        cidr: cidr.clone(),
        note: None,
        created_at: chrono::Utc::now(),
    };
    {
        // The write runs on the blocking pool (issue #254).
        let rule_for_db = rule.clone();
        app.with_db_res(move |db| pangolin_core::db::upsert_ip_rule(db, &rule_for_db))
            .await
            .expect("the write ran");
    }
    app.reload_indexes().await;
    let cfg = app.indexes.load_full().limits.get("a").cloned().unwrap();
    assert_eq!(
        app.rate_limiter.check(
            "a",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Blocked
    );

    // The rule is removed — the client is now only over the limit.
    {
        // The write runs on the blocking pool (issue #254).
        let id = rule.id.clone();
        app.with_db_res(move |db| pangolin_core::db::delete_ip_rule(db, &id))
            .await
            .expect("the write ran");
    }
    app.reload_indexes().await;
    let cfg = app.indexes.load_full().limits.get("a").cloned().unwrap();
    assert_eq!(
        app.rate_limiter.check(
            "a",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(
        matches!(
            app.rate_limiter.check(
                "a",
                &cfg,
                Some(client),
                None,
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Throttled { .. }
        ),
        "the client must be throttled"
    );

    wait_for_published(&app, &client.to_string(), 2).await;
    let html = html_of(api_sites(&app, Lang::En).await.expect("api_sites")).await;
    // Both kinds of rejection are counted and shown.
    assert!(html.contains("data-status=\"403+429\""), "{html}");
    assert!(html.contains("data-rejections=\"2\""), "{html}");
    assert!(html.contains(">403+429</span>"), "{html}");
}

#[tokio::test]
async fn page_renders_the_kpis_and_the_rules() {
    let (_dir, app) = make_test_app();
    let resp = render(&app, "csrf", None, Lang::En).await.expect("render");
    assert_eq!(resp.status(), 200);
    let body = resp.into_body();
    let bytes = http_body_util::BodyExt::collect(body)
        .await
        .expect("body")
        .to_bytes();
    let html = String::from_utf8_lossy(&bytes).into_owned();
    assert!(html.contains("Rate limiting"), "{html}");
    assert!(html.contains("/api/ratelimit/kpis"), "{html}");
    assert!(html.contains("/api/ratelimit/rules"), "{html}");
    assert!(html.contains("Add an IP rule"), "{html}");
}

#[tokio::test]
async fn adding_a_rule_persists_it_and_a_delete_removes_it() {
    let (_dir, app) = make_test_app();
    let body = b"scope=global&kind=blacklist&cidr=203.0.113.0%2F24&note=scrapers";
    let resp = handle_add_rule(&app, body, "csrf", Lang::En)
        .await
        .expect("add rule");
    assert_eq!(resp.status(), 302);

    {
        let rules = app
            .with_db(pangolin_core::db::list_ip_rules)
            .await
            .expect("the query ran")
            .expect("the rows were read");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].scope, "global");
        assert_eq!(rules[0].kind, RuleKind::Blacklist);
        assert_eq!(rules[0].cidr, "203.0.113.0/24");
        assert_eq!(rules[0].note.as_deref(), Some("scrapers"));
    }

    // The rule reaches the index (the global rule applies to
    // every site).
    let resp = api_handle_delete_rule(
        &app,
        "global".into(),
        "blacklist".into(),
        "203.0.113.0/24".into(),
        "csrf",
        Lang::En,
    )
    .await
    .expect("delete rule");
    assert_eq!(resp.status(), 200);
    let rules = app
        .with_db(pangolin_core::db::list_ip_rules)
        .await
        .expect("the query ran")
        .expect("the rows were read");
    assert!(rules.is_empty());
}

#[tokio::test]
async fn a_malformed_cidr_is_not_stored() {
    let (_dir, app) = make_test_app();
    let body = b"scope=global&kind=blacklist&cidr=not-an-ip";
    let resp = handle_add_rule(&app, body, "csrf", Lang::En)
        .await
        .expect("add rule");
    assert_eq!(resp.status(), 302);
    let rules = app
        .with_db(pangolin_core::db::list_ip_rules)
        .await
        .expect("the query ran")
        .expect("the rows were read");
    assert!(rules.is_empty());
}

#[tokio::test]
async fn a_rule_for_an_unknown_scope_is_not_stored() {
    // A rule scoped to a site that does not exist would never
    // apply — the form only offers the existing sites.
    let (_dir, app) = make_test_app();
    let body = b"scope=ghost&kind=blacklist&cidr=203.0.113.0/24";
    let resp = handle_add_rule(&app, body, "csrf", Lang::En)
        .await
        .expect("add rule");
    assert_eq!(resp.status(), 302);
    let rules = app
        .with_db(pangolin_core::db::list_ip_rules)
        .await
        .expect("the query ran")
        .expect("the rows were read");
    assert!(rules.is_empty());
}

#[test]
fn policy_parses_the_form_fields() {
    let params = form(&[
        ("rate_limit_enabled", "on"),
        ("rate_limit_req_limit", "100"),
        ("rate_limit_req_window_secs", "60"),
        ("rate_limit_page_limit", "500"),
        ("rate_limit_page_window_secs", "3600"),
        ("rate_limit_ip_capacity", "16384"),
        ("rate_limit_throttle_capacity", "65536"),
        ("rate_limit_throttle_secs", "600"),
    ]);
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_none(), "{:?}", parsed.error);
    assert!(parsed.present);
    assert!(parsed.policy.enabled);
    assert_eq!(parsed.policy.req_limit, 100);
    assert_eq!(parsed.policy.page_limit, 500);
    assert_eq!(parsed.policy.ip_capacity, 16384);
}

/// A form that carries no bot field at all leaves the stored list
/// untouched — an API client that predates the feature must not
/// wipe it (issue #131).
#[test]
fn a_form_without_the_bot_list_keeps_the_stored_list() {
    let params = form(&[("rate_limit_req_limit", "10")]);
    assert_eq!(parse_bot_limits(&params), None);
}

/// The marker field is what distinguishes "the operator un-checked
/// everything" from "the submission said nothing about the list".
#[test]
fn the_marker_field_empties_the_list() {
    let params = form(&[(BOT_LIMIT_APPLIED_FIELD, "1")]);
    assert_eq!(parse_bot_limits(&params), Some(BTreeSet::new()));
}

/// The checked boxes are the site's list.
#[test]
fn the_checked_boxes_are_the_bot_list() {
    let params = form(&[
        (BOT_LIMIT_APPLIED_FIELD, "1"),
        ("rate_limit_bot_gptbot", "on"),
        ("rate_limit_bot_ccbot", "on"),
    ]);
    let bots = parse_bot_limits(&params).expect("the form carried the list");
    assert_eq!(
        bots,
        ["ccbot".to_string(), "gptbot".to_string()]
            .into_iter()
            .collect::<BTreeSet<String>>()
    );
}

/// An id that is not safe as a form field name is dropped — it
/// could never have been submitted by the rendered form.
#[test]
fn an_unsafe_bot_id_is_dropped() {
    let mut params = form(&[(BOT_LIMIT_APPLIED_FIELD, "1")]);
    params.insert("rate_limit_bot_good".into(), "on".into());
    params.insert("rate_limit_bot_bad id".into(), "on".into());
    params.insert("rate_limit_bot_bad\"id".into(), "on".into());
    let bots = parse_bot_limits(&params).expect("the form carried the list");
    assert_eq!(
        bots,
        ["good".to_string()]
            .into_iter()
            .collect::<BTreeSet<String>>()
    );
}

/// The marker's **value** decides, not its mere presence: a client
/// that sends `rate_limit_bots_applied=0` meant "not applied", and
/// reading it as "applied" would empty the site's list.
#[test]
fn a_falsy_marker_does_not_apply_the_list() {
    let params = form(&[(BOT_LIMIT_APPLIED_FIELD, "0")]);
    assert_eq!(parse_bot_limits(&params), None);
}

/// The same goes for a per-bot field: `rate_limit_bot_gptbot=0`
/// means "not checked", not "checked".
#[test]
fn a_falsy_bot_field_is_not_checked() {
    let params = form(&[
        (BOT_LIMIT_APPLIED_FIELD, "1"),
        ("rate_limit_bot_gptbot", "0"),
        ("rate_limit_bot_ccbot", "on"),
    ]);
    let bots = parse_bot_limits(&params).expect("the form carried the list");
    assert_eq!(
        bots,
        ["ccbot".to_string()]
            .into_iter()
            .collect::<BTreeSet<String>>()
    );
}

/// The stored ids the form cannot show survive a save: the
/// operator has no way to manage them through the form, so an
/// unrelated save must not silently drop them.
#[test]
fn the_stored_ids_the_form_cannot_show_survive_a_save() {
    let submitted: BTreeSet<String> = ["gptbot".to_string()].into_iter().collect();
    let stored: BTreeSet<String> = ["gptbot".to_string(), "my.bot".to_string()]
        .into_iter()
        .collect();
    // The form shows `gptbot` (it is in the registry and its id is
    // safe) but not `my.bot`.
    let renderable: BTreeSet<String> = ["gptbot".to_string()].into_iter().collect();
    let merged = merge_bot_list(&submitted, &stored, &renderable);
    assert_eq!(
        merged,
        ["gptbot".to_string(), "my.bot".to_string()]
            .into_iter()
            .collect::<BTreeSet<String>>()
    );
}

/// A stored id the form *can* show follows the form: unticking the
/// box removes the bot.
#[test]
fn an_unticked_renderable_bot_is_removed() {
    let submitted: BTreeSet<String> = BTreeSet::new();
    let stored: BTreeSet<String> = ["gptbot".to_string()].into_iter().collect();
    let renderable: BTreeSet<String> = ["gptbot".to_string()].into_iter().collect();
    assert!(merge_bot_list(&submitted, &stored, &renderable).is_empty());
}

/// The marker is never mistaken for a bot id — its name does not
/// start with the per-bot prefix.
#[test]
fn the_marker_is_not_a_bot_id() {
    assert!(!BOT_LIMIT_APPLIED_FIELD.starts_with(BOT_LIMIT_FIELD_PREFIX));
    let params = form(&[(BOT_LIMIT_APPLIED_FIELD, "1")]);
    let bots = parse_bot_limits(&params).expect("the form carried the list");
    assert!(bots.is_empty());
}

#[test]
fn policy_rejects_out_of_range_values() {
    let base = vec![
        ("rate_limit_req_limit", "1"),
        ("rate_limit_req_window_secs", "60"),
        ("rate_limit_page_limit", "1"),
        ("rate_limit_page_window_secs", "60"),
        ("rate_limit_ip_capacity", "1024"),
        ("rate_limit_throttle_capacity", "1024"),
        ("rate_limit_throttle_secs", "60"),
    ];
    let mut params = form(&base);
    params.insert("rate_limit_ip_capacity".into(), "999999999".into());
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_some());
    // The fields that parsed are kept — the operator only has to
    // fix the one that was wrong.
    assert_eq!(parsed.policy.req_limit, 1);

    let mut params = form(&base);
    params.insert("rate_limit_req_window_secs".into(), "0".into());
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_some());

    let mut params = form(&base);
    params.insert("rate_limit_req_limit".into(), "nope".into());
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_some());
}

#[test]
fn the_custom_429_page_is_read_from_the_form() {
    let mut params = form(&[
        ("rate_limit_req_limit", "10"),
        ("rate_limit_custom_429_body", "<h1>Slow down</h1>"),
    ]);
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_none(), "{:?}", parsed.error);
    assert_eq!(
        parsed.policy.custom_429_body.as_deref(),
        Some("<h1>Slow down</h1>")
    );

    // An empty body means "use the built-in default page".
    params.insert("rate_limit_custom_429_body".into(), "   ".into());
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_none(), "{:?}", parsed.error);
    assert_eq!(parsed.policy.custom_429_body, None);

    // An oversized body is rejected.
    params.insert(
        "rate_limit_custom_429_body".into(),
        "x".repeat(MAX_CUSTOM_429_BYTES + 1),
    );
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_some());
}

#[test]
fn the_custom_403_page_is_read_from_the_form() {
    let mut params = form(&[
        ("rate_limit_req_limit", "10"),
        ("custom_403_body", "<h1>Blocked</h1>"),
    ]);
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_none(), "{:?}", parsed.error);
    assert_eq!(
        parsed.policy.custom_403_body.as_deref(),
        Some("<h1>Blocked</h1>")
    );

    // An empty body means "use the built-in default page".
    params.insert("custom_403_body".into(), "   ".into());
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_none(), "{:?}", parsed.error);
    assert_eq!(parsed.policy.custom_403_body, None);

    // An oversized body is rejected.
    params.insert(
        "custom_403_body".into(),
        "x".repeat(MAX_CUSTOM_403_BYTES + 1),
    );
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_some());
}

#[test]
fn a_form_without_any_rate_limit_field_is_ignored() {
    // An API client that predates the feature must keep working:
    // no field → no policy → the existing one is left alone.
    let params = form(&[("name", "site")]);
    let parsed = parse_policy(&params);
    assert!(!parsed.present);
    assert!(parsed.error.is_none());
}

#[test]
fn policy_without_the_checkbox_is_disabled() {
    let params = form(&[
        ("rate_limit_req_limit", "1"),
        ("rate_limit_req_window_secs", "60"),
        ("rate_limit_page_limit", "1"),
        ("rate_limit_page_window_secs", "60"),
        ("rate_limit_ip_capacity", "1024"),
        ("rate_limit_throttle_capacity", "1024"),
        ("rate_limit_throttle_secs", "60"),
    ]);
    let parsed = parse_policy(&params);
    assert!(parsed.error.is_none(), "{:?}", parsed.error);
    assert!(!parsed.policy.enabled);
}

#[test]
fn cidr_is_normalized() {
    assert_eq!(normalize_cidr("10.0.0.0/8").unwrap(), "10.0.0.0/8");
    assert_eq!(normalize_cidr("1.2.3.4").unwrap(), "1.2.3.4");
    assert!(normalize_cidr("nope").is_err());
}

#[test]
fn rule_id_is_the_natural_key() {
    assert_eq!(
        rule_id("global", RuleKind::Blacklist, "10.0.0.0/8"),
        "global|blacklist|10.0.0.0/8"
    );
}
