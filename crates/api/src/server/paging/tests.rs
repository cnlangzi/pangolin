use super::*;

/// A page with the given parameters.
fn page(limit: Option<usize>, offset: Option<usize>) -> Page {
    Page { limit, offset }
}

#[test]
fn a_page_without_parameters_is_the_whole_list() {
    let items = [0, 1, 2, 3, 4];
    assert_eq!(page(None, None).slice(&items), &items[..]);
}

#[test]
fn a_limit_alone_takes_the_first_entries() {
    let items = [0, 1, 2, 3, 4];
    assert_eq!(page(Some(2), None).slice(&items), &items[..2]);
}

#[test]
fn an_offset_alone_skips_to_the_end() {
    let items = [0, 1, 2, 3, 4];
    assert_eq!(page(None, Some(3)).slice(&items), &items[3..]);
}

#[test]
fn a_limit_and_an_offset_take_one_segment() {
    let items = [0, 1, 2, 3, 4];
    assert_eq!(page(Some(2), Some(3)).slice(&items), &items[3..5]);
}

#[test]
fn an_offset_past_the_end_is_an_empty_page() {
    let items = [0, 1, 2, 3, 4];
    assert!(page(None, Some(100_000)).slice(&items).is_empty());
    assert!(page(Some(2), Some(100_000)).slice(&items).is_empty());
}

#[test]
fn a_limit_past_the_end_is_the_rest_of_the_list() {
    let items = [0, 1, 2, 3, 4];
    assert_eq!(page(Some(100_000), None).slice(&items), &items[..]);
}

#[test]
fn a_limit_may_not_be_zero() {
    let err = parse_limit("0").expect_err("a limit of zero is invalid");
    assert_eq!(err.status, 422);
    assert_eq!(err.code, "limit_invalid");
    assert_eq!(err.field.as_deref(), Some("limit"));
}

#[test]
fn a_limit_may_not_be_a_word_a_fraction_or_a_negative() {
    for raw in ["abc", "1.5", "-1", "", "1 2"] {
        let err = parse_limit(raw).expect_err("the limit is invalid");
        assert_eq!(err.code, "limit_invalid", "{raw}");
        assert_eq!(err.field.as_deref(), Some("limit"), "{raw}");
    }
}

#[test]
fn a_limit_may_not_be_bigger_than_the_platform_holds() {
    let err = parse_limit("99999999999999999999999999").expect_err("the limit is invalid");
    assert_eq!(err.code, "limit_invalid");
}

#[test]
fn an_offset_may_not_be_negative() {
    let err = parse_offset("-1").expect_err("the offset is invalid");
    assert_eq!(err.status, 422);
    assert_eq!(err.code, "offset_invalid");
    assert_eq!(err.field.as_deref(), Some("offset"));
}

#[test]
fn an_offset_of_zero_is_the_start_of_the_list() {
    assert_eq!(parse_offset("0").expect("the offset is valid"), 0);
}

#[test]
fn a_parameter_may_carry_whitespace_and_leading_zeros() {
    assert_eq!(parse_limit("  007 ").expect("the limit is valid"), 7);
    assert_eq!(parse_offset("\t042\n").expect("the offset is valid"), 42);
}
