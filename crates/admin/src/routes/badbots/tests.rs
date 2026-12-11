use super::*;

fn current() -> BadbotsSettings {
    BadbotsSettings {
        enabled: true,
        evidence_policy: BadbotsEvidencePolicy::Lenient,
        abuseipdb_api_key: Some("stored-key".into()),
        crowdsec_api_key: None,
        revision: 1,
        synced_revision: 0,
        updated_at: chrono::Utc::now(),
    }
}

#[test]
fn an_empty_key_field_keeps_the_stored_key() {
    // The stored key is never rendered back into the form, so an
    // empty field is the normal case after a save — it must not
    // delete the operator's credential.
    let parsed = parse_badbots_form(
        b"badbots_enabled=true&badbots_evidence_policy=lenient",
        &current(),
    )
    .expect("the form parses");
    assert_eq!(parsed.abuseipdb_api_key.as_deref(), Some("stored-key"));
}

/// The **replace** flavour: a field the body does not mention
/// falls back to its default (issue #273, R2/R5).
#[test]
fn the_replace_parser_falls_back_to_the_defaults() {
    let parsed = parse_badbots_form_replaced(b"", &current()).expect("the body parses");
    assert!(
        parsed.enabled,
        "an omitted switch falls back to its documented default"
    );
    assert_eq!(
        parsed.evidence_policy,
        BadbotsEvidencePolicy::Lenient,
        "an omitted policy falls back to its documented default"
    );
}

/// The credentials are the exception: a key the body does not
/// mention keeps the stored one (issue #273, R3).
#[test]
fn the_replace_parser_keeps_the_stored_credentials() {
    let parsed =
        parse_badbots_form_replaced(b"badbots_enabled=false", &current()).expect("the body parses");
    assert!(!parsed.enabled);
    assert_eq!(parsed.abuseipdb_api_key.as_deref(), Some("stored-key"));
    assert_eq!(parsed.crowdsec_api_key, None);
}

/// The clear flag removes the stored key, a value replaces it.
#[test]
fn the_replace_parser_clears_and_replaces_the_credentials() {
    let cleared = parse_badbots_form_replaced(b"badbots_abuseipdb_clear=true", &current())
        .expect("the body parses");
    assert_eq!(cleared.abuseipdb_api_key, None);

    let replaced = parse_badbots_form_replaced(b"badbots_abuseipdb_api_key=new-key", &current())
        .expect("the body parses");
    assert_eq!(replaced.abuseipdb_api_key.as_deref(), Some("new-key"));
}

#[test]
fn a_typed_key_replaces_the_stored_one() {
    let parsed = parse_badbots_form(
        b"badbots_enabled=true&badbots_evidence_policy=lenient&badbots_abuseipdb_api_key=new-key",
        &current(),
    )
    .expect("the form parses");
    assert_eq!(parsed.abuseipdb_api_key.as_deref(), Some("new-key"));
}

#[test]
fn the_clear_checkbox_removes_the_stored_key() {
    let parsed = parse_badbots_form(
        b"badbots_enabled=true&badbots_evidence_policy=lenient&badbots_abuseipdb_clear=true",
        &current(),
    )
    .expect("the form parses");
    assert_eq!(parsed.abuseipdb_api_key, None);
}

#[test]
fn a_whitespace_only_key_field_keeps_the_stored_key() {
    // A stray space in the password input is not an intent to
    // remove the credential: only the checkbox removes a key.
    let parsed = parse_badbots_form(
        // `%20` is a percent-encoded space — `require_param` keeps a
        // literal `+` as `+`, so the space has to be encoded.
        b"badbots_enabled=true&badbots_evidence_policy=lenient&badbots_abuseipdb_api_key=%20",
        &current(),
    )
    .expect("the form parses");
    assert_eq!(parsed.abuseipdb_api_key.as_deref(), Some("stored-key"));
}

#[test]
fn the_checkbox_can_turn_the_check_off() {
    // An unchecked checkbox is not submitted at all, so the form
    // pairs it with a hidden "false" field.
    let parsed = parse_badbots_form(
        b"badbots_enabled=false&badbots_evidence_policy=lenient",
        &current(),
    )
    .expect("the form parses");
    assert!(!parsed.enabled);
}

#[test]
fn an_unknown_policy_is_rejected() {
    let err = parse_badbots_form(
        b"badbots_enabled=true&badbots_evidence_policy=bogus",
        &current(),
    )
    .expect_err("the policy must be validated");
    assert!(err.contains("bogus"), "{err}");
}

/// The list-refresh-interval setting is gone (issue #151).
///
/// The knob decided only how often the gateway *asked* the library
/// whether a list was due; the publisher's own refresh floor
/// decides that, and the floor is 24 hours now. A setting that
/// looks meaningful and is not is worse than no setting — so the
/// API does not report one any more.
#[tokio::test]
async fn the_api_response_has_no_refresh_interval() {
    use http_body_util::BodyExt;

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

    let response = handle_get_badbots_config(&app)
        .await
        .expect("the response builds");
    let body = response
        .into_body()
        .collect()
        .await
        .expect("the body")
        .to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).expect("json body");
    assert!(
        json.get("feed_refresh_interval_secs").is_none(),
        "the removed setting must not be in the response: {json}"
    );
    // The settings that are still there.
    assert_eq!(
        json.get("evidence_policy").and_then(|v| v.as_str()),
        Some("lenient")
    );
}

#[test]
fn the_policy_round_trips_through_the_database_spelling() {
    assert_eq!(
        BadbotsEvidencePolicy::parse("lenient"),
        Some(BadbotsEvidencePolicy::Lenient)
    );
    assert_eq!(
        BadbotsEvidencePolicy::parse("STRICT"),
        Some(BadbotsEvidencePolicy::Strict)
    );
    assert_eq!(BadbotsEvidencePolicy::parse("bogus"), None);
}
