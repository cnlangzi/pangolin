use super::*;

#[test]
fn a_token_must_be_visible_ascii() {
    assert!(is_valid_token("the-token"));
    assert!(is_valid_token("aBc0123-_=+/"));
    assert!(!is_valid_token(""));
    assert!(!is_valid_token("the token"), "a space ends the credential");
    assert!(
        !is_valid_token("the\ntoken"),
        "a newline is a control character"
    );
    assert!(!is_valid_token("the-token\r"));
    assert!(!is_valid_token("tökén"), "non-ASCII cannot go in a header");
}

#[test]
fn an_https_dash_api_is_allowed() {
    assert!(validate_dash_api("https://dash.example.com/api/v1/").is_ok());
    assert!(validate_dash_api("https://dash.example.com").is_ok());
}

#[test]
fn a_plain_http_dash_api_is_allowed_on_any_host() {
    // The address is the operator's to fill in: a self-hosted
    // deployment or a test environment has no certificate (issue
    // #366). The cost of a clear-text link is documented, not
    // forbidden.
    assert!(validate_dash_api("http://127.0.0.1:8080/api/v1/").is_ok());
    assert!(validate_dash_api("http://localhost:8080/api/v1/").is_ok());
    assert!(validate_dash_api("http://[::1]:8080/api/v1/").is_ok());
    assert!(validate_dash_api("http://dash.example.com/api/v1/").is_ok());
}

#[test]
fn a_dash_api_must_be_an_absolute_url_with_a_host() {
    assert!(validate_dash_api("").is_err());
    assert!(validate_dash_api("dash.example.com/api/v1/").is_err());
    assert!(validate_dash_api("file:///etc/passwd").is_err());
}

#[test]
fn a_dash_api_must_speak_http_or_https() {
    // A typo in the scheme is a mistake at the door, not a surprise
    // at the dial.
    assert_eq!(
        validate_dash_api("ftp://dash.example.com/api/v1/"),
        Err(DashApiError::UnsupportedScheme)
    );
    assert_eq!(
        validate_dash_api("ws://dash.example.com/api/v1/"),
        Err(DashApiError::UnsupportedScheme)
    );
}
