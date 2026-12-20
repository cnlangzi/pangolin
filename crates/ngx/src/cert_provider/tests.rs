use super::*;

use std::sync::Arc;

use openssl::asn1::Asn1Time;
use openssl::bn::{BigNum, MsbOption};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::x509::extension::{BasicConstraints, SubjectAlternativeName};
use openssl::x509::{X509, X509NameBuilder};

use pangolin_core::CertManager;

/// A self-signed certificate with the given SANs, generated on the
/// spot.
///
/// The gateway parses the blob with openssl, so the tests generate
/// real certificates rather than PEM-looking strings: a stub would
/// not fail when the parsing contract changes.
fn self_signed(sans: &[&str], expired: bool) -> (String, String) {
    let group = openssl::ec::EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).expect("curve");
    let ec_key = openssl::ec::EcKey::generate(&group).expect("ec key");
    let key_pem = String::from_utf8(ec_key.private_key_to_pem().expect("key pem")).expect("utf8");
    let pkey = PKey::from_ec_key(ec_key).expect("pkey");

    let mut builder = X509::builder().expect("builder");
    builder.set_version(2).expect("version");
    let mut name = X509NameBuilder::new().expect("name builder");
    name.append_entry_by_text("CN", sans.first().copied().unwrap_or("example.com"))
        .expect("cn");
    let name = name.build();
    builder.set_subject_name(&name).expect("subject");
    builder.set_issuer_name(&name).expect("issuer");
    builder.set_pubkey(&pkey).expect("pubkey");
    builder
        .set_not_before(&Asn1Time::days_from_now(0).expect("not before"))
        .expect("set not before");
    if expired {
        builder
            .set_not_after(&Asn1Time::days_from_now(0).expect("not after"))
            .expect("set not after");
    } else {
        builder
            .set_not_after(&Asn1Time::days_from_now(365).expect("not after"))
            .expect("set not after");
    }
    let mut serial = BigNum::new().expect("bn");
    serial
        .rand(64, MsbOption::MAYBE_ZERO, false)
        .expect("serial");
    builder
        .set_serial_number(&serial.to_asn1_integer().expect("serial integer"))
        .expect("set serial");
    builder
        .append_extension(BasicConstraints::new().critical().ca().build().expect("bc"))
        .expect("append extension");

    let mut san = SubjectAlternativeName::new();
    for entry in sans {
        san.dns(entry);
    }
    let san = san.build(&builder.x509v3_context(None, None)).expect("san");
    builder.append_extension(san).expect("append san");
    builder.sign(&pkey, MessageDigest::sha256()).expect("sign");

    let cert = builder.build();
    (
        key_pem,
        String::from_utf8(cert.to_pem().expect("cert pem")).expect("cert pem utf8"),
    )
}

/// The blob of a certificate: the key PEM followed by the chain.
fn blob(sans: &[&str], expired: bool) -> String {
    let (key_pem, cert_pem) = self_signed(sans, expired);
    format!("{}\n{}\n", key_pem.trim_end(), cert_pem.trim_end())
}

/// A gateway with a certificate directory of its own.
async fn gateway() -> (Arc<App>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = pangolin_core::Config::default();
    config.acme.cert_dir = dir.path().join("certs").to_string_lossy().into_owned();
    // The certificate directory points into the tempdir: the default
    // one is relative ("./certs"), and a test must not write into the
    // repository.
    let cert_manager = CertManager::new(
        dir.path().join("certs"),
        None,
        "https://acme-v02.api.letsencrypt.org/directory".to_string(),
        14,
        6,
        "ecdsa".to_string(),
    );
    let app = Arc::new(
        App::new(
            dir.path().join("pangolin.db").to_str().expect("utf8"),
            config,
            cert_manager,
        )
        .expect("App::new"),
    );
    (app, dir)
}

