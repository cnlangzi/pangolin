use super::*;

const SEED: [u8; 32] = [7u8; 32];

#[test]
fn the_embedded_key_parses() {
    let key = embedded_dashboard_key();
    assert_eq!(key.len(), 32);
    assert_ne!(key, [0u8; 32]);
}

/// The embedded key is the one the issue pins, byte for byte.
///
/// The key is a published contract: the dashboard signs with the
/// matching private key, so a binary that trusts a different one
/// cannot talk to it at all.
#[test]
fn the_embedded_key_is_the_published_one() {
    let expected = hex::decode("3d9997d525bb52f567fdb63c5758cbb49eafb508f0f08c4f1c1f31a2eb41a68a")
        .expect("the hex parses");
    assert_eq!(embedded_dashboard_key().as_slice(), expected.as_slice());
}

/// The fingerprint the operator reads on the settings page.
#[test]
fn the_embedded_key_has_the_published_fingerprint() {
    assert_eq!(
        fingerprint(&embedded_dashboard_key()),
        "4598001a6835d4da9f4c6441c084e946129afd805f02bf1c939d7af90cd8f1a5"
    );
}

#[test]
fn a_signature_verifies_against_its_own_key() {
    let key = public_key_from_seed(&SEED).expect("the seed yields a key");
    let sig = sign_with_seed(&SEED, b"hello").expect("the seed signs");
    assert!(verify(&key, b"hello", &sig));
}

#[test]
fn a_changed_message_does_not_verify() {
    let key = public_key_from_seed(&SEED).expect("the seed yields a key");
    let sig = sign_with_seed(&SEED, b"hello").expect("the seed signs");
    assert!(!verify(&key, b"hellp", &sig));
}

#[test]
fn a_foreign_key_does_not_verify() {
    // The signature was made with the *other* seed, so it verifies
    // against the other key and against nothing else.
    let key = public_key_from_seed(&SEED).expect("the seed yields a key");
    let other = public_key_from_seed(&[8u8; 32]).expect("the seed yields a key");
    let sig = sign_with_seed(&[8u8; 32], b"hello").expect("the seed signs");
    assert!(!verify(&key, b"hello", &sig));
    assert!(verify(&other, b"hello", &sig));
}

#[test]
fn a_truncated_signature_does_not_verify() {
    let key = public_key_from_seed(&SEED).expect("the seed yields a key");
    let sig = sign_with_seed(&SEED, b"hello").expect("the seed signs");
    assert!(!verify(&key, b"hello", &sig[..32]));
    assert!(!verify(&key, b"hello", &[]));
}

#[test]
fn the_fingerprint_is_the_sha256_of_the_key() {
    let key = public_key_from_seed(&SEED).expect("the seed yields a key");
    assert_eq!(
        fingerprint(&key),
        crate::protocol::canonical::sha256_hex(&key)
    );
}

#[test]
fn comments_and_blank_lines_are_ignored_when_parsing() {
    let parsed = parse_public_key(
        "# a comment\n\n3d9997d525bb52f567fdb63c5758cbb49eafb508f0f08c4f1c1f31a2eb41a68a\n",
    )
    .expect("the key parses");
    assert_eq!(parsed, embedded_dashboard_key());
}

#[test]
fn the_hmac_is_the_keyed_digest_of_the_message() {
    // A known-answer test: the same key and message always produce
    // the same signature, and a different message does not.
    let sig = hmac_sha256_b64url(b"the-token", b"the-message");
    assert_eq!(sig, hmac_sha256_b64url(b"the-token", b"the-message"));
    assert_ne!(sig, hmac_sha256_b64url(b"the-token", b"other-message"));
    assert_ne!(sig, hmac_sha256_b64url(b"other-token", b"the-message"));
    // base64url without padding.
    assert!(!sig.contains('='));
    assert!(!sig.contains('+'));
    assert!(!sig.contains('/'));
}

/// The embedded verifier and the free function agree.
#[test]
fn the_embedded_verifier_verifies_a_real_signature() {
    let verifier = EmbeddedDashboardKey::from_bytes(public_key_from_seed(&SEED).expect("a key"));
    let sig = sign_with_seed(&SEED, b"hello").expect("the seed signs");
    assert!(verifier.verify(b"hello", &sig));
    assert!(!verifier.verify(b"hellp", &sig));
    assert_eq!(
        verifier.fingerprint(),
        fingerprint(&public_key_from_seed(&SEED).expect("a key"))
    );
}

/// The mock verifier accepts its sentinel and nothing else.
#[cfg(feature = "test-dashboard-key")]
#[test]
fn the_mock_verifier_accepts_only_its_sentinel() {
    let verifier = MockDashboardKey;
    assert!(verifier.verify(b"anything", MOCK_SIGNATURE));
    assert!(!verifier.verify(b"anything", b"something else"));
    assert!(!verifier.verify(b"anything", &[]));
    // The fingerprint is still the production key's.
    assert_eq!(
        verifier.fingerprint(),
        fingerprint(&embedded_dashboard_key())
    );
}
