use super::*;

#[test]
fn the_envelope_carries_the_code_the_message_and_the_field() {
    let err = ApiError::unprocessable("backend_invalid", "Invalid backend", Some("backend"));
    let body = error_body(&err);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(json["error"]["code"], "backend_invalid");
    assert_eq!(json["error"]["message"], "Invalid backend");
    assert_eq!(json["error"]["field"], "backend");
}

#[test]
fn an_error_without_a_field_carries_a_null_one() {
    let err = ApiError::not_found("site_not_found", "no such site");
    let body = error_body(&err);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert!(json["error"]["field"].is_null(), "{json}");
}
