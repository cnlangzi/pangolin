use super::{
    AliyunDnsProvider, CloudflareDnsProvider, TencentDnsProvider, chain_message,
    is_zone_not_on_account, scrub_url_query,
};
use hickory_resolver::config::ProtocolConfig;
use std::collections::HashMap;
use std::net::IpAddr;

/// The Aliyun signer produces the RPC API's authentication value —
/// the provider rejects a request whose `Signature` does not
/// match, so a byte change here is a silent credential rotation.
///
/// The expected value was produced by the **pre-upgrade**
/// implementation (`hmac 0.12` / `digest 0.10`) and hard-coded
/// here, so the test cannot certify itself: the digest 0.11
/// migration (issue #200) changed the output *container* type
/// (generic-array → hybrid-array) and the `new_from_slice`
/// constructor, and nothing else.  The parameters mirror what
/// `do_request` assembles — the common RPC envelope plus the
/// call's own arguments.
///
/// **What this pin is not:** it pins *our* bytes, not Aliyun's
/// published algorithm.  `sign()` keys the HMAC with the bare
/// `access_key_secret` and signs the sorted query on its own,
/// whereas Aliyun's RPC spec signs
/// `"<METHOD>&%2F&" + percentEncode(query)` under the key
/// `access_key_secret + "&"`.  That deviation predates issue
/// #200 and is out of its scope — the issue pins the bytes, it
/// does not redesign the algorithm — but the value below must
/// not be read as "spec-correct".  Correcting the algorithm is a
/// separate change, and it has to move this constant with it.
#[test]
fn aliyun_signature_is_unchanged_by_the_digest_0_11_migration() {
    let mut params = HashMap::new();
    params.insert("Action".to_string(), "DescribeDomainRecords".to_string());
    params.insert("Format".to_string(), "JSON".to_string());
    params.insert("Version".to_string(), "2015-01-09".to_string());
    params.insert("AccessKeyId".to_string(), "test-access-key-id".to_string());
    params.insert("SignatureMethod".to_string(), "HMAC-SHA1".to_string());
    params.insert("SignatureVersion".to_string(), "1.0".to_string());
    params.insert(
        "SignatureNonce".to_string(),
        "3f7c1b2a-0000-4a1b-9c8d-0123456789ab".to_string(),
    );
    params.insert("Timestamp".to_string(), "2026-01-02T03:04:05Z".to_string());
    params.insert("RegionId".to_string(), "cn-hangzhou".to_string());
    params.insert("DomainName".to_string(), "example.com".to_string());
    params.insert("RR".to_string(), "_acme-challenge".to_string());
    params.insert("Type".to_string(), "TXT".to_string());
    params.insert(
        "Value".to_string(),
        "challenge token/with+special=chars".to_string(),
    );
    params.insert("TTL".to_string(), "600".to_string());

    let provider = AliyunDnsProvider::new(
        "test-access-key-id".to_string(),
        "test-access-key-secret".to_string(),
        "cn-hangzhou".to_string(),
    )
    .expect("the Aliyun provider builds");
    provider.sign(&mut params);

    assert_eq!(
        params.get("Signature").map(String::as_str),
        Some("vHcjunAwXce3jGejq6t/CsiNCAY=")
    );
}

/// The same pin for the Tencent TC3-HMAC-SHA256 signer: the
/// `Authorization` header carries the signature, so a byte change
/// here turns every DNSPod call into an `AuthFailure` the operator
/// cannot explain.
///
/// The expected value was produced by the **pre-upgrade**
/// implementation (`hmac 0.12` / `digest 0.10`).
#[test]
fn tencent_tc3_signature_is_unchanged_by_the_digest_0_11_migration() {
    let provider =
        TencentDnsProvider::new("test-secret-id".to_string(), "test-secret-key".to_string())
            .expect("the DNSPod provider builds");
    let signature = provider.sign_tc3(
        "2026-01-02",
        1767322445,
        "createrecord",
        r#"{"Domain":"example.com","SubDomain":"_acme-challenge","RecordType":"TXT","RecordLine":"默认","Value":"challenge-token","TTL":600}"#,
    );
    assert_eq!(
        signature,
        "1e3ed317917b3cff18fbfc35d6c312a1f1e3cd911850f58a875d464d9ba55f8f"
    );
}

#[test]
fn txt_resolver_config_queries_exactly_the_cloudflare_resolvers() {
    // hickory-resolver 0.26 dropped the `ResolverConfig::cloudflare()`
    // constructor but kept its address set as `config::CLOUDFLARE`. This
    // pins the four servers the DNS-01 TXT check queries: swapping in
    // another resolver group, or an upstream change to the group, would
    // silently check the TXT against a different view of the zone than
    // the CA uses.
    let config = super::txt_resolver_config();
    let ips: Vec<IpAddr> = config.name_servers.iter().map(|ns| ns.ip).collect();
    let expected: Vec<IpAddr> = vec![
        "1.1.1.1".parse().expect("valid IPv4"),
        "1.0.0.1".parse().expect("valid IPv4"),
        "2606:4700:4700::1111".parse().expect("valid IPv6"),
        "2606:4700:4700::1001".parse().expect("valid IPv6"),
    ];
    assert_eq!(ips, expected);
}

