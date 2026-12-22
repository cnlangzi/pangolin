use super::*;
use openssl::ssl::AlpnError;
use std::path::Path;

// ---- split_blob tests (fix-cert-valid) ----
//
// Synthetic PEM bodies — `split_blob` is a string parser and
// doesn't validate cert structure, so real cert content isn't
// needed for these tests. Real cert parsing happens later in the
// callback (`X509::from_pem`) and is exercised by the ACME
// integration test suite.
const LEAF_BODY: &str = "leaf";
const INTERMEDIATE_BODY: &str = "intermediate";
const ROOT_BODY: &str = "root";
const KEY_BODY: &str = "key";

fn leaf_pem() -> String {
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----",
        LEAF_BODY
    )
}
fn intermediate_pem() -> String {
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----",
        INTERMEDIATE_BODY
    )
}
fn root_pem() -> String {
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----",
        ROOT_BODY
    )
}
fn key_pem() -> String {
    format!(
        "-----BEGIN EC PRIVATE KEY-----\n{}\n-----END EC PRIVATE KEY-----",
        KEY_BODY
    )
}

/// The chain layout `instant_acme::order.certificate()` returns
/// is leaf first, then intermediates, optionally root. `build_blob`
/// in `acme.rs` writes them in that order, so `split_blob` must
/// hand back every block — the bug it fixed was dropping the
/// intermediates, which made Chrome show "Your connection is
/// not secure" because Chrome has disabled AIA fetching.
#[test]
fn split_blob_returns_full_chain_leaf_first() {
    let blob = format!(
        "{}\n{}\n{}\n{}\n",
        key_pem(),
        leaf_pem(),
        intermediate_pem(),
        root_pem(),
    );

    let (key, certs) = split_blob(&blob).expect("blob parses");

    assert_eq!(key, key_pem(), "key is the trimmed key block");
    assert_eq!(certs.len(), 3, "leaf + intermediate + root");
    assert!(certs[0].contains(LEAF_BODY), "first is leaf");
    assert!(
        certs[1].contains(INTERMEDIATE_BODY),
        "second is intermediate"
    );
    assert!(certs[2].contains(ROOT_BODY), "third is root");
}

/// The on-disk blob format also covers the leaf-only case
/// (single-cert issuance from a non-LE source, or a PEM file
/// imported by hand). `split_blob` must still succeed and return
/// a one-element chain.
#[test]
fn split_blob_returns_single_cert_when_chain_has_only_leaf() {
    let blob = format!("{}\n{}\n", key_pem(), leaf_pem());

    let (key, certs) = split_blob(&blob).expect("blob parses");

    assert_eq!(certs.len(), 1);
    assert!(certs[0].contains(LEAF_BODY));
    assert_eq!(key, key_pem());
}

/// Trailing garbage after the last CERTIFICATE block — e.g. an
/// operator appending comments or whitespace — must not crash and
/// must not be mistaken for a CERTIFICATE block.
#[test]
fn split_blob_ignores_trailing_text() {
    let blob = format!(
        "{}\n{}\n{}\n# manually appended comment\n",
        key_pem(),
        leaf_pem(),
        intermediate_pem(),
    );

    let (_, certs) = split_blob(&blob).expect("blob parses");

    assert_eq!(certs.len(), 2, "leaf + intermediate, trailing text ignored");
    assert!(certs[1].contains(INTERMEDIATE_BODY));
}

/// Multiple intermediates — real Let's Encrypt chains are leaf,
/// 1 intermediate, then root. `split_blob` must hand them all
/// back in order so `ssl_add_chain_cert` installs each one.
#[test]
fn split_blob_handles_multiple_intermediates() {
    let blob = format!(
        "{}\n{}\n{}\n{}\n",
        key_pem(),
        leaf_pem(),
        intermediate_pem(),
        intermediate_pem(),
    );

    let (_, certs) = split_blob(&blob).expect("blob parses");
    assert_eq!(certs.len(), 3, "leaf + two intermediates");
}

