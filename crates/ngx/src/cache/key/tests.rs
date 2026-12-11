use super::*;

#[test]
fn the_primary_key_carries_the_scheme_the_host_and_the_path() {
    let key = primary_key("http", "example.com", "/a.css");
    let raw = key.primary_key_str().expect("the key is utf-8");
    assert!(raw.contains("http"), "{raw}");
    assert!(raw.contains("example.com"), "{raw}");
    assert!(raw.contains("/a.css"), "{raw}");
}

#[test]
fn the_component_boundaries_are_framed() {
    // "ab" + "c" and "a" + "bc" must not collide.
    let left = primary_key("ab", "c", "/");
    let right = primary_key("a", "bc", "/");
    assert_ne!(left.primary_bin(), right.primary_bin());
}

#[test]
fn two_hosts_two_paths_two_schemes_are_three_different_keys() {
    let base = primary_key("http", "example.com", "/a.css");
    assert_ne!(
        base.primary_bin(),
        primary_key("http", "other.com", "/a.css").primary_bin()
    );
    assert_ne!(
        base.primary_bin(),
        primary_key("http", "example.com", "/b.css").primary_bin()
    );
    assert_ne!(
        base.primary_bin(),
        primary_key("https", "example.com", "/a.css").primary_bin()
    );
}

#[test]
fn the_digest_round_trips_through_its_hex_form() {
    let key = primary_key("http", "example.com", "/a.css");
    let digest = digest(&key);
    assert_eq!(digest_hex(digest), key.combined());
}

#[test]
fn the_variance_is_the_accept_encoding() {
    let gzip = encoding_variance(Some("gzip"));
    let br = encoding_variance(Some("br"));
    let none = encoding_variance(None);
    assert_ne!(gzip, br);
    assert_ne!(gzip, none);
    assert_eq!(gzip, encoding_variance(Some("gzip")));
}

#[test]
fn an_absent_encoding_does_not_collide_with_a_present_one() {
    assert_ne!(encoding_variance(None), encoding_variance(Some("")));
}
