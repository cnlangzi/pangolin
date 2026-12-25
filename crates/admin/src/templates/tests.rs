use super::CertsNewTemplate;
use super::LoginTemplate;
use super::SitesNewTemplate;
use super::SitesTableView;
use super::dashboard::ActivityRow;
use super::dashboard::DashboardTemplate;
use super::relative_time;
use crate::i18n::Lang;
use askama::Template;
use chrono::{Duration, Utc};
use pangolin_core::ratelimit::RateLimitPolicy;
use pangolin_core::types::HostMode;
use pangolin_core::types::Site;

#[test]
fn relative_time_buckets() {
    let now = Utc::now();
    // The English wording must not change.
    assert_eq!(
        relative_time(now - Duration::seconds(5), now, Lang::En),
        "5s ago"
    );
    assert_eq!(
        relative_time(now - Duration::seconds(59), now, Lang::En),
        "59s ago"
    );
    assert_eq!(
        relative_time(now - Duration::seconds(60), now, Lang::En),
        "1m ago"
    );
    assert_eq!(
        relative_time(now - Duration::minutes(59), now, Lang::En),
        "59m ago"
    );
    assert_eq!(
        relative_time(now - Duration::minutes(60), now, Lang::En),
        "1h ago"
    );
    assert_eq!(
        relative_time(now - Duration::hours(23), now, Lang::En),
        "23h ago"
    );
    assert_eq!(
        relative_time(now - Duration::hours(24), now, Lang::En),
        "1d ago"
    );
    assert_eq!(
        relative_time(now - Duration::days(30), now, Lang::En),
        "30d ago"
    );
    // Clock skew falls back to a literal string rather than printing
    // a negative number.
    assert_eq!(
        relative_time(now + Duration::seconds(10), now, Lang::En),
        "in the future"
    );
}

#[test]
fn relative_time_buckets_in_every_language() {
    let now = Utc::now();
    // Every language renders the same buckets; only the wording
    // differs. The English wording is pinned by
    // `relative_time_buckets`, the Chinese one by the table below.
    //
    // The lookup is an exhaustive `match` on purpose: a new
    // `Lang` variant does not compile until it comes with its
    // wording, so a third language cannot slip past this test.
    let wording = |lang: Lang| -> (&'static str, &'static str, &'static str) {
        match lang {
            Lang::En => ("5s ago", "1d ago", "in the future"),
            Lang::ZhCn => ("5 秒前", "1 天前", "时间在未来"),
        }
    };
    for lang in Lang::ALL {
        let (seconds, days, future) = wording(lang);
        assert_eq!(
            relative_time(now - Duration::seconds(5), now, lang),
            seconds
        );
        assert_eq!(relative_time(now - Duration::hours(24), now, lang), days);
        assert_eq!(
            relative_time(now + Duration::seconds(10), now, lang),
            future
        );
    }
}

// ─── The dashboard shell ─────────────────────────────────────────────────────

/// The top bar's markup.
fn app_bar(html: &str) -> &str {
    let start = html
        .find("<header")
        .unwrap_or_else(|| panic!("the page carries the top bar"));
    let rest = &html[start..];
    let end = rest
        .find("</header>")
        .unwrap_or_else(|| panic!("the top bar is closed"))
        + "</header>".len();
    &rest[..end]
}

/// The sidebar — the desktop navigation and the mobile drawer are
/// the same panel.
fn sidebar(html: &str) -> &str {
    let start = html
        .find("<aside")
        .unwrap_or_else(|| panic!("the page carries the sidebar"));
    let rest = &html[start..];
    let end = rest
        .find("</aside>")
        .unwrap_or_else(|| panic!("the sidebar is closed"))
        + "</aside>".len();
    &rest[..end]
}

/// The sidebar's destination list.
fn sidebar_nav(html: &str) -> &str {
    let bar = sidebar(html);
    let start = bar
        .find("<nav")
        .unwrap_or_else(|| panic!("the sidebar carries the destinations"));
    let rest = &bar[start..];
    let end = rest
        .find("</nav>")
        .unwrap_or_else(|| panic!("the destination list is closed"))
        + "</nav>".len();
    &rest[..end]
}

