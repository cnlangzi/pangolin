use super::*;

/// The HTTP/3 endpoint mirrors the HTTPS listener's port number: the
/// same host, the same port, over UDP.
#[test]
fn the_h3_address_mirrors_the_https_address() {
    let addr = h3_addr("0.0.0.0:443").expect("the address resolves");
    assert_eq!(addr.port(), 443);
    assert!(addr.ip().is_unspecified());
}

/// An empty host means "every interface" — the same reading pingora's
/// own listener gives `":443"`.
#[test]
fn an_empty_host_binds_every_interface() {
    let addr = h3_addr(":8443").expect("the address resolves");
    assert_eq!(addr.port(), 8443);
    assert!(addr.ip().is_unspecified());
}

/// There is no port to mirror when the HTTPS listener is off: the
/// HTTP/3 endpoint does not start then (issue #377, R5).
#[test]
fn an_address_without_a_port_has_no_h3_endpoint() {
    assert!(h3_addr(":0").is_none(), "the port zero means off");
    assert!(h3_addr("").is_none(), "an empty address means off");
    assert!(h3_addr("0.0.0.0:0").is_none(), "a port zero means off");
    assert!(h3_addr("not-an-address").is_none(), "garbage is refused");
}
