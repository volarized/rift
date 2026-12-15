//! Byte framing for the LSP base protocol.
//!
//! Every message an engine sends or receives is a header block of
//! `Name: value` lines ended by a blank line, then exactly `Content-Length`
//! bytes of JSON. The codec here turns fed bytes into complete JSON payloads
//! and wraps outgoing payloads in the header, without performing any I/O.

use rift_error::{RiftError, errors};

/// Maximum bytes in one message's header block, terminator included.
pub const HEADER_BYTES_MAX: usize = 4 << 10;

/// Maximum bytes in one message body an engine may announce.
pub const MESSAGE_BYTES_MAX: usize = 64 << 20;

/// Minimum bytes on the wire for a frame, including an empty body.
pub(crate) const FRAME_BYTES_MIN: usize = b"Content-Length:0\r\n\r\n".len();

/// The header naming the body size, compared ASCII case-insensitively.
const CONTENT_LENGTH_HEADER: &str = "content-length";

/// The blank line ending a header block.
const HEADER_TERMINATOR: &[u8] = b"\r\n\r\n";

/// The line ending separating header lines.
const HEADER_LINE_ENDING: &str = "\r\n";

/// The separator between a header name and its value.
const HEADER_SEPARATOR: char = ':';

/// Incremental decoder and encoder for base-protocol frames.
///
/// Feed bytes in arrival order; complete JSON payloads come back in the same
/// order. Buffered bytes stay below `HEADER_BYTES_MAX + MESSAGE_BYTES_MAX`
/// plus one fed chunk, because every complete frame is drained on the feed
/// that completes it and an overlong header or body is refused instead of
/// buffered.
#[derive(Debug)]
pub struct Framing {
    buffer: Vec<u8>,
    message_bytes_max: usize,
}

impl Default for Framing {
    fn default() -> Self {
        Self::with_message_limit(MESSAGE_BYTES_MAX)
    }
}

impl Framing {
    /// Frames a stream whose complete messages must be retained.
    #[must_use]
    pub const fn unbounded() -> Self {
        Self {
            buffer: Vec::new(),
            message_bytes_max: usize::MAX,
        }
    }

    /// Bytes still held for an incomplete frame.
    pub(crate) const fn pending_bytes(&self) -> usize {
        self.buffer.len()
    }

    /// An empty codec awaiting its first bytes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty codec with a smaller limit on announced message bodies.
    #[must_use]
    pub fn with_message_limit(message_bytes_max: usize) -> Self {
        Self {
            buffer: Vec::new(),
            message_bytes_max: message_bytes_max.min(MESSAGE_BYTES_MAX),
        }
    }

    /// Wraps one outgoing JSON payload in its `Content-Length` header.
    ///
    /// Outgoing payloads are Rift-authored requests and responses; their
    /// size is bounded by the document and parameter bounds upstream, so
    /// emission is infallible.
    #[must_use]
    pub fn frame(payload: &[u8]) -> Vec<u8> {
        let header = format!(
            "Content-Length{HEADER_SEPARATOR} {}{HEADER_LINE_ENDING}{HEADER_LINE_ENDING}",
            payload.len()
        );
        let mut framed = Vec::with_capacity(header.len() + payload.len());
        framed.extend_from_slice(header.as_bytes());
        framed.extend_from_slice(payload);
        framed
    }

    /// Buffers `bytes` and returns every message they complete, in order.
    ///
    /// The drain loop runs at most once per completed frame, and a frame is
    /// never shorter than its own header, so iterations are bounded by the
    /// buffered byte count.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the stream breaks the base protocol;
    /// the codec is then unusable and the engine must be ended.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, RiftError> {
        self.buffer.extend_from_slice(bytes);
        let mut messages = Vec::new();
        while let Some(message) = self.next_complete()? {
            messages.push(message);
        }
        Ok(messages)
    }

    /// Extracts the next complete frame from the buffer, if one is there.
    fn next_complete(&mut self) -> Result<Option<Vec<u8>>, RiftError> {
        let Some(terminator) = find(&self.buffer, HEADER_TERMINATOR) else {
            if self.buffer.len() > HEADER_BYTES_MAX {
                return errors::lsp::framing_header_too_long().fail();
            }
            return Ok(None);
        };
        let header_end = terminator + HEADER_TERMINATOR.len();
        if header_end > HEADER_BYTES_MAX {
            return errors::lsp::framing_header_too_long().fail();
        }
        let body_bytes = content_length(&self.buffer[..terminator])?;
        if body_bytes > self.message_bytes_max {
            return errors::lsp::framing_message_too_long()
                .announced_bytes(body_bytes)
                .field("framing.message_bytes_max")
                .limit(self.message_bytes_max)
                .required(body_bytes)
                .fail();
        }
        let Some(message_end) = header_end.checked_add(body_bytes) else {
            return errors::lsp::framing_header_malformed().fail();
        };
        if self.buffer.len() < message_end {
            return Ok(None);
        }
        let message = self.buffer[header_end..message_end].to_vec();
        self.buffer.drain(..message_end);
        Ok(Some(message))
    }
}