/// No `PRIVATE KEY` block before the first cert is a hard error:
/// the blob isn't a key+cert pair, it's a stray chain file. Match
/// the prior behaviour so operators see the same diagnostic.
#[test]
fn split_blob_rejects_blob_without_key() {
    let blob = format!("{}\n", leaf_pem());
    assert!(
        split_blob(&blob).is_err(),
        "missing PRIVATE KEY is rejected"
    );
}

/// Truncated trailing block (BEGIN without END) must surface as a
/// clear parse error, not silently drop the malformed chain entry.
/// (A leaf-only blob missing the END marker is also caught here.)
#[test]
fn split_blob_rejects_truncated_trailing_block() {
    let blob = format!(
        "{}\n{}\n-----BEGIN CERTIFICATE-----\n{}",
        key_pem(),
        leaf_pem(),
        INTERMEDIATE_BODY,
    );
    assert!(
        split_blob(&blob).is_err(),
        "truncated chain tail is rejected"
    );
}

// ---- pick_protocol tests (per-SNI dynamic ALPN, origin/main) ----
//
// Build a wire-format ALPN list from a slice of protocol names.
fn alpn(items: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in items {
        assert!(
            !p.is_empty() && p.len() <= 255,
            "alpn proto len out of range"
        );
        out.push(p.len() as u8);
        out.extend_from_slice(p);
    }
    out
}

#[test]
fn pick_protocol_first_match() {
    let wire = alpn(&[b"h2", b"http/1.1"]);
    assert_eq!(pick_protocol(&wire, b"h2"), Some(&b"h2"[..]));
    assert_eq!(pick_protocol(&wire, b"http/1.1"), Some(&b"http/1.1"[..]));
}

#[test]
fn pick_protocol_reverse_order() {
    // Client prefers h1 first; the callback should still return h2
    // if h2 is the target.
    let wire = alpn(&[b"http/1.1", b"h2"]);
    assert_eq!(pick_protocol(&wire, b"h2"), Some(&b"h2"[..]));
}

#[test]
fn pick_protocol_miss_returns_none() {
    let wire = alpn(&[b"h2", b"http/1.1"]);
    assert_eq!(pick_protocol(&wire, b"spdy/3"), None);
}

#[test]
fn pick_protocol_empty_input() {
    assert_eq!(pick_protocol(&[], b"h2"), None);
}

#[test]
fn pick_protocol_ignores_malformed_entries() {
    // len=0 is malformed; the walker should bail out and return None
    // rather than panic or walk past the end of the buffer.
    let wire = vec![0u8];
    assert_eq!(pick_protocol(&wire, b"h2"), None);

    // len=5 but only 1 byte left is also malformed.
    let wire = vec![5u8, b'h'];
    assert_eq!(pick_protocol(&wire, b"h2"), None);
}

#[test]
fn pick_protocol_h2_05d8_aka_h2c() {
    // h2c (HTTP/2 over cleartext) is sometimes offered; we treat it
    // as a non-match (we only do TLS h2). The fallback path in
    // `install_dynamic_alpn` then falls back to http/1.1.
    let wire = alpn(&[b"h2c", b"http/1.1"]);
    assert_eq!(pick_protocol(&wire, b"h2"), None);
    assert_eq!(pick_protocol(&wire, b"http/1.1"), Some(&b"http/1.1"[..]));
}

// ---- select_alpn policy tests ----
//
// These cover the per-SNI policy from `install_dynamic_alpn`. The
// policy is transport-aware: a tunnel on QUIC may negotiate h2, a
// tunnel on the WebSocket/yamux fallback may not. See the
// `TlsConfig` doc and `docs/configuration.md`.

#[test]
fn select_alpn_non_tunnel_follows_the_global_knob() {
    let wire = alpn(&[b"h2", b"http/1.1"]);
    // Non-tunnel + enable_h2 → h2 picked.
    assert_eq!(select_alpn(false, None, true, &wire), Ok(&b"h2"[..]));
    // Non-tunnel + enable_h2=false → http/1.1 picked.
    assert_eq!(select_alpn(false, None, false, &wire), Ok(&b"http/1.1"[..]));
}