#[test]
fn txt_resolver_config_uses_plain_udp_and_tcp_only() {
    // The 0.24 `cloudflare()` preset talked plain UDP + TCP on port 53.
    // Keep it that way: DoT / DoH / DoQ would change the wire
    // behaviour and need TLS trust roots the gateway does not
    // configure.
    let config = super::txt_resolver_config();
    assert_eq!(config.name_servers.len(), 4, "one server per address");
    for ns in &config.name_servers {
        let protocols: Vec<&ProtocolConfig> = ns.connections.iter().map(|c| &c.protocol).collect();
        assert_eq!(protocols.len(), 2, "expected UDP + TCP: {protocols:?}");
        assert!(matches!(protocols[0], ProtocolConfig::Udp), "{protocols:?}");
        assert!(matches!(protocols[1], ProtocolConfig::Tcp), "{protocols:?}");
        assert_eq!(ns.connections[0].port, 53);
        assert_eq!(ns.connections[1].port, 53);
    }
}

#[test]
fn scrub_url_query_strips_query_string() {
    // Tencent's SecretId travels in URL query — must not survive
    // into log/event messages. Real-world reqwest error string
    // (verbatim from the user's bug report, credential redacted).
    let in_ = "error sending request for url \
                   (https://dnspod.tencentcloudapi.com/?Action=Describe&SecretId=AKID123&Domain=foo) \
                   → invalid peer certificate";
    let out = scrub_url_query(in_);
    assert!(!out.contains("SecretId"), "must redact: {out}");
    assert!(!out.contains("AKID"), "must redact: {out}");
    assert!(out.contains("dnspod.tencentcloudapi.com/?…"), "{out}");
    // Preserve everything outside the URL — multibyte arrow
    // included.
    assert!(out.contains(" → invalid peer certificate"), "{out}");
}

#[test]
fn scrub_url_query_passes_through_non_url_text() {
    // English sentences with `?` are not URLs; do not redact.
    let in_ = "what is this? — a question";
    let out = scrub_url_query(in_);
    assert_eq!(out, in_);
}

#[test]
fn scrub_url_query_handles_url_without_query() {
    let in_ = "GET https://example.com/path/here failed";
    let out = scrub_url_query(in_);
    assert_eq!(out, in_, "URL without `?` is unchanged");
}

#[test]
fn scrub_url_query_handles_multiple_urls() {
    let in_ = "first https://a.com/?k=1 then https://b.com/?j=2 done";
    let out = scrub_url_query(in_);
    assert!(out.contains("https://a.com/?…"), "{out}");
    assert!(out.contains("https://b.com/?…"), "{out}");
    assert!(!out.contains("k=1"), "{out}");
    assert!(!out.contains("j=2"), "{out}");
}

#[test]
fn chain_message_flattens_source_chain() {
    // Simulate a reqwest-style nested error: outer "error sending
    // request" wraps an inner DNS / TLS / IO error. The flatten
    // helper must surface both so operators see the real cause
    // instead of the outer wrapper alone.
    use std::error::Error;
    use std::fmt;

    #[derive(Debug)]
    struct Inner;
    impl fmt::Display for Inner {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("connection refused")
        }
    }
    impl Error for Inner {}

    #[derive(Debug)]
    struct Outer;
    impl fmt::Display for Outer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("error sending request")
        }
    }
    impl Error for Outer {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&Inner)
        }
    }

    let msg = chain_message(&Outer);
    assert!(msg.contains("error sending request"), "{msg}");
    assert!(msg.contains("connection refused"), "{msg}");
    assert!(msg.contains(" → "), "{msg}");
}

#[test]
fn classifier_treats_missing_domain_as_skip() {
    // Known Tencent error codes / phrases that mean "this label
    // is not a zone on the account" — caller should walk to the
    // parent label, not bail.
    for msg in [
        "Tencent DescribeRecords failed: DomainRecordNotExist — domain not found",
        "InvalidParameter.DomainInvalid — bad input",
        "ResourceNotFound.NoDataOfDomain",
        "domain not found",
        "the resource does not exist",
        // DNSPod v3 (2021-03-23) — exact message that broke
        // frtpilot.yaitoo.cn until the classifier learned to
        // accept `domainnotexist` (with optional trailing `s`).
        "Tencent DescribeRecordList failed (SecretId=…PBk8): \
             InvalidParameterValue.DomainNotExists — 当前域名未添加解析",
        // The bare Chinese fallback (in case Tencent ever drops
        // the error code from the response by mistake).
        "当前域名未添加解析,请返回域名列表。",
    ] {
        assert!(is_zone_not_on_account(msg), "should be skippable: {msg}");
    }
}