/// The announced body size from one header block.
fn content_length(header: &[u8]) -> Result<usize, RiftError> {
    let header =
        std::str::from_utf8(header).map_err(|_| errors::lsp::framing_header_malformed().error())?;
    for line in header.split(HEADER_LINE_ENDING) {
        let Some((name, value)) = line.split_once(HEADER_SEPARATOR) else {
            return errors::lsp::framing_header_malformed().fail();
        };
        if name.trim().eq_ignore_ascii_case(CONTENT_LENGTH_HEADER) {
            let value = value.trim();
            return value.parse().map_err(|_| {
                errors::lsp::framing_content_length_invalid()
                    .value(value)
                    .error()
            });
        }
    }
    errors::lsp::framing_content_length_missing().fail()
}

/// The first position of `needle` in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fed(codec: &mut Framing, bytes: &[u8]) -> Vec<Vec<u8>> {
        codec.feed(bytes).expect("feed must succeed")
    }

    #[test]
    fn custom_body_limit_refuses_the_header_without_waiting_for_the_body() {
        let mut codec = Framing::with_message_limit(2);
        assert_eq!(
            fed(&mut codec, b"Content-Length: 2\r\n\r\n{}"),
            [b"{}".to_vec()]
        );
        let error = codec
            .feed(b"Content-Length: 3\r\n\r\n")
            .expect_err("announced body crosses custom limit");
        assert_eq!(error.slug(), errors::lsp::framing_message_too_long::SLUG);
    }

    #[test]
    fn unbounded_stream_retains_large_messages_and_checks_length_overflow() {
        let payload = vec![b'x'; MESSAGE_BYTES_MAX + 1];
        let mut codec = Framing::unbounded();
        assert_eq!(fed(&mut codec, &Framing::frame(&payload)), [payload]);
        let header = format!("Content-Length: {}\r\n\r\n", usize::MAX);
        assert_eq!(
            codec
                .feed(header.as_bytes())
                .expect_err("invalid representational length")
                .slug(),
            errors::lsp::framing_header_malformed::SLUG
        );
    }

    #[test]
    fn frame_and_feed_round_trip_one_message() {
        let framed = Framing::frame(b"{\"x\":1}");
        assert_eq!(framed, b"Content-Length: 7\r\n\r\n{\"x\":1}");
        let mut codec = Framing::new();
        assert_eq!(fed(&mut codec, &framed), [b"{\"x\":1}".to_vec()]);
    }

    #[test]
    fn feed_assembles_messages_split_across_arbitrary_chunks() {
        let framed = Framing::frame(br#"{"method":"initialized"}"#);
        for split in 1..framed.len() {
            let mut codec = Framing::new();
            assert_eq!(fed(&mut codec, &framed[..split]), Vec::<Vec<u8>>::new());
            assert_eq!(
                fed(&mut codec, &framed[split..]),
                [br#"{"method":"initialized"}"#.to_vec()]
            );
        }
    }

    #[test]
    fn feed_returns_two_messages_from_one_chunk_in_order() {
        let mut chunk = Framing::frame(b"{\"a\":1}");
        chunk.extend_from_slice(&Framing::frame(b"{\"b\":2}"));
        let mut codec = Framing::new();
        assert_eq!(
            fed(&mut codec, &chunk),
            [b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]
        );
    }

    #[test]
    fn header_names_are_case_insensitive_and_extra_headers_are_ignored() {
        let mut codec = Framing::new();
        let framed = b"Content-Type: application/json\r\ncontent-length: 2\r\n\r\n{}";
        assert_eq!(fed(&mut codec, framed), [b"{}".to_vec()]);
    }

    #[test]
    fn garbage_without_a_header_separator_is_refused() {
        let mut codec = Framing::new();
        let error = codec
            .feed(b"not a header\r\n\r\n")
            .expect_err("garbage must be refused");
        assert_eq!(error.slug(), errors::lsp::framing_header_malformed::SLUG);
    }

    #[test]
    fn missing_and_invalid_content_length_are_distinct_refusals() {
        let missing = Framing::new()
            .feed(b"Content-Type: application/json\r\n\r\n")
            .expect_err("missing length must be refused");
        assert_eq!(
            missing.slug(),
            errors::lsp::framing_content_length_missing::SLUG
        );
        let invalid = Framing::new()
            .feed(b"Content-Length: many\r\n\r\n")
            .expect_err("non-decimal length must be refused");
        assert_eq!(
            invalid.slug(),
            errors::lsp::framing_content_length_invalid::SLUG
        );
        assert!(invalid.to_string().contains("Content-Length many"));
    }

    #[test]
    fn header_past_its_bound_is_refused_with_and_without_terminator() {
        let unterminated = Framing::new()
            .feed(&vec![b'a'; HEADER_BYTES_MAX + 1])
            .expect_err("endless header must be refused");
        assert_eq!(
            unterminated.slug(),
            errors::lsp::framing_header_too_long::SLUG
        );
        let mut oversized = format!("Content-Length: 2{}", "\r\nA: b".repeat(900)).into_bytes();
        oversized.extend_from_slice(b"\r\n\r\n{}");
        let terminated = Framing::new()
            .feed(&oversized)
            .expect_err("oversized header must be refused");
        assert_eq!(
            terminated.slug(),
            errors::lsp::framing_header_too_long::SLUG
        );
    }

    #[test]
    fn announced_body_past_its_bound_is_refused_with_limit_evidence() {
        let announced = MESSAGE_BYTES_MAX + 1;
        let error = Framing::new()
            .feed(format!("Content-Length: {announced}\r\n\r\n").as_bytes())
            .expect_err("oversized body must be refused");
        assert_eq!(error.slug(), errors::lsp::framing_message_too_long::SLUG);
        let evidence = error
            .context()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(evidence.get("limit").map(String::as_str), Some("67108864"));
        assert_eq!(
            evidence.get("required").map(String::as_str),
            Some("67108865")
        );
    }

    #[test]
    fn non_utf8_header_bytes_are_refused_as_malformed() {
        let error = Framing::new()
            .feed(b"Content-Length\xff: 2\r\n\r\n{}")
            .expect_err("non-ASCII header must be refused");
        assert_eq!(error.slug(), errors::lsp::framing_header_malformed::SLUG);
    }

    #[test]
    fn framing_errors_keep_their_identity_and_context() {
        let malformed = errors::lsp::framing_header_malformed().error();
        assert_eq!(
            malformed.slug(),
            errors::lsp::framing_header_malformed::SLUG
        );
        let missing = errors::lsp::framing_content_length_missing().error();
        assert_eq!(
            missing.slug(),
            errors::lsp::framing_content_length_missing::SLUG
        );
        let invalid = errors::lsp::framing_content_length_invalid()
            .value("many")
            .error();
        assert!(
            invalid
                .context()
                .any(|(key, value)| key == "value" && value == "many")
        );
        let announced = errors::lsp::framing_message_too_long()
            .announced_bytes(7_u64)
            .field("framing.message_bytes_max")
            .limit(MESSAGE_BYTES_MAX)
            .required(7_u64)
            .error();
        assert!(announced.to_string().contains("body of 7 bytes"));
        let overlong = errors::lsp::framing_header_too_long().error();
        assert_eq!(overlong.slug(), errors::lsp::framing_header_too_long::SLUG);
    }

    #[test]
    fn body_at_exactly_the_bound_is_accepted() {
        let payload = vec![b'x'; MESSAGE_BYTES_MAX];
        let mut codec = Framing::new();
        let messages = fed(&mut codec, &Framing::frame(&payload));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].len(), MESSAGE_BYTES_MAX);
    }
}
