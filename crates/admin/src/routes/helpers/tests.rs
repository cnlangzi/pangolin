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

/// The three cases a handler that writes a credential has to tell
/// apart.
#[test]
fn a_form_field_tells_absent_empty_and_undecodable_apart() {
    assert_eq!(
        form_field(b"a=1", "token", false),
        FormField::Absent,
        "a body without the field"
    );
    assert_eq!(
        form_field(b"token=", "token", false),
        FormField::Value(String::new()),
        "a field that is there and empty"
    );
    assert_eq!(
        form_field(b"token=%FF", "token", false),
        FormField::Undecodable,
        "a value that is not valid UTF-8"
    );
    assert_eq!(
        form_field(b"token=abc", "token", false),
        FormField::Value("abc".to_string())
    );
}

/// A body that carries the key twice is malformed, but it must not
/// change the answer: the first occurrence that carries a value
/// decides — the rule `require_param` has always used.
#[test]
fn a_duplicated_field_yields_the_first_value() {
    assert_eq!(
        form_field(b"token=&token=abc", "token", false),
        FormField::Value("abc".to_string())
    );
    assert_eq!(
        require_param(b"token=&token=abc", "token"),
        Some("abc".to_string())
    );
    assert_eq!(
        require_param(b"token=abc&token=", "token"),
        Some("abc".to_string())
    );
}

/// The `+` rule is the content type's: a space arrives as a `+`, a
/// literal plus as `%2B`.
#[test]
fn a_form_field_decodes_the_content_types_plus() {
    assert_eq!(
        form_field(b"token=ab%2Bcd", "token", true),
        FormField::Value("ab+cd".to_string()),
        "a literal plus survives"
    );
    assert_eq!(
        form_field(b"token=ab%2Bcd+", "token", true),
        FormField::Value("ab+cd ".to_string()),
        "a trailing space arrives as a `+`"
    );
    assert_eq!(
        form_field(b"token=ab+cd", "token", false),
        FormField::Value("ab+cd".to_string()),
        "without the rule a raw `+` is a plus"
    );
}
