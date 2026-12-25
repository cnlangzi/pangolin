use super::*;
/// The **replace** flavour: a field the body does not mention is
/// cleared or falls back to its default (issue #273, R1/R4).
#[test]
fn the_replace_parser_clears_the_omitted_fields() {
    let cfg = parse_system_config_form_replaced(b"provider=cloudflare").expect("the body parses");
    assert_eq!(cfg.provider, ProviderKey::Cloudflare);
    assert_eq!(cfg.client_ip_header, None);
    assert_eq!(cfg.client_country_header, None);
    assert_eq!(cfg.client_region_header, None);
    assert!(
        cfg.pgl_headers_enabled,
        "an omitted switch falls back to its documented default"
    );
    assert!(
        !cfg.origin_guard_enabled,
        "an omitted switch falls back to its documented default"
    );
}

/// The provider has no "unset" member, so a body without one is
/// refused (issue #273, R4).
#[test]
fn the_replace_parser_refuses_a_body_without_a_provider() {
    let err = parse_system_config_form_replaced(b"pgl_headers_enabled=true")
        .expect_err("the provider is required");
    assert!(err.contains("provider"), "{err}");
}

/// The origin guard may not be switched on for a provider that
/// publishes no source-IP ranges (issue #273, R6).
#[test]
fn the_replace_parser_refuses_the_guard_for_a_provider_without_ranges() {
    let err = parse_system_config_form_replaced(b"provider=direct&origin_guard_enabled=true")
        .expect_err("the guard would fail open");
    assert!(err.contains("origin guard"), "{err}");
}

/// The same body is accepted for a provider that publishes ranges.
#[test]
fn the_replace_parser_accepts_the_guard_for_a_provider_with_ranges() {
    let cfg = parse_system_config_form_replaced(b"provider=cloudflare&origin_guard_enabled=true")
        .expect("the body parses");
    assert!(cfg.origin_guard_enabled);
}
/// A gateway with an empty database.
///
/// The merge flavour reads the stored row, so the parser needs a
/// node to read it from.
async fn start() -> (Arc<App>, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app = Arc::new(
        App::new(
            db_path.to_str().expect("utf8"),
            pangolin_core::Config::default(),
            pangolin_core::CertManager::default(),
        )
        .expect("App::new"),
    );
    (app, dir)
}

/// The **merge** flavour: a field the form does not carry keeps its
/// stored value (issue #406, R10).
///
/// The admin form is a merge: an operator who saves the provider
/// settings must not silently reset the retention to the defaults.
#[tokio::test]
async fn the_merge_parser_keeps_the_stored_retention() {
    let (app, _dir) = start().await;
    app.with_db_res(|db| {
        let mut cfg = pangolin_core::db::get_system_config(db).expect("the row exists");
        cfg.log_access_retention_days = 14;
        pangolin_core::db::update_system_config(db, &cfg, pangolin_core::ConfigWriteSource::Admin)
    })
    .await
    .expect("the row is written");
    app.reload_indexes().await;

    let cfg = parse_system_config_form_merged(&app, b"provider=direct")
        .await
        .expect("the body parses");

    assert_eq!(
        cfg.log_access_retention_days, 14,
        "a form that does not carry the retention keeps the stored one"
    );
    assert_eq!(
        cfg.log_bot_retention_days, 30,
        "the other two keep their stored values too"
    );
}

/// The **replace** flavour: a field the body does not mention falls
/// back to the documented default (issue #406, R10).
#[test]
fn the_replace_parser_falls_back_to_the_documented_defaults() {
    let cfg = parse_system_config_form_replaced(b"provider=direct").expect("the body parses");

    assert_eq!(cfg.log_access_retention_days, 7);
    assert_eq!(cfg.log_bot_retention_days, 30);
    assert_eq!(cfg.log_referer_retention_days, 30);
    assert_eq!(cfg.log_cleanup_interval_secs, 3600);
}

