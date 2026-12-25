use super::CertsNewTemplate;
use super::LoginTemplate;
use super::relative_time;
use crate::i18n::Lang;
use askama::Template;
use chrono::{Duration, Utc};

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

// ─── The application bar (issue #413) ────────────────────────────────────────

/// The application bar's markup.
fn app_bar(html: &str) -> &str {
    let start = html
        .find("<header")
        .unwrap_or_else(|| panic!("the page carries the application bar"));
    let rest = &html[start..];
    let end = rest
        .find("</header>")
        .unwrap_or_else(|| panic!("the application bar is closed"))
        + "</header>".len();
    &rest[..end]
}

/// The bar's navigation landmarks — the desktop row and the drawer.
///
/// The bar carries exactly two `<nav>` elements and they come in that
/// order. The lookup does not go by a marker: the test has to see the
/// bar of an older build too, so that a regression shows up as a
/// failed assertion and not as a missing region.
fn bar_navs(bar: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = bar;
    while let Some(start) = rest.find("<nav") {
        let after = &rest[start..];
        let end = after
            .find("</nav>")
            .unwrap_or_else(|| panic!("the navigation is closed"))
            + "</nav>".len();
        out.push(&after[..end]);
        rest = &after[end..];
    }
    out
}

/// The menu toggle — the bar's first button that is not a form's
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
    panic!("the bar carries the menu button")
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

/// The region without the Logs group — the anchors that are direct
/// children of the navigation.
///
/// The group sits in the middle of the list, so the entries before and
/// after it are the top-level ones. A bar without a group has no
/// nested entries at all.
fn without_group(region: &str) -> String {
    let Some(start) = region.find("<details") else {
        return region.to_string();
    };
    let rest = &region[start..];
    let end = rest
        .find("</details>")
        .unwrap_or_else(|| panic!("the Logs group is closed"))
        + "</details>".len();
    format!("{}{}", &region[..start], &rest[end..])
}

/// The Logs group's trigger tag.
fn group_trigger(region: &str) -> &str {
    let start = region
        .find("<summary")
        .unwrap_or_else(|| panic!("the region carries the Logs group"));
    let end = start
        + region[start..]
            .find(">")
            .unwrap_or_else(|| panic!("the trigger is closed"))
        + 1;
    &region[start..end]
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
/// in — the bar's account panel and the login page's switcher
/// (issue #413).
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
    let bar = app_bar(&page);

    for (name, html) in [("the login page", login.as_str()), ("the bar", bar)] {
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

/// The application bar's contract (issue #413, R22).
///
/// The bar is the only navigation the operator has, so its shape is
/// pinned here: no label wraps, the row carries at most ten top-level
/// entries, the desktop row and the drawer offer the same
/// destinations, the active entry is marked for a screen reader, and
/// the menu button says what it controls.
#[test]
fn the_application_bar_keeps_its_contract() {
    let html = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");

    let bar = app_bar(&html);
    let navs = bar_navs(bar);
    assert_eq!(
        navs.len(),
        2,
        "the bar carries the desktop row and the drawer: {bar}"
    );
    let desktop = navs[0];
    let drawer = navs[1];

    // The row carries the marker the layout names it by, and the
    // drawer the id the menu button controls.
    assert!(
        desktop.contains("data-nav-desktop"),
        "the desktop row is not marked: {desktop}"
    );
    assert!(
        drawer.contains("id=\"nav-drawer\""),
        "the drawer has no id: {drawer}"
    );

    // No label wraps: every anchor of the row is nowrap and does not
    // shrink, so the row stays on one line however long a label is.
    for (href, tag) in anchors(desktop) {
        let class = attribute(&tag, "class");
        assert!(
            class.contains("whitespace-nowrap"),
            "the nav anchor {href} wraps: {class}"
        );
        assert!(
            class.contains("shrink-0"),
            "the nav anchor {href} shrinks: {class}"
        );
    }

    // At most ten top-level entries: a new destination is a decision,
    // not a row that quietly grows past the bar's width.
    let top_level = anchors(&without_group(desktop));
    assert!(
        top_level.len() <= 10,
        "the row carries {} top-level entries: {desktop}",
        top_level.len()
    );

    // The drawer carries the same destinations as the row — the two
    // lists are one fragment, so they cannot drift apart.
    let mut row_hrefs: Vec<String> = anchors(desktop).into_iter().map(|(href, _)| href).collect();
    row_hrefs.sort();
    row_hrefs.dedup();
    let mut drawer_hrefs: Vec<String> = anchors(drawer).into_iter().map(|(href, _)| href).collect();
    drawer_hrefs.sort();
    drawer_hrefs.dedup();
    assert_eq!(
        row_hrefs, drawer_hrefs,
        "the row and the drawer offer different destinations: {html}"
    );

    // The active entry is marked for a screen reader, and only it.
    let current: Vec<String> = anchors(desktop)
        .into_iter()
        .filter(|(_, tag)| tag.contains("aria-current=\"page\""))
        .map(|(href, _)| href)
        .collect();
    assert_eq!(
        current,
        vec!["/certs".to_string()],
        "the current entry is marked: {desktop}"
    );

    // The menu button says what it controls, and it starts closed.
    let button = menu_toggle(bar);
    assert_eq!(
        optional_attribute(button, "aria-expanded"),
        "false",
        "the menu button starts closed: {button}"
    );
    assert_eq!(
        optional_attribute(button, "aria-controls"),
        attribute(drawer, "id"),
        "the menu button does not name the drawer: {button}"
    );
}

/// Every destination marks itself as the current page — and only
/// itself (issue #413, R7).
///
/// The four log pages mark their entry inside the Logs group, and the
/// group itself carries the active treatment for them.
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
        let navs = bar_navs(app_bar(&html));
        let desktop = navs[0];

        let current: Vec<String> = anchors(desktop)
            .into_iter()
            .filter(|(_, tag)| tag.contains("aria-current=\"page\""))
            .map(|(href, _)| href)
            .collect();
        assert_eq!(
            current,
            vec![path.to_string()],
            "the {active_nav} page marks the current entry: {desktop}"
        );

        // The Logs group carries the active treatment for the four log
        // pages, and for nothing else.
        let group_active = group_trigger(desktop).contains("border-accent-500");
        assert_eq!(
            group_active,
            active_nav.starts_with("logs"),
            "the Logs group is marked on the {active_nav} page: {desktop}"
        );
    }
}

