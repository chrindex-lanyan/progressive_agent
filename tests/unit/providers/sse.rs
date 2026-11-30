use super::*;

fn decode(chunks: &[&[u8]], max: usize) -> Result<Vec<SseEvent>, SseError> {
    let mut decoder = Decoder::new(max);
    let mut events = Vec::new();
    for chunk in chunks {
        events.extend(decoder.push(chunk)?);
    }
    events.extend(decoder.finish()?);
    Ok(events)
}

fn event(event: Option<&str>, data: &str) -> SseEvent {
    SseEvent {
        event: event.map(str::to_owned),
        data: data.to_owned(),
    }
}

#[test]
fn lf_crlf_and_bare_cr_are_equivalent() {
    for separator in [b"\n".as_slice(), b"\r\n".as_slice(), b"\r".as_slice()] {
        let mut stream = Vec::new();
        stream.extend_from_slice(b"event: message");
        stream.extend_from_slice(separator);
        stream.extend_from_slice(b"data: hello");
        stream.extend_from_slice(separator);
        stream.extend_from_slice(separator);
        let events = decode(&[&stream], 1024).unwrap();
        assert_eq!(
            events,
            vec![event(Some("message"), "hello")],
            "separator {separator:?}"
        );
    }
}

#[test]
fn every_split_of_lf_stream_including_chinese() {
    let stream = b"event: message\ndata: \xE4\xBD\xA0\xE5\xA5\xBD world\n\n";
    for split in 0..=stream.len() {
        let events = decode(&[&stream[..split], &stream[split..]], 1024).unwrap();
        assert_eq!(
            events,
            vec![event(Some("message"), "你好 world")],
            "split {split}"
        );
    }
}

#[test]
fn every_split_of_crlf_stream() {
    let stream = b"event: message\r\ndata: \xE4\xBD\xA0\xE5\xA5\xBD\r\n\r\n";
    for split in 0..=stream.len() {
        let events = decode(&[&stream[..split], &stream[split..]], 1024).unwrap();
        assert_eq!(
            events,
            vec![event(Some("message"), "你好")],
            "split {split}"
        );
    }
}

#[test]
fn crlf_pair_split_between_chunks() {
    let mut decoder = Decoder::new(64);
    assert!(decoder.push(b"data: a\r").unwrap().is_empty());
    let events = decoder.push(b"\ndata: b\r").unwrap();
    assert!(events.is_empty());
    let events = decoder.push(b"\n\r").unwrap();
    assert!(events.is_empty());
    let events = decoder.push(b"\n").unwrap();
    assert_eq!(events, vec![event(None, "a\nb")]);
    assert!(decoder.finish().unwrap().is_empty());
}

#[test]
fn multiple_data_lines_and_space_rule() {
    assert_eq!(
        decode(&[b"data: one\ndata: two\n\n"], 1024).unwrap(),
        vec![event(None, "one\ntwo")]
    );
    // Exactly one ASCII space after the colon is removed; later spaces stay.
    assert_eq!(
        decode(&[b"data:  two spaces\n\n"], 1024).unwrap(),
        vec![event(None, " two spaces")]
    );
    assert_eq!(
        decode(&[b"data:no-space\n\n"], 1024).unwrap(),
        vec![event(None, "no-space")]
    );
    assert_eq!(
        decode(&[b"data:\n\n"], 1024).unwrap(),
        vec![event(None, "")]
    );
    assert_eq!(
        decode(&[b"data: a\ndata:\n\n"], 1024).unwrap(),
        vec![event(None, "a\n")]
    );
    assert_eq!(decode(&[b"data\n\n"], 1024).unwrap(), vec![event(None, "")]);
    assert_eq!(
        decode(&[b"data: a:b:c\n\n"], 1024).unwrap(),
        vec![event(None, "a:b:c")]
    );
}

#[test]
fn comments_and_unknown_fields_are_ignored() {
    let stream = b": heartbeat\nid: 7\nretry: 500\nunknown: value\ndata: payload\n\n";
    assert_eq!(
        decode(&[stream], 1024).unwrap(),
        vec![event(None, "payload")]
    );

    let stream = b": heartbeat\n: another\n\n";
    assert!(decode(&[stream], 1024).unwrap().is_empty());
}

#[test]
fn malformed_comment_bytes_do_not_interrupt_chunked_data() {
    let stream =
        b"\xEF\xBB\xBFdata: first\r\n: heartbeat \xFF\r\ndata: \xE4\xBD\xA0\xE5\xA5\xBD\r\n\r\n";
    for split in 0..=stream.len() {
        assert_eq!(
            decode(&[&stream[..split], &stream[split..]], 1024),
            Ok(vec![event(None, "first\n你好")]),
            "split {split}"
        );
    }

    let mut decoder = Decoder::new(64);
    assert_eq!(decoder.push(b": heartbeat \xFF\r\n"), Ok(Vec::new()));
    // Data still fails before a line terminator, even after an ignored comment.
    assert_eq!(decoder.push(b"data: \xFF"), Err(SseError::InvalidUtf8));
    assert_eq!(decoder.finish(), Err(SseError::Poisoned));
}

