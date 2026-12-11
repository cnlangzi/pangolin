use super::*;
use chrono::{Duration, Utc};

fn client(rule_blocks: u64, throttled: u64) -> OverLimitClient {
    OverLimitClient {
        site: "site".into(),
        ip: "198.51.100.9".into(),
        country: Some("JP".into()),
        region: Some("13".into()),
        bot_name: None,
        badbot: None,
        user_agent: None,
        rule_blocks,
        throttled,
        first_seen_secs: 42,
        first_seen_at: Utc::now(),
    }
}

#[test]
fn the_status_is_derived_from_the_two_counters() {
    let now = Utc::now();
    assert_eq!(TopOverRow::new(&client(3, 0), now, Lang::En).status, "403");
    assert_eq!(TopOverRow::new(&client(0, 7), now, Lang::En).status, "429");
    assert_eq!(
        TopOverRow::new(&client(3, 7), now, Lang::En).status,
        "403+429"
    );
}

#[test]
fn the_rejections_are_the_total_of_the_two_counters() {
    let now = Utc::now();
    assert_eq!(TopOverRow::new(&client(3, 7), now, Lang::En).rejections, 10);
    assert_eq!(TopOverRow::new(&client(3, 0), now, Lang::En).rejections, 3);
    assert_eq!(TopOverRow::new(&client(0, 7), now, Lang::En).rejections, 7);
}

#[test]
fn the_first_block_time_is_relative_with_an_absolute_timestamp() {
    let now = Utc::now();
    let mut c = client(0, 7);
    c.first_seen_at = now - Duration::minutes(12);
    let row = TopOverRow::new(&c, now, Lang::En);
    assert_eq!(row.first_seen_rel, "12m ago");
    assert_eq!(row.first_seen_at, c.first_seen_at.to_rfc3339());
}

/// The bot name of the client is carried into the row (issue
/// #134).
#[test]
fn the_bot_name_is_carried_into_the_row() {
    let now = Utc::now();
    let mut c = client(0, 7);
    c.bot_name = Some("googlebot".into());
    assert_eq!(
        TopOverRow::new(&c, now, Lang::En).bot_name.as_deref(),
        Some("googlebot")
    );
    // A client that is not a verified known bot has no name.
    assert_eq!(TopOverRow::new(&client(0, 7), now, Lang::En).bot_name, None);
}

/// The user agent of the client is carried into the row (issue
/// #149).
#[test]
fn the_user_agent_is_carried_into_the_row() {
    let now = Utc::now();
    let mut c = client(0, 7);
    c.user_agent = Some("scraper/1.0".into());
    assert_eq!(
        TopOverRow::new(&c, now, Lang::En).user_agent.as_deref(),
        Some("scraper/1.0")
    );
    // A client that never sent a user agent has none.
    assert_eq!(
        TopOverRow::new(&client(0, 7), now, Lang::En).user_agent,
        None
    );
}
