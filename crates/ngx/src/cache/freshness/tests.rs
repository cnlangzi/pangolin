use super::*;
use http::header::CACHE_CONTROL;
use pingora::http::ResponseHeader;

fn control(value: &str) -> CacheControl {
    let mut header = ResponseHeader::build(200, None).expect("build header");
    header
        .insert_header(CACHE_CONTROL, value)
        .expect("insert cache-control");
    CacheControl::from_resp_headers(&header).expect("parse cache-control")
}

fn at(seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
}

#[test]
fn an_origin_without_directives_gets_the_default_ttl() {
    let now = at(1_000);
    let freshness = resolve(now, None, Duration::from_secs(60));
    assert_eq!(freshness.fresh_until, at(1_060));
}

#[test]
fn the_origins_freshness_is_used() {
    let now = at(1_000);
    let freshness = resolve(now, Some(&control("max-age=30")), Duration::from_secs(60));
    assert_eq!(freshness.fresh_until, at(1_030));
}

#[test]
fn the_origins_freshness_is_capped_by_the_ttl() {
    let now = at(1_000);
    let freshness = resolve(now, Some(&control("max-age=600")), Duration::from_secs(60));
    assert_eq!(freshness.fresh_until, at(1_060));
}

#[test]
fn the_shared_freshness_wins_over_the_private_one() {
    let now = at(1_000);
    let freshness = resolve(
        now,
        Some(&control("max-age=600, s-maxage=30")),
        Duration::from_secs(60),
    );
    assert_eq!(freshness.fresh_until, at(1_030));
}

#[test]
fn a_no_cache_response_is_stored_but_is_already_stale() {
    let now = at(1_000);
    let freshness = resolve(now, Some(&control("no-cache")), Duration::from_secs(60));
    assert!(
        freshness.fresh_until < now,
        "a no-cache response must land stale"
    );
}

#[test]
fn the_stale_windows_are_carried_over() {
    let now = at(1_000);
    let freshness = resolve(
        now,
        Some(&control(
            "max-age=30, stale-while-revalidate=5, stale-if-error=60",
        )),
        Duration::from_secs(60),
    );
    assert_eq!(freshness.stale_while_revalidate_sec, 5);
    assert_eq!(freshness.stale_if_error_sec, 60);
}

#[test]
fn a_response_without_the_stale_directives_has_no_stale_window() {
    let now = at(1_000);
    let freshness = resolve(now, Some(&control("max-age=30")), Duration::from_secs(60));
    assert_eq!(freshness.stale_while_revalidate_sec, 0);
    assert_eq!(freshness.stale_if_error_sec, 0);
}