/// The blob file name follows the key type.
#[test]
fn the_blob_filename_follows_the_key_type() {
    assert_eq!(blob_filename("example.com", Id::EC), "example.com");
    assert_eq!(blob_filename("example.com", Id::RSA), "example.com+rsa");
}

/// A blob that does not parse is refused.
#[test]
fn a_blob_that_does_not_parse_is_refused() {
    let err = validate_blob("not a certificate at all", "example.com").unwrap_err();
    assert!(matches!(err, CertError::Invalid(_)), "{err:?}");
}

/// A key that does not belong to the leaf is refused.
#[test]
fn a_key_that_does_not_belong_to_the_leaf_is_refused() {
    let (_, cert_pem) = self_signed(&["example.com"], false);
    let (other_key, _) = self_signed(&["example.com"], false);
    let blob = format!("{}\n{}\n", other_key.trim_end(), cert_pem.trim_end());
    let err = validate_blob(&blob, "example.com").unwrap_err();
    assert!(
        matches!(&err, CertError::Invalid(message) if message.contains("private key")),
        "{err:?}"
    );
}

/// A certificate that does not cover the name is refused.
#[test]
fn a_certificate_that_does_not_cover_the_name_is_refused() {
    let blob = blob(&["other.example.com"], false);
    let err = validate_blob(&blob, "example.com").unwrap_err();
    assert!(
        matches!(&err, CertError::Invalid(message) if message.contains("does not cover")),
        "{err:?}"
    );
}

/// An expired certificate is refused.
#[test]
fn an_expired_certificate_is_refused() {
    let blob = blob(&["example.com"], true);
    let err = validate_blob(&blob, "example.com").unwrap_err();
    assert!(
        matches!(&err, CertError::Invalid(message) if message.contains("expired")),
        "{err:?}"
    );
}

/// A wildcard covers one label — the same rule the link cache uses.
#[test]
fn a_wildcard_covers_one_label() {
    let blob = blob(&["*.example.com"], false);
    assert!(validate_blob(&blob, "api.example.com").is_ok());
    assert!(
        validate_blob(&blob, "a.b.example.com").is_err(),
        "two labels are too deep for a wildcard"
    );
}

/// The installation writes the blob, files the row as `central` and
/// leaves the node serving it.
#[tokio::test]
async fn an_installed_certificate_comes_from_the_central_store() {
    let (app, _dir) = gateway().await;
    let parsed_certs = Arc::new(crate::cert_cache::ParsedCertCache::new());
    let blob = blob(&["example.com"], false);

    let view = install_blob(&app, &parsed_certs, "example.com", &blob)
        .await
        .expect("the certificate is installed");

    assert_eq!(view.domain, "example.com");
    assert_eq!(view.source, "central");
    assert_eq!(view.status, "issued");
    assert_eq!(view.sans, vec!["example.com".to_string()]);
    assert_eq!(view.size, blob.len() as u64);
    assert!(!view.sha256.is_empty());

    // The blob is on disk, under the certificate's own name.
    let path = app.cert_manager.cert_dir.join("example.com");
    assert!(
        path.exists(),
        "the blob must be written: {}",
        path.display()
    );
    assert_eq!(
        tokio::fs::read_to_string(&path).await.expect("the blob"),
        blob
    );

    // The row is filed as `central`.
    let row = app
        .with_db_or(|db| pangolin_core::db::get_cert(db, "example.com").unwrap_or(None))
        .await
        .expect("the row is there");
    assert_eq!(row.source, "central");
    assert_eq!(row.status, pangolin_core::CertStatus::Issued);
    assert_eq!(row.sans, vec!["example.com".to_string()]);
}

/// The installation removes the other spelling of the same
/// certificate: a primary domain has exactly one blob.
#[tokio::test]
async fn an_installation_removes_the_other_key_type() {
    let (app, _dir) = gateway().await;
    let parsed_certs = Arc::new(crate::cert_cache::ParsedCertCache::new());
    let other = app.cert_manager.cert_dir.join("example.com+rsa");
    tokio::fs::create_dir_all(app.cert_manager.cert_dir.as_path())
        .await
        .expect("the certificate directory exists");
    tokio::fs::write(&other, "the old blob")
        .await
        .expect("the old blob is written");

    install_blob(
        &app,
        &parsed_certs,
        "example.com",
        &blob(&["example.com"], false),
    )
    .await
    .expect("the certificate is installed");

    assert!(!other.exists(), "the other blob must be gone");
}