/// The menu toggle — the top bar's first button that is not a form's
/// submit button.
///
/// The account menu's sign-out button is inside a form; the toggle is
/// not. The lookup does not go by a marker, so the test also sees the
/// bar of an older build.
fn menu_toggle(bar: &str) -> &str {
    let mut forms = 0usize;
    let mut rest = bar;
    while let Some(start) = rest.find('<') {
        let after = &rest[start..];
        let end = after
            .find('>')
            .unwrap_or_else(|| panic!("the tag is closed"))
            + 1;
        let tag = &after[..end];
        if tag.starts_with("<form") {
            forms += 1;
        } else if tag.starts_with("</form") {
            forms = forms.saturating_sub(1);
        } else if tag.starts_with("<button") && forms == 0 {
            return tag;
        }
        rest = &after[end..];
    }
    panic!("the top bar carries the menu button")
}

/// Every anchor of a region: its href and its whole tag.
fn anchors(region: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = region;
    while let Some(start) = rest.find("<a ") {
        let after = &rest[start..];
        let end = after
            .find("</a>")
            .unwrap_or_else(|| panic!("the anchor is closed"))
            + "</a>".len();
        let tag = &after[..end];
        out.push((attribute(tag, "href"), tag.to_string()));
        rest = &after[end..];
    }
    out
}

/// The value of one attribute of a tag.
fn attribute(tag: &str, name: &str) -> String {
    let needle = format!("{name}=\"");
    let start = tag
        .find(&needle)
        .unwrap_or_else(|| panic!("the tag carries {name}"))
        + needle.len();
    let end = start
        + tag[start..]
            .find('"')
            .unwrap_or_else(|| panic!("the {name} attribute is closed"));
    tag[start..end].to_string()
}

/// The value of one attribute of a tag, or an empty string when the
/// tag does not carry it.
fn optional_attribute(tag: &str, name: &str) -> String {
    let needle = format!("{name}=\"");
    let Some(at) = tag.find(&needle) else {
        return String::new();
    };
    let start = at + needle.len();
    let end = start + tag[start..].find('"').unwrap_or(0);
    tag[start..end].to_string()
}

/// The language entries of a page: the buttons of the forms that
/// post to `/lang/{code}`.
fn language_entries(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("<form") {
        let after = &rest[start..];
        let end = after
            .find("</form>")
            .unwrap_or_else(|| panic!("the form is closed"))
            + "</form>".len();
        let form = &after[..end];
        if form.contains("/lang/") {
            let button_at = form
                .find("<button")
                .unwrap_or_else(|| panic!("the language form has a button"));
            let button = &form[button_at..];
            let tag = &button[..button.find('>').expect("the button is closed") + 1];
            out.push((attribute(form, "action"), tag.to_string()));
        }
        rest = &after[end..];
    }
    out
}

/// The shared language list is legible in both containers it is placed
/// in — the sidebar's account panel and the login page's switcher.
///
/// The entries carry a light and a dark colour each: the panels they
/// sit in follow the theme, so a colour that only works on the dark
/// one would be white-on-white on the light one.
#[test]
fn the_language_list_follows_the_theme_in_both_containers() {
    let login = LoginTemplate {
        next: "",
        error: "",
        lang: Lang::En,
    }
    .render()
    .expect("the login page renders");
    let page = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let rail = sidebar(&page);

    for (name, html) in [("the login page", login.as_str()), ("the sidebar", rail)] {
        for (action, tag) in language_entries(html) {
            let class = attribute(&tag, "class");
            assert!(
                class.contains("text-slate-"),
                "{name}: the language entry {action} has no colour: {class}"
            );
            assert!(
                class.contains("dark:text-"),
                "{name}: the language entry {action} does not follow the theme: {class}"
            );
        }
    }
}