#[test]
fn comment_bytes_still_count_towards_the_line_limit() {
    let mut decoder = Decoder::new(4);
    assert_eq!(decoder.push(b":\xFFab"), Ok(Vec::new()));
    assert_eq!(decoder.push(b"c"), Err(SseError::TooLarge));
    assert_eq!(decoder.finish(), Err(SseError::Poisoned));
}

#[test]
fn multiple_events_in_one_chunk() {
    let events = decode(&[b"data: a\n\ndata: b\n\n"], 1024).unwrap();
    assert_eq!(events, vec![event(None, "a"), event(None, "b")]);
}

#[test]
fn event_name_last_wins_and_resets_between_events() {
    let events = decode(
        &[b"event: first\nevent: second\ndata: a\n\ndata: b\n\n"],
        1024,
    )
    .unwrap();
    assert_eq!(events, vec![event(Some("second"), "a"), event(None, "b")]);

    let events = decode(&[b"event: one\ndata: a\n\nevent: two\ndata: b\n\n"], 1024).unwrap();
    assert_eq!(
        events,
        vec![event(Some("one"), "a"), event(Some("two"), "b")]
    );

    let events = decode(&[b"event:\ndata: a\n\n"], 1024).unwrap();
    assert_eq!(events, vec![event(None, "a")]);

    // An event block without data never dispatches an event.
    assert!(decode(&[b"event: only\n\n"], 1024).unwrap().is_empty());
}

#[test]
fn done_sentinel_is_plain_data() {
    assert_eq!(
        decode(&[b"data: [DONE]\n\n"], 1024).unwrap(),
        vec![event(None, "[DONE]")]
    );
}

#[test]
fn bom_at_start_is_dropped_even_when_split() {
    let stream = b"\xEF\xBB\xBFdata: hello\n\n";
    for split in 0..=stream.len() {
        let events = decode(&[&stream[..split], &stream[split..]], 1024).unwrap();
        assert_eq!(events, vec![event(None, "hello")], "split {split}");
    }
    assert_eq!(decode(&[b"\xEF\xBB\xBF"], 1024).unwrap(), Vec::new());
}

#[test]
fn bom_is_only_stripped_at_stream_start() {
    // Mid-stream BOM bytes are an ordinary character in a field name, so
    // "\u{FEFF}data" is an unknown field and the block has no data.
    let events = decode(&[b"data: a\n\n\xEF\xBB\xBFdata: b\n\n"], 1024).unwrap();
    assert_eq!(events, vec![event(None, "a")]);

    // Inside a value the same bytes are legal UTF-8 content.
    let events = decode(&[b"data: \xEF\xBB\xBFvalue\n\n"], 1024).unwrap();
    let expected = String::from_utf8(b"\xEF\xBB\xBFvalue".to_vec()).unwrap();
    assert_eq!(events, vec![event(None, &expected)]);
}

#[test]
fn too_large_pending_line_fails_immediately() {
    let mut decoder = Decoder::new(4);
    // "unknown" is five bytes; the fifth must fail before the line ends.
    assert_eq!(decoder.push(b"unkn"), Ok(Vec::new()));
    assert_eq!(decoder.push(b"o"), Err(SseError::TooLarge));
    assert_eq!(decoder.push(b"x"), Err(SseError::Poisoned));
    assert_eq!(decoder.finish(), Err(SseError::Poisoned));
}

#[test]
fn too_large_accumulated_data() {
    let mut decoder = Decoder::new(8);
    // Each line fits the line limit (7 bytes), but data grows 2 -> 5 -> 8 -> 11.
    assert!(decoder.push(b"data:aa\n").unwrap().is_empty());
    assert!(decoder.push(b"data:bb\n").unwrap().is_empty());
    assert!(decoder.push(b"data:cc\n").unwrap().is_empty());
    assert_eq!(decoder.push(b"data:dd\n"), Err(SseError::TooLarge));
    assert_eq!(decoder.finish(), Err(SseError::Poisoned));
}

#[test]
fn event_name_is_bounded() {
    let mut decoder = Decoder::new(4);
    // "event:x" is 7 bytes, so the line limit itself is reached first.
    assert_eq!(decoder.push(b"event:x\n"), Err(SseError::TooLarge));
    assert_eq!(decoder.finish(), Err(SseError::Poisoned));
}

#[test]
fn invalid_utf8_in_completed_line() {
    let mut decoder = Decoder::new(64);
    assert_eq!(decoder.push(b"data: \xFF\n\n"), Err(SseError::InvalidUtf8));
    assert_eq!(decoder.push(b"data: ok\n\n"), Err(SseError::Poisoned));
    assert_eq!(decoder.finish(), Err(SseError::Poisoned));
}

#[test]
fn invalid_utf8_is_detected_across_chunks() {
    let mut decoder = Decoder::new(64);
    assert_eq!(decoder.push(b"data: \xE4\xBD"), Ok(Vec::new()));
    assert_eq!(decoder.push(b"\x28\n\n"), Err(SseError::InvalidUtf8));
    assert_eq!(decoder.finish(), Err(SseError::Poisoned));
}