#[test]
fn classifier_keeps_real_errors_as_fatal() {
    // Auth / signature / rate-limit / 5xx — caller must bubble
    // these so the operator sees the real cause instead of a
    // misleading "no zone found".
    for msg in [
        "Tencent DescribeRecords failed: AuthFailure.SignatureFailure — wrong secret",
        "RequestLimitExceeded",
        "InternalError",
        "connection reset by peer",
        "503 Service Unavailable",
    ] {
        assert!(!is_zone_not_on_account(msg), "must be fatal: {msg}");
    }
}

// ──────────────────────────────────────────────────────────────────
// The outbound client of the DNS providers (issue #308).
//
// Their requests carry the operator's credentials, so the client has
// to verify the server's certificate — a client that skips the check
// hands the credentials to whoever sits in the middle.
// ──────────────────────────────────────────────────────────────────

/// Spawn a TLS server whose certificate nobody signed, and return its
/// port.
///
/// The certificate is self-signed for `127.0.0.1`, so the handshake
/// fails at every client that verifies: the trust store does not
/// know the issuer. The server is a real TLS endpoint — it answers
/// `200` to a client that accepts the certificate — so the test can
/// tell "the certificate was refused" from "the server was never
/// reached".
fn spawn_untrusted_tls_server() -> u16 {
    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::nid::Nid;
    use openssl::pkey::PKey;
    use openssl::ssl::{SslAcceptor, SslMethod};
    use openssl::x509::extension::SubjectAlternativeName;
    use openssl::x509::{X509Builder, X509NameBuilder};

    let group =
        openssl::ec::EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).expect("the P-256 group");
    let ec_key = openssl::ec::EcKey::generate(&group).expect("the EC key");
    let key = PKey::from_ec_key(ec_key).expect("the PKey");

    let mut name = X509NameBuilder::new().expect("the name builder");
    name.append_entry_by_text("CN", "127.0.0.1")
        .expect("the common name");
    let name = name.build();

    let mut builder = X509Builder::new().expect("the certificate builder");
    builder.set_version(2).expect("the certificate version");
    builder.set_subject_name(&name).expect("the subject");
    builder.set_issuer_name(&name).expect("the issuer");
    builder.set_pubkey(&key).expect("the public key");
    let serial_number = openssl::bn::BigNum::from_u32(1).expect("the serial number");
    let serial = serial_number.to_asn1_integer().expect("the serial number");
    builder
        .set_serial_number(&serial)
        .expect("the serial number");
    builder
        .set_not_before(&Asn1Time::days_from_now(0).expect("the not-before"))
        .expect("the not-before");
    builder
        .set_not_after(&Asn1Time::days_from_now(1).expect("the not-after"))
        .expect("the not-after");
    let mut san = SubjectAlternativeName::new();
    san.ip("127.0.0.1");
    let ctx = builder.x509v3_context(None, None);
    builder
        .append_extension(san.build(&ctx).expect("the subject alternative name"))
        .expect("the subject alternative name");
    builder
        .sign(&key, MessageDigest::sha256())
        .expect("the signature");
    let cert = builder.build();

    // The setters take `&mut self` and return `()`, so they cannot be
    // chained — the builder is filled in step by step.
    let mut acceptor =
        SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).expect("the acceptor builder");
    acceptor.set_private_key(&key).expect("the private key");
    acceptor.set_certificate(&cert).expect("the certificate");
    let acceptor = std::sync::Arc::new(acceptor.build());

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the TLS server");
    let port = listener.local_addr().expect("the server address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let acceptor = acceptor.clone();
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                if let Ok(mut tls) = acceptor.accept(stream) {
                    // Read the request head first: a client that
                    // accepts the certificate has to get a real
                    // answer back, so the test can tell "the
                    // certificate was refused" from "the server
                    // answered".
                    let mut head = [0u8; 1024];
                    let _ = tls.read(&mut head);
                    let _ = tls.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    );
                    let _ = tls.flush();
                }
            });
        }
    });
    port
}

/// The DNS providers' client verifies the server's certificate.
///
/// The regression this pins: the providers used to build their own
/// client with `danger_accept_invalid_certs(true)` (issue #308), so
/// a man in the middle could take the Cloudflare token, the Tencent
/// `SecretId` or the Aliyun access key out of the request. The
/// client is the shared one now, and it trusts the system's
/// certificate store — a certificate nobody signed is refused.
#[tokio::test]
async fn the_dns_provider_client_refuses_an_untrusted_certificate() {
    let port = spawn_untrusted_tls_server();
    let provider =
        CloudflareDnsProvider::new("test-api-token".to_string()).expect("the provider builds");
    let error = provider
        .client
        .get(format!("https://127.0.0.1:{port}/"))
        .send()
        .await
        .expect_err("an untrusted certificate has to be refused");
    let message = format!("{error:?}");
    assert!(
        message.to_lowercase().contains("certificate"),
        "the refusal has to name the certificate: {message}"
    );
}