/// The dashboard shell's contract.
///
/// The sidebar is the only navigation the operator has, so its shape
/// is pinned here: the destinations are written once, every group is
/// reachable, no label wraps, the active entry is marked for a screen
/// reader, and the menu button says what it controls.
#[test]
fn the_sidebar_keeps_its_contract() {
    let html = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");

    assert_eq!(
        html.matches("<aside").count(),
        1,
        "the destinations must live in one sidebar: {html}"
    );

    let panel = sidebar(&html);
    assert!(
        panel.contains("data-nav-panel"),
        "the sidebar is not marked as the drawer: {panel}"
    );
    assert!(
        panel.contains("id=\"nav-drawer\""),
        "the drawer has no id: {panel}"
    );

    let nav = sidebar_nav(&html);
    for href in [
        "/",
        "/sites",
        "/domains",
        "/tun",
        "/certs",
        "/dns",
        "/traffic",
        "/ratelimit",
        "/logs",
        "/logs/bots",
        "/logs/referers",
        "/logs/tun",
        "/settings",
    ] {
        assert!(
            nav.contains(&format!("href=\"{href}\"")),
            "the sidebar does not reach {href}: {nav}"
        );
    }
    for label in ["Resources", "Observability", "System"] {
        assert!(
            nav.contains(label),
            "the sidebar does not name the {label} group: {nav}"
        );
    }

    // No label wraps: every anchor of the list is nowrap, so a long
    // label stays on one line.
    for (href, tag) in anchors(nav) {
        let class = attribute(&tag, "class");
        assert!(
            class.contains("whitespace-nowrap"),
            "the nav anchor {href} wraps: {class}"
        );
        assert!(
            class.contains("py-3"),
            "the nav anchor {href} is not a touch target: {class}"
        );
    }

    // The active entry is marked for a screen reader, and only it.
    let current: Vec<String> = anchors(nav)
        .into_iter()
        .filter(|(_, tag)| tag.contains("aria-current=\"page\""))
        .map(|(href, _)| href)
        .collect();
    assert_eq!(
        current,
        vec!["/certs".to_string()],
        "the current entry is marked: {nav}"
    );

    // The menu button says what it controls, and it starts closed.
    let bar = app_bar(&html);
    let button = menu_toggle(bar);
    assert_eq!(
        optional_attribute(button, "aria-expanded"),
        "false",
        "the menu button starts closed: {button}"
    );
    assert_eq!(
        optional_attribute(button, "aria-controls"),
        "nav-drawer",
        "the menu button does not name the drawer: {button}"
    );
    assert!(
        html.contains("data-nav-backdrop"),
        "the overlay drawer has no backdrop: {html}"
    );
}

/// Every destination marks itself as the current page — and only
/// itself.
///
/// The four log pages are ordinary sidebar entries, so each one marks
/// its own href.
#[test]
fn the_current_destination_is_the_only_one_marked() {
    for (active_nav, path) in [
        ("dashboard", "/"),
        ("sites", "/sites"),
        ("domains", "/domains"),
        ("tun", "/tun"),
        ("certs", "/certs"),
        ("dns", "/dns"),
        ("traffic", "/traffic"),
        ("ratelimit", "/ratelimit"),
        ("logs", "/logs"),
        ("logs-bots", "/logs/bots"),
        ("logs-referers", "/logs/referers"),
        ("logs-tun", "/logs/tun"),
        ("settings", "/settings"),
    ] {
        let html = CertsNewTemplate {
            error: None,
            active_nav,
            lang: Lang::En,
        }
        .render()
        .expect("the page renders");
        let nav = sidebar_nav(&html);

        let current: Vec<String> = anchors(nav)
            .into_iter()
            .filter(|(_, tag)| tag.contains("aria-current=\"page\""))
            .map(|(href, _)| href)
            .collect();
        assert_eq!(
            current,
            vec![path.to_string()],
            "the {active_nav} page marks the current entry: {nav}"
        );
    }
}

/// The log pages are named by their own title keys, in the operator's
/// language.
#[test]
fn the_sidebar_names_the_log_pages_in_every_language() {
    let english = CertsNewTemplate {
        error: None,
        active_nav: "logs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let chinese = CertsNewTemplate {
        error: None,
        active_nav: "logs",
        lang: Lang::ZhCn,
    }
    .render()
    .expect("the page renders");

    for (html, titles) in [
        (
            &english,
            ["Access logs", "Bot logs", "Referral logs", "Tunnel logs"],
        ),
        (&chinese, ["访问日志", "爬虫日志", "来源日志", "隧道日志"]),
    ] {
        let nav = sidebar_nav(html);
        for title in titles {
            assert!(
                nav.contains(&format!(">{title}</span>")) || nav.contains(&format!(">{title}</a>")),
                "the sidebar does not name {title}: {nav}"
            );
        }
    }
}