#[test]
fn select_alpn_non_tunnel_falls_back_to_other_protocol() {
    // Non-tunnel + enable_h2: client offers only http/1.1 → must
    // fall back to http/1.1 (so curl --http1.1 still works).
    let wire = alpn(&[b"http/1.1"]);
    assert_eq!(select_alpn(false, None, true, &wire), Ok(&b"http/1.1"[..]));

    // Non-tunnel + enable_h2=false: client offers only h2 → must
    // fall back to h2 (mirrors the http1.1-only-client case).
    let wire = alpn(&[b"h2"]);
    assert_eq!(select_alpn(false, None, false, &wire), Ok(&b"h2"[..]));
}

/// A tunnel on **QUIC** negotiates h2: the QUIC transport carries
/// one bidirectional stream per request and no multiplexer, so the
/// yamux race cannot happen there. The global knob still decides
/// whether h2 is the *target*.
#[test]
fn select_alpn_quic_tunnel_negotiates_h2() {
    let wire = alpn(&[b"h2", b"http/1.1"]);
    assert_eq!(
        select_alpn(true, Some(TransportKind::Quic), true, &wire),
        Ok(&b"h2"[..])
    );
    // The knob still governs: with enable_h2=false the target is
    // http/1.1.
    assert_eq!(
        select_alpn(true, Some(TransportKind::Quic), false, &wire),
        Ok(&b"http/1.1"[..])
    );
    // A client that offers no h2 falls back to http/1.1.
    let wire = alpn(&[b"http/1.1"]);
    assert_eq!(
        select_alpn(true, Some(TransportKind::Quic), true, &wire),
        Ok(&b"http/1.1"[..])
    );
}

/// A tunnel on the **WebSocket/TCP fallback** stays on HTTP/1.1:
/// the fallback layers `tokio-yamux` over the WebSocket, and h2
/// trips its stream-state race (issue #66).
#[test]
fn select_alpn_websocket_tunnel_prefers_http11() {
    let wire = alpn(&[b"h2", b"http/1.1"]);
    assert_eq!(
        select_alpn(true, Some(TransportKind::Tcp), true, &wire),
        Ok(&b"http/1.1"[..])
    );
    // The knob does not change that: the fallback keeps h1 even
    // with enable_h2 on.
    assert_eq!(
        select_alpn(true, Some(TransportKind::Tcp), false, &wire),
        Ok(&b"http/1.1"[..])
    );
}

/// A client that offers only h2 to a WebSocket-tunneled vhost is
/// NOACKed rather than served an h2 session that would trip the
/// yamux race. This is the regression test for the h2+tunnel bug
/// (issue #66): pre-fix, the callback fell back to h2 here.
#[test]
fn select_alpn_websocket_tunnel_rejects_h2_only_client() {
    let wire = alpn(&[b"h2"]);
    assert_eq!(
        select_alpn(true, Some(TransportKind::Tcp), true, &wire),
        Err(AlpnError::NOACK)
    );
}

/// A tunnel with **no live session** — offline, or a transport the
/// gateway does not know — is answered conservatively with
/// HTTP/1.1: the tun may come back on the WebSocket fallback,
/// where the race lives.
#[test]
fn select_alpn_offline_tunnel_prefers_http11() {
    let wire = alpn(&[b"h2", b"http/1.1"]);
    assert_eq!(select_alpn(true, None, true, &wire), Ok(&b"http/1.1"[..]));
    let wire = alpn(&[b"h2"]);
    assert_eq!(select_alpn(true, None, true, &wire), Err(AlpnError::NOACK));
}

#[test]
fn select_alpn_no_noack_when_neither_protocol_offered() {
    // Client offers only an unrelated protocol — NOACK in every path.
    let wire = alpn(&[b"spdy/3"]);
    assert_eq!(
        select_alpn(true, Some(TransportKind::Quic), true, &wire),
        Err(AlpnError::NOACK)
    );
    assert_eq!(
        select_alpn(true, Some(TransportKind::Tcp), true, &wire),
        Err(AlpnError::NOACK)
    );
    assert_eq!(select_alpn(true, None, true, &wire), Err(AlpnError::NOACK));
    assert_eq!(select_alpn(false, None, true, &wire), Err(AlpnError::NOACK));
    assert_eq!(
        select_alpn(false, None, false, &wire),
        Err(AlpnError::NOACK)
    );
}

