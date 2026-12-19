use super::*;

#[test]
fn the_node_id_is_the_hostname() {
    assert_eq!(node_id_from("gateway-01"), "gateway-01");
    assert_eq!(node_id_from("office.example.com"), "office.example.com");
    assert_eq!(node_id_from("host_1.local"), "host_1.local");
}

#[test]
fn the_node_id_drops_the_characters_the_tunnel_does_not_carry() {
    // The cleaning rule is the tun's own, so a node and its tun spell
    // the same host the same way.
    assert_eq!(node_id_from("my host"), "myhost");
    assert_eq!(node_id_from("bad\r\nname"), "badname");
    assert_eq!(node_id_from("tab\tname"), "tabname");
    assert_eq!(node_id_from("héllo"), "hllo");
    assert_eq!(node_id_from("a=b"), "ab");
}

#[test]
fn the_node_id_is_cut_at_the_tunnels_limit() {
    let long = "a".repeat(100);
    let id = node_id_from(&long);
    assert_eq!(id.len(), 64, "the tun cuts the hostname at 64 characters");
    assert_eq!(id, "a".repeat(64));
}

#[test]
fn a_host_that_cannot_name_itself_falls_back() {
    assert_eq!(node_id_from(""), FALLBACK_NODE_ID);
    assert_eq!(node_id_from("!!!"), FALLBACK_NODE_ID);
    assert_eq!(node_id_from(" \r\n\t"), FALLBACK_NODE_ID);
}

#[test]
fn the_live_node_id_is_never_empty() {
    // Whatever the host is called, the node has an id: the fallback
    // covers the case where it cannot be read at all.
    let id = node_id();
    assert!(!id.is_empty());
    assert!(
        id.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
        "the node id must survive the tun's cleaning rule: {id}"
    );
    assert!(id.len() <= 64, "the node id must be cut at 64 characters");
}
