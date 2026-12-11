use super::*;

#[test]
fn the_clock_is_a_unix_timestamp_in_seconds() {
    let now = now_secs();
    // Later than 2020 and earlier than 2100 — a broken clock would
    // put every request outside the timestamp window.
    assert!(now > 1_577_836_800, "{now}");
    assert!(now < 4_102_444_800, "{now}");
}