// ---- the parsed-certificate cache (issue #328) ----
//
// The SNI callback used to read the blob from disk and parse the PEM
// on every handshake. These tests pin the cache in front of it: the
// hit path does no file system call at all, and a renewal is visible
// as soon as the cache is invalidated.

// A cert-link cache that maps `example.com` to the cert primary
// `example.com`.
//
// The link cache is derived from the database, so the test builds a
// database. The full migration history is overkill here — the two
// tables the link derivation reads are enough.
fn cert_link_cache() -> CertLinkCache {
    let conn = rusqlite::Connection::open_in_memory().expect("in-memory db");
    conn.execute_batch(
        "CREATE TABLE domains (domain TEXT PRIMARY KEY);
         CREATE TABLE certs (domain TEXT PRIMARY KEY, sans TEXT NOT NULL, status TEXT NOT NULL);",
    )
    .expect("schema");
    conn.execute("INSERT INTO domains (domain) VALUES ('example.com')", [])
        .expect("domain row");
    conn.execute(
        "INSERT INTO certs (domain, sans, status)
         VALUES ('example.com', '[\"example.com\"]', 'issued')",
        [],
    )
    .expect("cert row");
    CertLinkCache::load_from_db(&conn).expect("load the link cache")
}

/// Write a certificate blob for `host` into `dir`.
///
/// The layout is the autocert one: the key PEM first, then the
/// certificate PEM.
fn write_blob(dir: &Path, host: &str) -> std::path::PathBuf {
    let (key_pem, cert_pem) = crate::cert_cache::tests::self_signed(host);
    let path = dir.join(host);
    std::fs::write(
        &path,
        format!("{}\n{}\n", key_pem.trim_end(), cert_pem.trim_end()),
    )
    .expect("write blob");
    path
}

/// An SNI callback over `dir`, with its own parsed-cert cache.
fn callback(dir: &Path, parsed_certs: Arc<ParsedCertCache>) -> SniCertCallback {
    SniCertCallback::new(Arc::new(dir.to_path_buf()), cert_link_cache(), parsed_certs)
}

/// The second handshake for the same SNI does not read the disk.
///
/// The blob is renamed away between the two resolutions: a callback
/// that read the disk would not find it any more, so the second
/// resolution can only succeed on a cache hit.
#[tokio::test]
async fn sni_callback_reuses_parsed_cert_without_disk_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let blob = write_blob(dir.path(), "example.com");
    let parsed_certs = Arc::new(ParsedCertCache::new());
    let cb = callback(dir.path(), parsed_certs.clone());

    let first = cb.resolve("example.com").await.expect("resolved");
    let first_der = first.leaf.to_der().expect("der");

    std::fs::rename(&blob, dir.path().join("moved-away")).expect("rename the blob");

    let second = cb.resolve("example.com").await.expect("still resolved");
    assert_eq!(
        second.leaf.to_der().expect("der"),
        first_der,
        "the cached certificate is served, not one read from the disk"
    );
}

/// A renewed certificate is served as soon as the cache is invalidated.
///
/// The invalidation is what the ACME client does right after it
/// writes the new blob.
#[tokio::test]
async fn renewed_cert_is_served_after_cache_invalidation() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_blob(dir.path(), "example.com");
    let parsed_certs = Arc::new(ParsedCertCache::new());
    let cb = callback(dir.path(), parsed_certs.clone());

    let first = cb.resolve("example.com").await.expect("resolved");
    let first_der = first.leaf.to_der().expect("der");

    // The renewal: a new blob on disk, then the invalidation.
    write_blob(dir.path(), "example.com");
    parsed_certs.invalidate_blob("example.com");

    let second = cb.resolve("example.com").await.expect("resolved");
    assert_ne!(
        second.leaf.to_der().expect("der"),
        first_der,
        "the renewed certificate is served"
    );
}

/// An SNI with no link resolves to nothing — and nothing is cached
/// for it, so a later link is picked up immediately.
#[tokio::test]
async fn sni_without_a_cert_link_resolves_to_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let parsed_certs = Arc::new(ParsedCertCache::new());
    let cb = callback(dir.path(), parsed_certs.clone());

    assert!(
        cb.resolve("other.test").await.is_none(),
        "no link, no certificate"
    );
    assert_eq!(parsed_certs.len(), 0, "a failure is not cached");
}

