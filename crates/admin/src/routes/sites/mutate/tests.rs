use super::*;
use pangolin_core::CertManager;
use pangolin_core::config::Config;
use std::collections::BTreeSet;
use tempfile::TempDir;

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

async fn html_of(resp: Response<Full<Bytes>>) -> String {
    let bytes = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .expect("body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn bots(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

/// Sixteen concurrent site writes all land (issue #254).
///
/// The writes go through `App::with_db`, which serialises them on
/// the one connection the gateway has. Every write has to
/// succeed: a busy database would fail one of them, and the row
/// would be missing.
#[tokio::test]
async fn sixteen_concurrent_site_writes_all_land() {
    const WRITES: usize = 16;
    let (_dir, app) = make_test_app();
    let mut tasks = Vec::new();
    for i in 0..WRITES {
        let app = app.clone();
        tasks.push(tokio::spawn(async move {
            let body = format!("name=s{i}&backend=http://127.0.0.1:8080").into_bytes();
            handle_create(&app, &body, "csrf", Lang::En).await
        }));
    }
    for task in tasks {
        let resp = task
            .await
            .expect("the task ran")
            .expect("the handler answered");
        assert_eq!(
            resp.status().as_u16(),
            302,
            "every write must succeed — a busy database would fail one"
        );
    }
    let sites = app
        .with_db(pangolin_core::db::list_sites)
        .await
        .expect("the query ran")
        .expect("the rows were read");
    assert_eq!(sites.len(), WRITES, "every site is in the database");
}

/// The site's list is written next to the policy — the form's
/// checked boxes become the site's list (issue #131).
#[tokio::test]
async fn the_checked_boxes_are_saved_as_the_site_list() {
    let (_dir, app) = make_test_app();
    let resp = handle_create(
        &app,
        b"name=a&backend=http://127.0.0.1:8080&rate_limit_bots_applied=1&rate_limit_bot_gptbot=on&rate_limit_bot_ccbot=on",
        "csrf", Lang::En,
    )
    .await
    .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let stored = app
        .with_db(|db| pangolin_core::db::get_site_rate_limit_bots(db, "a"))
        .await
        .expect("the query ran")
        .expect("the rows were read");
    assert_eq!(stored, bots(&["gptbot", "ccbot"]));
}

/// A submission that carries no list at all leaves the stored list
/// untouched — an API client that predates the feature must not
/// wipe it.
#[tokio::test]
async fn a_submission_without_the_list_keeps_the_stored_list() {
    let (_dir, app) = make_test_app();
    handle_create(
        &app,
        b"name=a&backend=http://127.0.0.1:8080&rate_limit_bots_applied=1&rate_limit_bot_gptbot=on",
        "csrf",
        Lang::En,
    )
    .await
    .unwrap();

    let resp = handle_update(
        &app,
        Some("a".to_string()),
        b"name=a&backend=http://127.0.0.1:8080&rate_limit_req_limit=10",
        "csrf",
        Lang::En,
    )
    .await
    .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let stored = app
        .with_db(|db| pangolin_core::db::get_site_rate_limit_bots(db, "a"))
        .await
        .expect("the query ran")
        .expect("the rows were read");
    assert_eq!(stored, bots(&["gptbot"]));
}

/// Un-checking every box empties the list — every verified bot is
/// exempt on that site again.
#[tokio::test]
async fn unchecking_every_box_empties_the_list() {
    let (_dir, app) = make_test_app();
    handle_create(
        &app,
        b"name=a&backend=http://127.0.0.1:8080&rate_limit_bots_applied=1&rate_limit_bot_gptbot=on",
        "csrf",
        Lang::En,
    )
    .await
    .unwrap();

    let resp = handle_update(
        &app,
        Some("a".to_string()),
        b"name=a&backend=http://127.0.0.1:8080&rate_limit_bots_applied=1",
        "csrf",
        Lang::En,
    )
    .await
    .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let stored = app
        .with_db(|db| pangolin_core::db::get_site_rate_limit_bots(db, "a"))
        .await
        .expect("the query ran")
        .expect("the rows were read");
    assert!(stored.is_empty());
}

/// Whether the checkbox of `bot` is checked in the rendered HTML.
///
/// The checkbox is rendered as one `<input>` tag; the `checked`
/// attribute sits inside it, so the tag is what has to be looked
/// at — the page carries many other checkboxes.
fn checkbox_is_checked(body: &str, bot: &str) -> bool {
    let needle = format!("name=\"rate_limit_bot_{bot}\"");
    let Some(start) = body.find(&needle) else {
        return false;
    };
    let rest = &body[start..];
    let end = rest.find('>').map(|i| i + 1).unwrap_or(rest.len());
    rest[..end].contains("checked")
}

/// A stored id the form cannot show survives a save: the operator
/// has no way to manage it through the form, so an unrelated save
/// must not silently drop it (issue #131).
#[tokio::test]
async fn a_stored_id_the_form_cannot_show_survives_a_save() {
    let (_dir, app) = make_test_app();
    handle_create(
        &app,
        b"name=a&backend=http://127.0.0.1:8080&rate_limit_bots_applied=1&rate_limit_bot_gptbot=on",
        "csrf",
        Lang::En,
    )
    .await
    .unwrap();

    // A bot whose registry id is not safe as a form field name is
    // never rendered as a checkbox — it can only be in the table
    // through the API or by hand.
    {
        let bots = ["gptbot".to_string(), "my.bot".to_string()]
            .into_iter()
            .collect::<BTreeSet<String>>();
        app.with_db_res(move |db| pangolin_core::db::set_site_rate_limit_bots(db, "a", &bots))
            .await
            .expect("the write ran");
    }

    // The operator saves the site with no box checked.
    let resp = handle_update(
        &app,
        Some("a".to_string()),
        b"name=a&backend=http://127.0.0.1:8080&rate_limit_bots_applied=1",
        "csrf",
        Lang::En,
    )
    .await
    .unwrap();
    assert_eq!(resp.status().as_u16(), 302);

    let stored = app
        .with_db(|db| pangolin_core::db::get_site_rate_limit_bots(db, "a"))
        .await
        .expect("the query ran")
        .expect("the rows were read");
    assert_eq!(
        stored,
        ["my.bot".to_string()]
            .into_iter()
            .collect::<BTreeSet<String>>(),
        "the renderable bot follows the form, the un-renderable one survives"
    );
}

/// The site form renders one checkbox per known bot, with the
/// site's stored list pre-checked (issue #131, R8).
#[tokio::test]
async fn the_edit_page_renders_a_checkbox_per_known_bot() {
    let (_dir, app) = make_test_app();
    handle_create(
        &app,
        b"name=a&backend=http://127.0.0.1:8080&rate_limit_bots_applied=1&rate_limit_bot_gptbot=on",
        "csrf",
        Lang::En,
    )
    .await
    .unwrap();

    let body = html_of(
        super::super::pages::render_edit_page(&app, Some("a".to_string()), "csrf", Lang::En, None)
            .await
            .unwrap(),
    )
    .await;
    // The marker that tells the server the submission carries the
    // list at all.
    assert!(
        body.contains("name=\"rate_limit_bots_applied\""),
        "the form must carry the marker field"
    );
    // One checkbox per known bot.
    for bot in ["googlebot", "gptbot", "ccbot"] {
        assert!(
            body.contains(&format!("name=\"rate_limit_bot_{bot}\"")),
            "the form must offer a checkbox for {bot}"
        );
    }
    // The stored list is pre-checked.
    assert!(
        checkbox_is_checked(&body, "gptbot"),
        "the site's stored list must be pre-checked"
    );
    // Every bot carries its category badge — the same one the
    // bot log shows, so the operator recognises an AI scraper at a
    // glance.
    assert!(
        body.contains("bg-purple-100") && body.contains("ai_bot"),
        "the form must badge each bot with its category"
    );
    assert!(
        !checkbox_is_checked(&body, "googlebot"),
        "a bot that is not in the site's list must not be pre-checked"
    );
}
