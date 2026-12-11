use super::*;

#[test]
fn a_single_data_frame_is_parsed() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"data: hello\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "hello");
    assert_eq!(frames[0].event, None);
}

#[test]
fn the_event_field_is_read() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"event: command\ndata: {\"id\":\"c-1\"}\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event.as_deref(), Some("command"));
    assert_eq!(frames[0].data, "{\"id\":\"c-1\"}");
}

#[test]
fn several_data_lines_are_joined_with_a_newline() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"data: one\ndata: two\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "one\ntwo");
}

#[test]
fn a_comment_is_ignored() {
    let mut parser = SseParser::new();
    let frames = parser.push(b": keep-alive\ndata: hello\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "hello");
}

#[test]
fn a_frame_without_data_is_not_dispatched() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"event: ping\n\ndata: hello\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "hello");
    // The event type of the frame that was dropped does not leak
    // into the next one.
    assert_eq!(frames[0].event, None);
}

#[test]
fn the_id_and_the_retry_are_read() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"id: 42\nretry: 1500\ndata: hello\n\n");
    assert_eq!(frames[0].id.as_deref(), Some("42"));
    assert_eq!(frames[0].retry, Some(1500));
}

#[test]
fn a_frame_split_across_chunks_is_still_parsed() {
    let mut parser = SseParser::new();
    assert!(parser.push(b"data: hel").is_empty());
    assert!(parser.push(b"lo").is_empty());
    let frames = parser.push(b"\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "hello");
}

#[test]
fn a_crlf_split_across_chunks_is_still_parsed() {
    let mut parser = SseParser::new();
    assert!(parser.push(b"data: hello\r").is_empty());
    let frames = parser.push(b"\n\r\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "hello");
}

#[test]
fn several_frames_in_one_chunk_are_parsed() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"data: one\n\ndata: two\n\n");
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].data, "one");
    assert_eq!(frames[1].data, "two");
}

#[test]
fn a_field_without_a_colon_is_a_field_with_an_empty_value() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"data\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "");
}

#[test]
fn only_one_leading_space_of_the_value_is_dropped() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"data:  hello\n\n");
    assert_eq!(frames[0].data, " hello");
}

#[test]
fn the_last_line_of_the_stream_is_read_at_the_end() {
    let mut parser = SseParser::new();
    assert!(parser.push(b"data: hello").is_empty());
    let frames = parser.finish();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "hello");
}

#[test]
fn an_unknown_field_is_ignored() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"whatever: value\ndata: hello\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "hello");
}
