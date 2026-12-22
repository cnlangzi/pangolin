use super::*;

use std::fs::File;
use std::fs::FileTimes;
use std::path::Path;

use openssl::asn1::Asn1Time;
use openssl::bn::{BigNum, MsbOption};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::x509::extension::BasicConstraints;
use openssl::x509::{X509, X509NameBuilder};

/// A self-signed EC key + certificate, generated on the spot.
///
/// The gateway parses the blob with openssl, so the tests generate
/// real certificates rather than PEM-looking strings: a stub would
/// not fail when the parsing contract changes.
///
/// The module is `pub(crate)` so the SNI callback's own tests can
/// reach the helper — they need a real blob on disk too.
pub(crate) fn self_signed(common_name: &str) -> (String, String) {
    let group = openssl::ec::EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).expect("curve");
    let ec_key = openssl::ec::EcKey::generate(&group).expect("ec key");
    // The SEC1 PEM, the same shape `acme.rs` writes for an ECDSA
    // certificate.
    let key_pem = String::from_utf8(ec_key.private_key_to_pem().expect("key pem")).expect("utf8");
    let pkey = PKey::from_ec_key(ec_key).expect("pkey");

    let mut builder = X509::builder().expect("builder");
    builder.set_version(2).expect("version");
    let mut name = X509NameBuilder::new().expect("name builder");
    name.append_entry_by_text("CN", common_name).expect("cn");
    let name = name.build();
    builder.set_subject_name(&name).expect("subject");
    builder.set_issuer_name(&name).expect("issuer");
    builder.set_pubkey(&pkey).expect("pubkey");
    builder
        .set_not_before(&Asn1Time::days_from_now(0).expect("not before"))
        .expect("set not before");
    builder
        .set_not_after(&Asn1Time::days_from_now(365).expect("not after"))
        .expect("set not after");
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
    builder.sign(&pkey, MessageDigest::sha256()).expect("sign");

    let cert = builder.build();
    (
        key_pem,
        String::from_utf8(cert.to_pem().expect("cert pem")).expect("cert pem utf8"),
    )
}

/// Write a blob for `cn` into `dir` and return the parsed form of it.
///
/// The layout is the autocert one: the key PEM first, then the
/// certificate PEM.
fn write_blob(dir: &Path, name: &str, cn: &str) -> (std::path::PathBuf, ParsedCert) {
    let (key_pem, cert_pem) = self_signed(cn);
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!("{}\n{}\n", key_pem.trim_end(), cert_pem.trim_end()),
    )
    .expect("write blob");

    let parsed = ParsedCert {
        leaf: X509::from_pem(cert_pem.as_bytes()).expect("leaf"),
        chain: Vec::new(),
        key: PKey::private_key_from_pem(key_pem.as_bytes()).expect("key"),
        // The rustls view of the same material — the QUIC handshake
        // presents the certificate through rustls (issue #377).
        rustls: None,
        source: path.clone(),
        stamp: FileStamp::of(&path).expect("stamp"),
    };
    (path, parsed)
}

/// The DER of a certificate — the identity of a certificate for the
/// purposes of these tests.
fn der(cert: &ParsedCert) -> Vec<u8> {
    cert.leaf.to_der().expect("der")
}

/// Move a file's modification time forward by a minute.
///
/// The filesystem's timestamp granularity is not guaranteed, so a
/// test that rewrites a file and hopes the mtime moved would be
/// flaky. Setting it explicitly keeps the test deterministic.
fn bump_mtime(path: &Path) {
    let file = File::options().read(true).open(path).expect("open");
    let stamp = FileStamp::of(path).expect("stamp");
    let times = FileTimes::new().set_modified(stamp.mtime + Duration::from_secs(60));
    file.set_times(times).expect("set times");
}

/// A cached certificate survives a source file that is still there.
#[test]
fn revalidate_keeps_entry_when_source_file_is_unchanged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_path, parsed) = write_blob(dir.path(), "example.com", "example.com");
    let cache = ParsedCertCache::new();
    let epoch = cache.epoch();
    assert!(cache.publish("example.com", epoch, Arc::new(parsed)));

    let outcome = cache.revalidate();

    assert_eq!(outcome.changed, 0, "nothing changed on disk");
    assert_eq!(outcome.removed, 0, "the file is still there");
    assert!(cache.get("example.com").is_some(), "the entry survived");
}