/// The sidebar holds one account menu, and its panel holds the
/// language list and the sign-out form.
///
/// The sign-out is a POST that carries the CSRF token, and it keeps
/// the red styling.
#[test]
fn the_account_menu_holds_the_language_list_and_the_sign_out() {
    let html = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let rail = sidebar(&html);

    let logout = rail
        .find("action=\"/logout\"")
        .unwrap_or_else(|| panic!("the sidebar holds the sign-out form"));
    let start = rail[..logout]
        .rfind("<details")
        .unwrap_or_else(|| panic!("the sidebar holds the account menu"));
    let end = rail[start..]
        .find("</details>")
        .unwrap_or_else(|| panic!("the account menu is closed"))
        + "</details>".len();
    let menu = &rail[start..start + end];

    // The sign-out: a POST to /logout, carrying the CSRF token.
    assert!(
        menu.contains("action=\"/logout\""),
        "the account menu has no sign-out form: {menu}"
    );
    assert!(
        menu.contains("name=\"_csrf\""),
        "the sign-out form carries no CSRF token: {menu}"
    );

    // One language entry per available language.
    for code in ["en", "zh-CN"] {
        assert!(
            menu.contains(&format!("action=\"/lang/{code}\"")),
            "the account menu does not offer {code}: {menu}"
        );
    }

    // The sign-out keeps the red styling.
    let logout_at = menu
        .find("action=\"/logout\"")
        .unwrap_or_else(|| panic!("the menu holds the sign-out form"));
    let button_at = menu[logout_at..]
        .find("<button")
        .unwrap_or_else(|| panic!("the sign-out form has a button"))
        + logout_at;
    let button = &menu[button_at..];
    let class = attribute(
        &button[..button.find('>').expect("the button is closed")],
        "class",
    );
    assert!(
        class.contains("text-red-400") && class.contains("hover:text-red-300"),
        "the sign-out lost its styling: {class}"
    );
}

/// The collapsed rail must not clip the account panel.
///
/// The panel is wider than the icon rail. `overflow: hidden` on the
/// sidebar cut the language list and the sign-out off at the rail's
/// edge, so the operator could not read them.
#[test]
fn the_collapsed_rail_does_not_clip_the_account_menu() {
    let html = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let drawer = sidebar(&html);
    let aside_tag = &drawer[..drawer.find('>').expect("the sidebar tag is closed")];
    let class = attribute(aside_tag, "class");
    let classes: Vec<&str> = class.split_whitespace().collect();
    assert!(
        !classes.contains(&"lg:overflow-hidden"),
        "the collapsed rail still clips the account panel: {classes:?}"
    );
    assert!(
        classes.contains(&"lg:overflow-visible"),
        "the account panel cannot open past the collapsed rail: {classes:?}"
    );
    let logout = drawer
        .find("action=\"/logout\"")
        .expect("the sidebar holds the sign-out form");
    let menu_at = drawer[..logout]
        .rfind("<details")
        .expect("the sidebar holds the account menu");
    let panel = &drawer[menu_at..];
    assert!(
        panel.contains("w-56") && panel.contains("absolute"),
        "the account panel is no longer the floating menu: {panel}"
    );
}