/// A refused material changes nothing on the node.
#[tokio::test]
async fn a_refused_material_changes_nothing() {
    let (app, _dir) = gateway().await;
    let parsed_certs = Arc::new(crate::cert_cache::ParsedCertCache::new());

    let err = install_blob(&app, &parsed_certs, "example.com", "not a certificate")
        .await
        .expect_err("the material is refused");
    assert!(matches!(err, CertError::Invalid(_)), "{err:?}");

    assert!(
        !app.cert_manager.cert_dir.join("example.com").exists(),
        "no blob may be written"
    );
    let row = app
        .with_db_or(|db| pangolin_core::db::get_cert(db, "example.com").unwrap_or(None))
        .await;
    assert!(row.is_none(), "no row may be written");
}

/// Withdrawing a certificate removes the row and the blob — and
/// withdrawing one the node does not hold is not an error.
#[tokio::test]
async fn withdrawing_a_certificate_removes_the_row_and_the_blob() {
    let (app, _dir) = gateway().await;
    let parsed_certs = Arc::new(crate::cert_cache::ParsedCertCache::new());
    install_blob(
        &app,
        &parsed_certs,
        "example.com",
        &blob(&["example.com"], false),
    )
    .await
    .expect("the certificate is installed");

    remove_blob(&app, &parsed_certs, "example.com")
        .await
        .expect("the certificate is withdrawn");

    assert!(!app.cert_manager.cert_dir.join("example.com").exists());
    let row = app
        .with_db_or(|db| pangolin_core::db::get_cert(db, "example.com").unwrap_or(None))
        .await;
    assert!(row.is_none(), "the row must be gone");

    // Idempotent: withdrawing it again is not an error.
    remove_blob(&app, &parsed_certs, "example.com")
        .await
        .expect("withdrawing a certificate the node does not hold is not an error");
}

/// The outcome of an attempt is read off the certificate row.
#[test]
fn the_outcome_is_read_off_the_certificate_row() {
    let mut cert = pangolin_core::Cert {
        domain: "example.com".to_string(),
        cert_file: "/certs/example.com".to_string(),
        key_file: "/certs/example.com".to_string(),
        expires_at: None,
        created_at: chrono::Utc::now(),
        sans: vec!["example.com".to_string()],
        source: "acme".to_string(),
        acme_dns_provider: None,
        acme_account_id: None,
        issued_at: 1,
        status: pangolin_core::CertStatus::Issued,
        started_at: None,
        last_error: None,
        next_retry_at: None,
        error_class: None,
        attempt_count: 0,
        order_url: None,
    };

    // Nothing happened: the row is untouched.
    let before = cert.clone();
    assert_eq!(outcome_of(Some(&before), Some(&cert)), EnsureOutcome::Ready);

    // A fresh issuance moves the row's issuance time.
    cert.issued_at = 2;
    assert_eq!(
        outcome_of(Some(&before), Some(&cert)),
        EnsureOutcome::Issued
    );

    // A failed attempt says why.
    cert.status = pangolin_core::CertStatus::Failed;
    cert.last_error = Some("the ACME server refused".to_string());
    match outcome_of(Some(&before), Some(&cert)) {
        EnsureOutcome::Skipped(reason) => {
            assert!(reason.contains("the ACME server refused"), "{reason}");
        }
        other => panic!("the outcome must be a skip: {other:?}"),
    }

    // A row that is gone is a skip, too.
    assert!(matches!(
        outcome_of(Some(&before), None),
        EnsureOutcome::Skipped(_)
    ));
}