/// The four values are read from the body, under the column names
/// (issue #406, R8/R9).
#[test]
fn the_retention_values_are_read_from_the_body() {
    let cfg = parse_system_config_form_replaced(
        b"provider=direct&log_access_retention_days=14&log_bot_retention_days=21\
          &log_referer_retention_days=60&log_cleanup_interval_secs=120",
    )
    .expect("the body parses");

    assert_eq!(cfg.log_access_retention_days, 14);
    assert_eq!(cfg.log_bot_retention_days, 21);
    assert_eq!(cfg.log_referer_retention_days, 60);
    assert_eq!(cfg.log_cleanup_interval_secs, 120);
}

/// A retention of zero is valid: it means "keep the files forever"
/// (issue #406, R2).
#[test]
fn a_retention_of_zero_is_accepted() {
    let cfg = parse_system_config_form_replaced(b"provider=direct&log_access_retention_days=0")
        .expect("the body parses");

    assert_eq!(cfg.log_access_retention_days, 0);
}

/// A value that is not a number is refused, and the message names the
/// field the operator has to fix (issue #406, R15).
#[test]
fn a_non_numeric_retention_is_refused() {
    let err = parse_system_config_form_replaced(b"provider=direct&log_access_retention_days=abc")
        .expect_err("the value is not a number");
    assert!(err.contains("log_access_retention_days"), "{err}");
}

/// A negative retention is refused (issue #406, R15).
#[test]
fn a_negative_retention_is_refused() {
    let err = parse_system_config_form_replaced(b"provider=direct&log_access_retention_days=-1")
        .expect_err("a negative retention is not a retention");
    assert!(err.contains("log_access_retention_days"), "{err}");
}

/// A retention beyond the documented maximum is refused (issue #406,
/// R15).
#[test]
fn a_retention_above_the_maximum_is_refused() {
    let err = parse_system_config_form_replaced(b"provider=direct&log_access_retention_days=3651")
        .expect_err("the retention is out of range");
    assert!(err.contains("log_access_retention_days"), "{err}");

    // The maximum itself is accepted.
    let cfg = parse_system_config_form_replaced(b"provider=direct&log_access_retention_days=3650")
        .expect("the maximum is in range");
    assert_eq!(cfg.log_access_retention_days, 3650);
}

/// The cleanup interval is either zero or at least a minute (issue
/// #406, R15).
#[test]
fn a_cleanup_interval_below_the_minimum_is_refused() {
    let err = parse_system_config_form_replaced(b"provider=direct&log_cleanup_interval_secs=30")
        .expect_err("the interval is out of range");
    assert!(err.contains("log_cleanup_interval_secs"), "{err}");

    // Zero turns the periodic cleanup off, and a minute is the
    // smallest interval that runs.
    let off = parse_system_config_form_replaced(b"provider=direct&log_cleanup_interval_secs=0")
        .expect("zero is accepted");
    assert_eq!(off.log_cleanup_interval_secs, 0);
    let minute = parse_system_config_form_replaced(b"provider=direct&log_cleanup_interval_secs=60")
        .expect("a minute is accepted");
    assert_eq!(minute.log_cleanup_interval_secs, 60);
}

/// An empty retention is refused: the operator cleared the box, and
/// the save has to say so instead of silently keeping the stored
/// value (issue #406, R15).
#[test]
fn an_empty_retention_is_refused() {
    let err = parse_system_config_form_replaced(b"provider=direct&log_access_retention_days=")
        .expect_err("an empty field is not a retention");
    assert!(err.contains("log_access_retention_days"), "{err}");

    // The same for the cleanup interval.
    let err = parse_system_config_form_replaced(b"provider=direct&log_cleanup_interval_secs=")
        .expect_err("an empty field is not an interval");
    assert!(err.contains("log_cleanup_interval_secs"), "{err}");
}

/// A cleanup interval beyond the documented maximum is refused: the
/// interval is stored in an `INTEGER`, so a value that does not fit
/// would be a broken row (issue #406, R15).
#[test]
fn a_cleanup_interval_above_the_maximum_is_refused() {
    let err = parse_system_config_form_replaced(
        b"provider=direct&log_cleanup_interval_secs=18446744073709551615",
    )
    .expect_err("the interval is out of range");
    assert!(err.contains("log_cleanup_interval_secs"), "{err}");
}