/// The log pages are named by their own title keys, in the operator's
/// language (issue #413, R8).
#[test]
fn the_logs_group_names_the_log_pages_in_every_language() {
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
        let group = bar_navs(app_bar(html))[0];
        for title in titles {
            assert!(
                group.contains(&format!(">{title}</a>")),
                "the Logs group does not name {title}: {group}"
            );
        }
    }
}

/// The bar's right cluster holds one account menu, and its panel
/// holds the language list and the sign-out form (issue #413, R10).
///
/// The sign-out is a POST that carries the CSRF token, and it keeps
/// the red styling the drawer used to give it (R12).
#[test]
fn the_account_menu_holds_the_language_list_and_the_sign_out() {
    let html = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let bar = app_bar(&html);

    // The account menu of the desktop cluster — the disclosure in
    // front of the menu toggle.
    let toggle_at = bar
        .find(menu_toggle(bar))
        .unwrap_or_else(|| panic!("the toggle is in the bar"));
    let start = bar[..toggle_at]
        .rfind("<details")
        .unwrap_or_else(|| panic!("the cluster holds the account menu"));
    // The menu itself — not the rest of the bar behind it.
    let end = bar[start..]
        .find("</details>")
        .unwrap_or_else(|| panic!("the account menu is closed"))
        + "</details>".len();
    let menu = &bar[start..start + end];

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

/// The drawer is the bar's fallback: its rows are tall enough to hit
/// with a thumb, and it scrolls when it does not fit (issue #413,
/// R17).
#[test]
fn the_drawer_is_reachable_and_scrolls() {
    let html = CertsNewTemplate {
        error: None,
        active_nav: "certs",
        lang: Lang::En,
    }
    .render()
    .expect("the page renders");
    let drawer = bar_navs(app_bar(&html))[1];

    for (href, tag) in anchors(drawer) {
        let class = attribute(&tag, "class");
        assert!(
            class.contains("py-3"),
            "the drawer row {href} is not a touch target: {class}"
        );
    }
    assert!(
        drawer.contains("overflow-y-auto"),
        "the drawer does not scroll: {drawer}"
    );
    assert!(
        drawer.contains("max-h-["),
        "the drawer has no height limit: {drawer}"
    );
}