/// The SNI is normalized the same way in both callbacks.
#[test]
fn normalize_sni_lowercases_only_when_it_has_to() {
    assert_eq!(normalize_sni("example.com"), "example.com");
    assert_eq!(normalize_sni("EXAMPLE.com"), "example.com");
    assert_eq!(normalize_sni("Example.COM"), "example.com");
    // A trailing dot is trimmed by the link lookup, not here.
    assert_eq!(normalize_sni("example.com."), "example.com.");
    // Non-ASCII falls back to the Unicode-aware lowercase.
    assert_eq!(normalize_sni("ÉXAMPLE.com"), "éxample.com");
}

// ---- parse_blob tests (issue #377) ----

/// A real self-signed certificate: `parse_blob` has to produce two
/// usable representations out of it, and neither openssl nor rustls
/// accepts a PEM-looking string.
fn real_self_signed(cn: &str) -> (String, String) {
    use openssl::ec::{EcGroup, EcKey};
    use openssl::nid::Nid;
    use openssl::x509::X509NameBuilder;
    use openssl::x509::extension::BasicConstraints;

    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).expect("curve");
    let key = EcKey::generate(&group).expect("key");
    let key_pem = String::from_utf8(key.private_key_to_pem().expect("key pem")).expect("utf8");
    let pkey = openssl::pkey::PKey::from_ec_key(key).expect("pkey");

    let mut builder = X509::builder().expect("builder");
    builder.set_version(2).expect("version");
    let mut name = X509NameBuilder::new().expect("name builder");
    name.append_entry_by_text("CN", cn).expect("cn");
    let name = name.build();
    builder.set_subject_name(&name).expect("subject");
    builder.set_issuer_name(&name).expect("issuer");
    builder.set_pubkey(&pkey).expect("pubkey");
    builder
        .set_not_before(&openssl::asn1::Asn1Time::days_from_now(0).expect("not before"))
        .expect("set not before");
    builder
        .set_not_after(&openssl::asn1::Asn1Time::days_from_now(365).expect("not after"))
        .expect("set not after");
    let mut serial = openssl::bn::BigNum::new().expect("bn");
    serial
        .rand(64, openssl::bn::MsbOption::MAYBE_ZERO, false)
        .expect("serial");
    builder
        .set_serial_number(&serial.to_asn1_integer().expect("serial integer"))
        .expect("set serial");
    builder
        .append_extension(BasicConstraints::new().critical().ca().build().expect("bc"))
        .expect("append extension");
    builder
        .sign(&pkey, openssl::hash::MessageDigest::sha256())
        .expect("sign");

    (
        key_pem,
        String::from_utf8(builder.build().to_pem().expect("cert pem")).expect("utf8"),
    )
}

/// One parse of one blob produces **both** representations: the
/// OpenSSL objects the TCP handshake installs and the rustls
/// `CertifiedKey` the QUIC handshake presents.
///
/// Two representations of the same key material in **one** cache
/// entry: a second cache would be a second truth about the same
/// certificate, and the two could drift (issue #377, R10).
#[test]
fn parse_blob_produces_the_openssl_and_the_rustls_representation() {
    let (key_pem, cert_pem) = real_self_signed("app.example.com");
    let blob = format!("{}\n{}\n", key_pem.trim_end(), cert_pem.trim_end());
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("app.example.com");
    std::fs::write(&source, &blob).expect("write");
    let stamp = FileStamp::of(&source).expect("stamp");

    let cert = parse_blob(&blob, source.clone(), stamp).expect("the blob parses");

    assert!(
        cert.chain.is_empty(),
        "a self-signed certificate has no chain"
    );
    let key = cert.rustls.expect("the rustls view of the certificate");
    assert_eq!(key.cert.len(), 1, "the leaf is the only certificate");
    assert_eq!(
        key.cert[0].as_ref(),
        cert.leaf.to_der().expect("der"),
        "both representations describe the same certificate"
    );
}