/// The fallback round replaces an entry whose source file changed.
///
/// This is the out-of-band path: an operator replaces a blob by hand
/// and the change becomes visible within the fallback period.
#[test]
fn revalidate_replaces_entry_when_source_file_changes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (path, first) = write_blob(dir.path(), "example.com", "example.com");
    let cache = ParsedCertCache::new();
    let epoch = cache.epoch();
    assert!(cache.publish("example.com", epoch, Arc::new(first)));

    // The operator replaces the blob with a different certificate.
    let (_path2, second) = write_blob(dir.path(), "example.com", "example.com");
    let second_der = der(&second);
    bump_mtime(&path);
    assert_ne!(
        second_der,
        der(&cache.get("example.com").expect("entry")),
        "the replacement is a different certificate"
    );

    // The fallback round notices the changed fingerprint and drops
    // the stale entry.
    let outcome = cache.revalidate();

    assert_eq!(outcome.changed, 1, "the changed entry was counted");
    assert_eq!(outcome.removed, 0, "the file is still there");
    assert!(
        cache.get("example.com").is_none(),
        "the stale entry is gone, so the next handshake parses the new blob"
    );

    // The next handshake parses the file again and publishes the new
    // certificate under the same key.
    let epoch = cache.epoch();
    let reparsed = ParsedCert {
        stamp: FileStamp::of(&path).expect("stamp"),
        ..second
    };
    assert!(cache.publish("example.com", epoch, Arc::new(reparsed)));
    assert_eq!(
        der(&cache.get("example.com").expect("entry")),
        second_der,
        "the entry now carries the new certificate"
    );
}

/// An entry whose source file disappeared is dropped.
#[test]
fn revalidate_removes_entry_when_source_file_is_gone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (path, parsed) = write_blob(dir.path(), "example.com", "example.com");
    let cache = ParsedCertCache::new();
    let epoch = cache.epoch();
    assert!(cache.publish("example.com", epoch, Arc::new(parsed)));

    std::fs::remove_file(&path).expect("remove blob");
    let outcome = cache.revalidate();

    assert_eq!(outcome.removed, 1, "the missing file was counted");
    assert_eq!(outcome.changed, 0, "a missing file is not a change");
    assert!(cache.get("example.com").is_none(), "the entry is gone");
}

/// A parse that was overtaken by an invalidation is not published.
///
/// This is the renewal that collides with a concurrent handshake: the
/// handshake read the epoch before the renewal invalidated it, so its
/// parse — of the *old* blob — must not land in the cache.
#[test]
fn publish_refuses_a_parse_from_a_stale_epoch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_path, parsed) = write_blob(dir.path(), "example.com", "example.com");
    let cache = ParsedCertCache::new();

    let epoch = cache.epoch();
    cache.invalidate("example.com");

    assert!(
        !cache.publish("example.com", epoch, Arc::new(parsed)),
        "the stale parse was refused"
    );
    assert!(cache.get("example.com").is_none(), "nothing was published");
}

/// An invalidation drops the entry and moves the epoch on.
#[test]
fn invalidate_drops_the_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_path, parsed) = write_blob(dir.path(), "example.com", "example.com");
    let cache = ParsedCertCache::new();
    let epoch = cache.epoch();
    assert!(cache.publish("example.com", epoch, Arc::new(parsed)));
    assert_eq!(cache.len(), 1);

    cache.invalidate("example.com");

    assert!(cache.get("example.com").is_none(), "the entry is gone");
    assert_eq!(cache.len(), 0);
    assert!(
        cache.epoch() > epoch,
        "the epoch moved, so pending publishes are cancelled"
    );
}

/// The `+rsa` blob of a certificate shares the entry of its ECDSA
/// twin: the key is the cert primary domain, not the file name.
#[test]
fn invalidate_blob_maps_the_rsa_variant_onto_the_same_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_path, parsed) = write_blob(dir.path(), "example.com", "example.com");
    let cache = ParsedCertCache::new();
    let epoch = cache.epoch();
    assert!(cache.publish("example.com", epoch, Arc::new(parsed)));

    cache.invalidate_blob("example.com+rsa");

    assert!(
        cache.get("example.com").is_none(),
        "the RSA variant invalidated the same entry"
    );
}

/// The key is the cert primary domain, not the SNI: one wildcard
/// certificate covers many SNIs and occupies one entry.
#[test]
fn one_entry_serves_every_sni_of_the_same_cert() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_path, parsed) = write_blob(dir.path(), "*.example.com", "*.example.com");
    let cache = ParsedCertCache::new();
    let epoch = cache.epoch();
    assert!(cache.publish("*.example.com", epoch, Arc::new(parsed)));

    assert_eq!(cache.len(), 1, "one entry for the whole certificate");
    assert!(
        cache.get("*.example.com").is_some(),
        "every SNI of this cert resolves to the same entry"
    );
}
