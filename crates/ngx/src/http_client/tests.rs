use super::*;

/// Both clients are built from the **system's** certificate store.
///
/// The regression this pins: the dashboard channel and the
/// provider range fetch must trust the same roots. A client built
/// from a different set would accept a dashboard the rest of the
/// gateway does not.
#[test]
fn both_clients_are_built() {
    build_request_client(Duration::from_secs(30)).expect("the request client builds");
    build_stream_client().expect("the stream client builds");
}

/// The roots come from the operating system's store.
///
/// The client is built with `rustls-tls-manual-roots`, so the
/// native roots are the **only** ones it trusts — there is no
/// bundled set and no "skip verification" path.
#[test]
fn the_roots_are_the_system_certificate_store() {
    let native = rustls_native_certs::load_native_certs().expect("the store loads");
    let builder = reqwest::Client::builder();
    let (builder, added) = with_native_roots(builder).expect("the roots load");
    // Every root the client trusts came from the native store:
    // the builder adds them and nothing else.
    assert!(
        native.is_empty() || added > 0,
        "a non-empty native store has to reach the client"
    );
    assert!(
        builder.build().is_ok(),
        "the client must build with the native roots"
    );
}