#[test]
fn truncated_tail_is_never_dispatched() {
    let mut decoder = Decoder::new(64);
    assert!(decoder.push(b"data: x").unwrap().is_empty());
    assert_eq!(decoder.finish(), Err(SseError::UnterminatedEvent));
    assert_eq!(decoder.push(b"\n\n"), Err(SseError::Poisoned));
    assert_eq!(decoder.finish(), Err(SseError::Poisoned));

    let mut decoder = Decoder::new(64);
    assert!(decoder.push(b"data: x\n").unwrap().is_empty());
    assert_eq!(decoder.finish(), Err(SseError::UnterminatedEvent));

    let mut decoder = Decoder::new(64);
    assert!(decoder.push(b"event: x\n").unwrap().is_empty());
    assert_eq!(decoder.finish(), Err(SseError::UnterminatedEvent));
}

#[test]
fn complete_comment_only_stream_finishes_cleanly() {
    assert!(decode(&[b": heartbeat\n"], 1024).unwrap().is_empty());
    // A lone CR is itself a line terminator.
    assert!(decode(&[b": heartbeat\r"], 1024).unwrap().is_empty());
    // A comment line without any terminator is still unterminated.
    let mut decoder = Decoder::new(1024);
    assert!(decoder.push(b": heartbeat").unwrap().is_empty());
    assert_eq!(decoder.finish(), Err(SseError::UnterminatedEvent));
}

#[test]
fn completed_crlf_is_not_unterminated() {
    let mut decoder = Decoder::new(64);
    assert!(decoder.push(b"data: x\r\n\r").unwrap().is_empty());
    assert_eq!(decoder.finish().unwrap(), vec![event(None, "x")]);

    let mut decoder = Decoder::new(64);
    assert_eq!(
        decoder.push(b"data: x\r\n\r\n").unwrap(),
        vec![event(None, "x")]
    );
    assert!(decoder.finish().unwrap().is_empty());
}

#[test]
fn finish_success_resets_for_reuse() {
    let mut decoder = Decoder::new(64);
    assert_eq!(
        decoder.push(b"data: a\n\n").unwrap(),
        vec![event(None, "a")]
    );
    assert!(decoder.finish().unwrap().is_empty());
    assert_eq!(
        decoder.push(b"data: b\n\n").unwrap(),
        vec![event(None, "b")]
    );
    assert!(decoder.finish().unwrap().is_empty());
}

#[test]
fn event_is_emitted_only_after_blank_line() {
    let mut decoder = Decoder::new(64);
    assert!(decoder.push(b"data: a\n").unwrap().is_empty());
    assert_eq!(
        decoder.push(b"\ndata: b\n").unwrap(),
        vec![event(None, "a")]
    );
    assert_eq!(decoder.push(b"\n").unwrap(), vec![event(None, "b")]);
    assert!(decoder.finish().unwrap().is_empty());
}

#[test]
#[should_panic(expected = "max_event_bytes")]
fn zero_limit_is_rejected() {
    let _ = Decoder::new(0);
}

#[test]
fn max_line_bytes_is_inclusive() {
    let mut decoder = Decoder::new(6);
    // "data:a" is exactly six bytes and is accepted.
    assert_eq!(decoder.push(b"data:a\n\n").unwrap(), vec![event(None, "a")]);
    assert!(decoder.finish().unwrap().is_empty());
}

#[test]
fn event_value_obeys_the_single_space_rule() {
    let events = decode(&[b"event:  spaced\ndata: x\n\n"], 1024).unwrap();
    // One ASCII space after the colon is removed; the second is retained.
    assert_eq!(events, vec![event(Some(" spaced"), "x")]);
}

fn assert_chunking_invariant(stream: &[u8], max: usize) {
    let expected = decode(&[stream], max);

    let byte_chunks: Vec<&[u8]> = stream.chunks(1).collect();
    assert_eq!(decode(&byte_chunks, max), expected, "byte-by-byte chunking");

    for split in 0..=stream.len() {
        let got = decode(&[&stream[..split], &stream[split..]], max);
        assert_eq!(got, expected, "split at {split}");
    }
}

#[test]
fn chunking_never_changes_the_result() {
    let streams: [&[u8]; 7] = [
        b"\xEF\xBB\xBF: hi\r\nevent: msg\rdata: \xE4\xBD\xA0\r\ndata:  two\r\ndata: [DONE]\r\n\r\n",
        b"data: a\n\ndata: b\r\n\r\nevent: c\rdata: d\r",
        b"data: x\r\n",
        b"data: \xFF\n\n",
        b"\xEF\xBB",
        b": one\r\n: two\r",
        b"data: a\n\ndata:",
    ];
    for stream in streams {
        assert_chunking_invariant(stream, 1024);
    }
}

#[test]
fn chunking_never_changes_a_size_error() {
    let stream = b"data:aa\ndata:bb\ndata:cc\ndata:dd\n\n";
    assert_chunking_invariant(stream, 8);
}
