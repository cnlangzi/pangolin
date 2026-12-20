use super::*;

/// A granted permit says so, and carries the dashboard's handle.
#[test]
fn a_granted_permit_is_read() {
    let answer: PermitAnswer = serde_json::from_str(
        r#"{"granted": true, "permit_id": "p-42", "expires_at": "2026-12-20T12:30:00Z"}"#,
    )
    .expect("the answer is understood");
    assert!(answer.granted);
    assert_eq!(answer.permit_id.as_deref(), Some("p-42"));
    assert_eq!(answer.expires_at.as_deref(), Some("2026-12-20T12:30:00Z"));
}

/// A refused permit names the holder — the operator has to know who
/// is signing the certificate.
#[test]
fn a_refused_permit_names_the_holder() {
    let answer: PermitAnswer = serde_json::from_str(
        r#"{"granted": false, "reason": "held_by_other", "holder": "gw-02", "retry_after_secs": 60}"#,
    )
    .expect("the answer is understood");
    assert!(!answer.granted);
    assert_eq!(answer.retry_after_secs, Some(60));
    let reason = answer.refusal();
    assert!(reason.contains("gw-02"), "{reason}");
}

/// A refusal without a reason still reads as a refusal.
#[test]
fn a_refusal_without_a_reason_reads_as_a_refusal() {
    let answer = PermitAnswer {
        granted: false,
        permit_id: None,
        expires_at: None,
        reason: None,
        holder: None,
        retry_after_secs: None,
    };
    assert_eq!(answer.refusal(), "the permit was refused");
}

/// The two refusals the node acts on differently say what they mean.
#[test]
fn the_two_refusals_say_what_they_mean() {
    let covered = PermitAnswer {
        granted: false,
        permit_id: None,
        expires_at: None,
        reason: Some("covered".to_string()),
        holder: None,
        retry_after_secs: None,
    };
    assert!(
        covered.refusal().contains("central store"),
        "{}",
        covered.refusal()
    );

    let not_issuer = PermitAnswer {
        granted: false,
        permit_id: None,
        expires_at: None,
        reason: Some("not_issuer".to_string()),
        holder: None,
        retry_after_secs: None,
    };
    assert!(
        not_issuer.refusal().contains("no domain row"),
        "{}",
        not_issuer.refusal()
    );
}
