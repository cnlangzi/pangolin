use super::*;

#[test]
fn parse_form_decodes_a_plus_as_a_space() {
    // `application/x-www-form-urlencoded` encodes a space as `+`
    // and a literal plus as `%2B` — both must survive the round
    // trip, otherwise every space of a free-text field (the
    // custom 429 page, a rule note) is stored as a `+`.
    let body = b"note=Slow+down+%26+calm&plus=a%2Bb";
    let params = parse_form(body);
    assert_eq!(
        params.get("note").map(String::as_str),
        Some("Slow down & calm")
    );
    assert_eq!(params.get("plus").map(String::as_str), Some("a+b"));
}

#[test]
fn parse_form_handles_a_missing_value() {
    let params = parse_form(b"a=1&b&c=");
    assert_eq!(params.get("a").map(String::as_str), Some("1"));
    assert!(!params.contains_key("b"));
    assert_eq!(params.get("c").map(String::as_str), Some(""));
}