/// Only the section of the current page opens with the page.
///
/// Several open sections made the destination list tall enough to
/// scroll. One open section keeps the list short.
#[test]
fn only_the_section_of_the_current_page_opens() {
    let certs = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let nav = sidebar_nav(&certs);
    let sections: Vec<&str> = nav.split("<details data-nav-section").skip(1).collect();
    assert_eq!(
        sections.len(),
        3,
        "the sidebar does not fold its three sections: {nav}"
    );
    assert!(
        sections[0].starts_with(" class=\"group\" open"),
        "the resources section stays closed on the certificates page: {}",
        sections[0]
    );
    assert!(
        !sections[1].contains(" open"),
        "observability opens beside resources: {}",
        sections[1]
    );
    assert!(
        !sections[2].contains(" open"),
        "system opens beside resources: {}",
        sections[2]
    );

    let overview = CertsNewTemplate {
        error: None,
        active_nav: "dashboard",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let overview_nav = sidebar_nav(&overview);
    assert!(
        !overview_nav.contains("data-nav-section class=\"group\" open"),
        "a section opens on Overview: {overview_nav}"
    );
}

/// The sidebar stays in the viewport: the brand and the account menu
/// are pinned, and only the destination list scrolls when it does not
/// fit. A rail that scrolled away with the page left a gap under
/// Account.
#[test]
fn the_desktop_sidebar_stays_pinned_and_only_the_list_scrolls() {
    let html = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let drawer = sidebar(&html);

    for (href, tag) in anchors(sidebar_nav(&html)) {
        let class = attribute(&tag, "class");
        assert!(
            class.contains("py-3") && class.contains("lg:py-2"),
            "the drawer row {href} lost its touch target or its desktop height: {class}"
        );
    }
    let aside_tag = &drawer[..drawer.find('>').expect("the sidebar tag is closed")];
    let class = attribute(aside_tag, "class");
    let classes: Vec<&str> = class.split_whitespace().collect();
    let nav_tag_end = drawer
        .find("<nav")
        .expect("the sidebar carries the destinations");
    let nav_open = &drawer[nav_tag_end..drawer[nav_tag_end..].find('>').unwrap() + nav_tag_end];
    assert!(
        classes.contains(&"h-screen")
            && classes.contains(&"lg:sticky")
            && classes.contains(&"lg:overflow-visible"),
        "the desktop sidebar does not stay pinned to the viewport: {classes:?}"
    );
    assert!(
        !classes.contains(&"lg:relative"),
        "the desktop sidebar still leaves the viewport on scroll: {classes:?}"
    );
    assert!(
        nav_open.contains("overflow-y-auto") && nav_open.contains("min-h-0"),
        "the destination list cannot scroll inside the pinned rail: {nav_open}"
    );
    assert!(
        html.contains("data-nav-collapse") && !html.contains("syncNavStick"),
        "the sidebar still drops its pin when the list is tall: {html}"
    );
}

/// The collapse control sits on the vertical divider, centered in the
/// viewport, so it stays reachable while the page scrolls.
#[test]
fn the_collapse_control_sits_on_the_sidebar_divider() {
    let html = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let start = html
        .find("<button type=\"button\" data-nav-collapse")
        .expect("the page carries the collapse control");
    let end = html[start..]
        .find('>')
        .map(|i| start + i)
        .unwrap_or(html.len());
    let tag = &html[start..end];
    let classes = attribute(tag, "class");
    assert!(
        classes.contains("top-1/2")
            && classes.contains("left-16")
            && classes.contains("-translate-x-1/2"),
        "the collapse control is not on the divider: {classes}"
    );
}

/// An activity row with a long URL must be allowed to shrink, or the
/// Overview stretches past a phone viewport.
///
/// A flex item's default `min-width: auto` is the min-content size of
/// its text. An ACME error that carries a URL with no spaces is one
/// long token, so without `min-w-0` the row — and the page — grow
/// past the screen.
#[test]
fn the_activity_row_can_shrink_beside_a_long_url() {
    let html = DashboardTemplate {
        site_count: 0,
        domain_count: 0,
        online_tun_count: 0,
        total_tun_count: 0,
        cert_count: 0,
        cert_in_flight_count: 0,
        cert_failed_count: 0,
        activity: vec![ActivityRow {
            when: "1s ago".to_string(),
            kind: "ACME".to_string(),
            message: "https://dnspod.tencentcloudapi.com/very/long/path/without/spaces".to_string(),
            is_error: true,
        }],
        traffic_rps: "0.0".to_string(),
        traffic_error_pct: "0.00%".to_string(),
        traffic_active: 0,
        blocked: vec![],
        cache_stats: pangolin_core::CacheStats::default(),
        active_nav: "dashboard",
        lang: Lang::En,
    }
    .render()
    .expect("the overview renders");

    assert!(
        html.contains("id=\"dashboard-activity\""),
        "the activity panel is missing: {html}"
    );
    assert!(
        html.contains("min-w-0 flex-1") && html.contains("break-words"),
        "the activity message cannot shrink: {html}"
    );
    assert!(
        html.contains("class=\"min-w-0 w-full px-4"),
        "the overview main cannot shrink: {html}"
    );
    assert!(
        !html.contains("lg:col-span-4"),
        "the activity feed is still a side column: {html}"
    );
    assert!(
        !html.contains("max-w-7xl"),
        "the overview main is still capped: {html}"
    );
}

/// Blocked clients sit above Recent ACME activity.
///
/// The blocked list is the live attack view; the activity feed is
/// the longer log and stays at the bottom of the Overview.
#[test]
fn blocked_clients_sit_above_recent_acme_activity() {
    let html = DashboardTemplate {
        site_count: 0,
        domain_count: 0,
        online_tun_count: 0,
        total_tun_count: 0,
        cert_count: 0,
        cert_in_flight_count: 0,
        cert_failed_count: 0,
        activity: vec![ActivityRow {
            when: "1s ago".to_string(),
            kind: "ACME".to_string(),
            message: "order-created".to_string(),
            is_error: false,
        }],
        traffic_rps: "0.0".to_string(),
        traffic_error_pct: "0.00%".to_string(),
        traffic_active: 0,
        blocked: vec![],
        cache_stats: pangolin_core::CacheStats::default(),
        active_nav: "dashboard",
        lang: Lang::En,
    }
    .render()
    .expect("the overview renders");

    let blocked = html
        .find("id=\"dashboard-blocked\"")
        .expect("the blocked-clients panel is on the overview");
    let activity = html
        .find("id=\"dashboard-activity\"")
        .expect("the activity panel is on the overview");
    assert!(
        blocked < activity,
        "Blocked clients must sit above Recent ACME activity: {html}"
    );
}

/// The brand lockup is the mark, Pangolin, and the smaller byline.
#[test]
fn the_brand_lockup_carries_the_kynocdn_byline() {
    let html = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let rail = sidebar(&html);
    assert!(
        rail.contains("/assets/logo.png"),
        "the sidebar does not show the KynoCDN mark: {rail}"
    );
    assert!(
        rail.contains("width=\"24\" height=\"24\"") && rail.contains("w-6 h-6 max-w-none"),
        "the sidebar mark is not 24 pixels: {rail}"
    );
    assert!(
        rail.contains("by KynoCDN"),
        "the sidebar brand has no byline: {rail}"
    );
    assert!(
        html.contains("data-nav-collapse"),
        "the sidebar has no collapse control: {html}"
    );
    assert!(
        rail.contains("lg:w-16"),
        "the desktop sidebar does not open as an icon rail: {rail}"
    );
    assert!(
        rail.contains("data-nav-label class=\"lg:hidden"),
        "the desktop sidebar still shows its labels by default: {rail}"
    );
    assert!(
        html.contains("pangolin.nav.collapsed"),
        "the sidebar does not restore a stored collapse choice before paint: {html}"
    );
    assert!(
        html.contains("href=\"/favicon.ico\""),
        "the page does not name the favicon: {html}"
    );

    let login = LoginTemplate {
        next: "",
        error: "",
        lang: Lang::En,
    }
    .render()
    .expect("the login page renders");
    assert!(
        login.contains("/assets/logo.png") && login.contains("by KynoCDN"),
        "the login page does not carry the brand lockup: {login}"
    );
}

/// The login language switcher is page chrome in the corner.
///
/// A switcher parked between the mark and the title is the only
/// right-aligned control on a centred page, and it reads as a stray
/// label.
#[test]
fn the_login_language_switcher_sits_in_the_page_corner() {
    let login = LoginTemplate {
        next: "",
        error: "",
        lang: Lang::En,
    }
    .render()
    .expect("the login page renders");

    assert!(
        login.contains("data-login-lang"),
        "the login page has no corner slot for the language switcher: {login}"
    );
    let mark = login
        .find("width=\"64\"")
        .expect("the login page shows the mark");
    let title = login.find("<h1").expect("the login page has a title");
    assert!(
        !login[mark..title].contains("<details"),
        "the language switcher still sits between the mark and the title: {login}"
    );
    let slot = login
        .find("data-login-lang")
        .expect("the corner slot is marked");
    assert!(
        login[slot..].contains("<details"),
        "the corner slot does not hold the language switcher: {login}"
    );
}

/// A site whose backend is a long `file://` URL must truncate inside
/// the mobile card, or the Sites list stretches past a phone viewport.
#[test]
fn the_sites_list_truncates_a_long_backend_on_a_narrow_card() {
    let now = Utc::now();
    let html = SitesTableView {
        sites: vec![Site {
            name: "html".to_string(),
            backend: "file:///Users/geax/code/geax/github.com/yaitoo/proxy/cmd/mux/yaitoo"
                .to_string(),
            enabled: true,
            created_at: now,
            updated_at: now,
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 1,
        }],
        active_nav: "sites",
        lang: Lang::En,
    }
    .render()
    .expect("the sites table renders");

    assert!(
        html.contains("min-w-0 truncate max-w-full"),
        "the mobile backend cell cannot shrink: {html}"
    );
}

/// The form header uses the list-page buttons, one row above the tabs.
///
/// A compact control on the tab row shared a baseline with the tabs.
/// The page action is the same primary button the list pages use, and
/// it sits above the underline row so the two stay distinct.
#[test]
fn the_form_header_buttons_match_the_list_page_and_sit_above_the_tabs() {
    let certs = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the certificate form renders");
    assert_header_actions_match_the_list_page(&certs, "certificate");

    let sites = SitesNewTemplate {
        site: None,
        action: "create",
        error: None,
        field_error: None,
        active_nav: "sites",
        tunnels: Vec::new(),
        rate_limit: RateLimitPolicy::default(),
        known_bots: Vec::new(),
        rate_limit_bots: Default::default(),
        provider_view: Default::default(),
        providers: Vec::new(),
        active_tab: "basic",
        lang: Lang::En,
    }
    .render()
    .expect("the site form renders");
    assert_header_actions_match_the_list_page(&sites, "site");
    // The `<noscript>` fallback names the tab hooks in its CSS rules, so a
    // search in the raw HTML finds the rule, not the element.
    let page = without_noscript(&sites);
    let actions_at = page
        .find("data-form-header-actions")
        .expect("the site form carries its header actions");
    let tabs_at = page
        .find("data-tab-strip")
        .expect("the site form carries its tab strip");
    assert!(
        actions_at < tabs_at,
        "the site form buttons are not above the tabs: {page}"
    );
    let nav_tag = tag_of(&page, "data-form-header-nav");
    assert!(
        nav_tag.contains("border-b"),
        "the site form lost the rule under the tabs: {nav_tag}"
    );
    let strip_tag = tag_of(&page, "data-tab-strip");
    assert!(
        !strip_tag.contains("border-b"),
        "the tab strip still draws a second rule inside the header: {strip_tag}"
    );
}

/// The header actions are the list-page buttons, not a shorter chip.
fn assert_header_actions_match_the_list_page(html: &str, page: &str) {
    let actions_at = html
        .find("data-form-header-actions")
        .unwrap_or_else(|| panic!("the {page} form has no header actions"));
    let actions = &html[actions_at..];
    let actions = actions
        .split("</div>")
        .next()
        .expect("the actions slot is closed");
    assert!(
        actions.contains("py-2.5") && actions.contains("shadow-sm"),
        "the {page} form header buttons are not the list-page primary: {actions}"
    );
    assert!(
        !actions.contains("h-8"),
        "the {page} form header still uses the compact button: {actions}"
    );
    assert!(
        actions.contains("rounded-lg border"),
        "the {page} form header cancel is not the secondary button: {actions}"
    );
}

/// The page's HTML without its `<noscript>` fallback block.
///
/// The block names the tab hooks in its CSS rules, so a search for
/// `data-tab-strip` in the raw HTML finds the rule, not the element.
fn without_noscript(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find("<noscript>") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find("</noscript>") else {
            return out;
        };
        rest = &rest[start + end + "</noscript>".len()..];
    }
    out.push_str(rest);
    out
}

/// The opening tag that carries the marker.
///
/// A marker at the end of the tag (`<div data-tab-strip>`) and one in the
/// middle of it (`<div data-form-header-nav class="…">`) both yield the
/// whole tag, so the classes on it can be read.
fn tag_of(html: &str, marker: &str) -> String {
    let at = html
        .find(marker)
        .unwrap_or_else(|| panic!("the page carries {marker}"));
    let open = html[..at].rfind('<').unwrap_or(0);
    let close = html[at..]
        .find('>')
        .map(|i| at + i + 1)
        .unwrap_or(html.len());
    html[open..close].to_string()
}
