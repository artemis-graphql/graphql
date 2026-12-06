//! Incremental delivery over HTTP: the `multipart/mixed` response body a
//! [`crate::GraphQL`] request negotiated with `Accept: multipart/mixed` is
//! answered with, and its lifecycle ([`PartStage`], [`PartEvent`],
//! [`part_transition`]).
//!
//! The format is the GraphQL-over-HTTP incremental delivery RFC's
//! (`rfcs/IncrementalDelivery.md` in `graphql/graphql-over-http`, as
//! implemented by graphql-helix / GraphQL Yoga and read by Apollo Client's
//! and Relay's multipart parsers; first written from memory of those, then
//! checked against the RFC text quoted below): `Content-Type: multipart/mixed; boundary="-"`; every
//! payload is a part preceded by the delimiter `\r\n---` and carrying
//! `Content-Type: application/json; charset=utf-8`; the body ends with the
//! close delimiter `\r\n-----\r\n`:
//!
//! ```text
//! \r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n{"data":…,"hasNext":true}
//! \r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n{"incremental":…,"hasNext":false}
//! \r\n-----\r\n
//! ```
//!
//! Each payload's JSON is one line (the serializer escapes every control
//! character), so the delimiter can never occur inside a part.
//!
//! Checked against the RFC text (fetched 2026-12-05,
//! `https://raw.githubusercontent.com/graphql/graphql-over-http/main/rfcs/IncrementalDelivery.md`):
//! "Before each part of the multi-part response, a boundary (`CRLF`, `---`,
//! `CRLF`) is sent", "Each part of the multipart response must contain a
//! `Content-Type` header", "After all headers for each part, an additional
//! `CRLF` is sent, followed by the payload", and "After the final payload,
//! the terminating boundary of `CRLF` followed by `-----` followed by
//! `CRLF` is sent". The RFC defines no keep-alive part and no `Accept`
//! parameter (`deferSpec=20220824` is Apollo Client's).
//!
//! A `Shutdown` given to the service (feature `sse`) closes an open
//! multipart response like its stream ending would (the close delimiter),
//! dropping its pending work, so that a graceful shutdown waiting for
//! in-flight responses finishes (`spec/MultipartBody.tla`, `ShutdownEnds`).
//!
//! The payloads are [`artemis_server::Server::execute_incremental`]'s, in
//! the format of [`artemis_core::incremental`]. A query without an active
//! directive is one part. Dropping the body (the client went away) drops
//! the response stream, which cancels all pending deferred and streamed
//! work at once.

use std::convert::Infallible;
#[cfg(feature = "sse")]
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::task::{Context, Poll};

use artemis_core::GraphQLError;
use artemis_server::stream::Stream;
use artemis_server::{Response as GraphQLResponseBody, ResponseStream};
use axum::body::Body;
use axum::response::Response;
use bytes::{Bytes, BytesMut};
use http::header::CONTENT_TYPE;
use http::{HeaderValue, StatusCode};
use http_body::Frame;

/// `Content-Type` of a multipart response.
pub(crate) const MULTIPART_CONTENT_TYPE: &str = "multipart/mixed; boundary=\"-\"";

/// What precedes each part's JSON: the delimiter and the part's headers.
const PART_HEAD: &[u8] = b"\r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n";

/// The close delimiter.
const CLOSE: &[u8] = b"\r\n-----\r\n";

/// Where a multipart response body is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartStage {
    /// Writing one part per payload.
    Streaming,
    /// The close delimiter was written; the body ends. Terminal.
    Done,
    /// The client went away (the body was dropped) before the end: the
    /// response stream, and all pending work, is dropped. Terminal.
    Aborted,
}

/// What the body observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartEvent {
    /// The response stream yielded a payload.
    Payload,
    /// The response stream ended (or panicked, after a last part carrying
    /// the error).
    Ended,
    /// The body was dropped.
    Dropped,
    /// The server's `Shutdown` was triggered (feature `sse`).
    #[cfg_attr(not(feature = "sse"), allow(dead_code))]
    Shutdown,
}

/// What the body writes on a transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartWrite {
    Nothing,
    /// A part with the payload.
    Part,
    /// The close delimiter.
    Close,
}

/// The multipart body's transition table; `None` for pairs that cannot
/// happen.
pub(crate) const fn part_transition(
    stage: PartStage,
    event: PartEvent,
) -> Option<(PartStage, PartWrite)> {
    use PartEvent as E;
    use PartStage as S;
    Some(match (stage, event) {
        (S::Streaming, E::Payload) => (S::Streaming, PartWrite::Part),
        (S::Streaming, E::Ended | E::Shutdown) => (S::Done, PartWrite::Close),
        (S::Streaming, E::Dropped) => (S::Aborted, PartWrite::Nothing),
        (S::Done, E::Dropped) => (S::Done, PartWrite::Nothing),
        _ => return None,
    })
}

/// Minimum slab size reserved when a consumer retains previous parts in flight
/// (e.g. HTTP/2 pipelining or `BodyExt::collect`), amortizing allocations past
/// the first two parts without growing 1-2 part responses or streaming bodies
/// that reclaim their single buffer.
const PART_SLAB_MIN: usize = 4096;

/// One part: the delimiter, its headers and the payload's JSON.
fn part_into(
    buf: &mut BytesMut,
    frame_hint: &mut u32,
    parts_emitted: &mut u8,
    response: &GraphQLResponseBody,
) -> Bytes {
    let needed = if *frame_hint == 0 {
        PART_HEAD.len() + response.json_size_hint()
    } else {
        *frame_hint as usize
    };
    if buf.capacity() < needed && !buf.try_reclaim(needed) {
        let reserve = if *parts_emitted >= 2 {
            needed.max(PART_SLAB_MIN)
        } else {
            needed
        };
        buf.reserve(reserve);
    }
    buf.extend_from_slice(PART_HEAD);
    response.write_json_bytes(|chunk| buf.extend_from_slice(chunk));
    let frame = buf.split().freeze();
    *frame_hint = (*frame_hint).max(u32::try_from(frame.len()).unwrap_or(u32::MAX));
    *parts_emitted = parts_emitted.saturating_add(1);
    frame
}

struct MultipartBody {
    stage: PartStage,
    parts_emitted: u8,
    frame_hint: u32,
    stream: Option<ResponseStream>,
    #[cfg(feature = "sse")]
    shutdown: Option<Box<crate::shutdown::ShutdownWait>>,
    buf: BytesMut,
}

impl MultipartBody {
    fn on(&mut self, event: PartEvent, response: Option<&GraphQLResponseBody>) -> Option<Bytes> {
        let Some((stage, write)) = part_transition(self.stage, event) else {
            unreachable!("no multipart transition from {:?} on {event:?}", self.stage)
        };
        self.stage = stage;
        match write {
            PartWrite::Nothing => None,
            PartWrite::Part => response.map(|r| {
                part_into(
                    &mut self.buf,
                    &mut self.frame_hint,
                    &mut self.parts_emitted,
                    r,
                )
            }),
            PartWrite::Close => {
                self.stream = None;
                #[cfg(feature = "sse")]
                {
                    self.shutdown = None;
                }
                self.buf = BytesMut::new();
                Some(Bytes::from_static(CLOSE))
            }
        }
    }

    /// Poll the response stream, turning a panic into a last payload
    /// carrying an error (the stream is finished after a panic).
    fn poll_payload(&mut self, cx: &mut Context<'_>) -> Poll<Option<GraphQLResponseBody>> {
        let Some(stream) = self.stream.as_mut() else {
            return Poll::Ready(None);
        };
        if let Ok(poll) =
            std::panic::catch_unwind(AssertUnwindSafe(|| Pin::new(&mut *stream).poll_next(cx)))
        {
            return poll;
        }
        self.stream = None;
        Poll::Ready(Some(GraphQLResponseBody::from_errors(vec![
            GraphQLError::new("Internal server error"),
        ])))
    }
}

impl http_body::Body for MultipartBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let this = &mut *self;
        if this.stage != PartStage::Streaming {
            return Poll::Ready(None);
        }
        // The shutdown signal first, as the event stream does: a response
        // whose work never finishes still ends.
        #[cfg(feature = "sse")]
        if this
            .shutdown
            .as_mut()
            .is_some_and(|shutdown| Pin::new(&mut **shutdown).poll(cx).is_ready())
        {
            let data = this.on(PartEvent::Shutdown, None);
            return Poll::Ready(data.map(|bytes| Ok(Frame::data(bytes))));
        }
        let data = match this.poll_payload(cx) {
            Poll::Ready(Some(payload)) => this.on(PartEvent::Payload, Some(&payload)),
            Poll::Ready(None) => this.on(PartEvent::Ended, None),
            Poll::Pending => return Poll::Pending,
        };
        Poll::Ready(data.map(|bytes| Ok(Frame::data(bytes))))
    }

    fn is_end_stream(&self) -> bool {
        self.stage != PartStage::Streaming
    }
}

impl Drop for MultipartBody {
    fn drop(&mut self) {
        if let Some((stage, _)) = part_transition(self.stage, PartEvent::Dropped) {
            self.stage = stage;
        }
    }
}

/// The `200 multipart/mixed` response for `stream`, closed early by
/// `shutdown`.
pub(crate) fn response(
    stream: ResponseStream,
    #[cfg(feature = "sse")] shutdown: Option<&crate::Shutdown>,
) -> Response {
    let body = MultipartBody {
        stage: PartStage::Streaming,
        parts_emitted: 0,
        frame_hint: 0,
        stream: Some(stream),
        #[cfg(feature = "sse")]
        shutdown: shutdown.map(|s| Box::new(s.wait())),
        buf: BytesMut::new(),
    };
    let mut response = Response::new(Body::new(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(MULTIPART_CONTENT_TYPE),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The multipart body's table, every pair: `part_transition` in
    /// `spec/MultipartBody.tla` (with `Fixes = TRUE`).
    #[test]
    fn transition_table_is_pinned() {
        use PartEvent as E;
        use PartStage as S;
        let rows = [
            (S::Streaming, E::Payload, S::Streaming, PartWrite::Part),
            (S::Streaming, E::Ended, S::Done, PartWrite::Close),
            (S::Streaming, E::Shutdown, S::Done, PartWrite::Close),
            (S::Streaming, E::Dropped, S::Aborted, PartWrite::Nothing),
            (S::Done, E::Dropped, S::Done, PartWrite::Nothing),
        ];
        for stage in [S::Streaming, S::Done, S::Aborted] {
            for event in [E::Payload, E::Ended, E::Dropped, E::Shutdown] {
                let expected = rows
                    .iter()
                    .find(|(s, e, _, _)| *s == stage && *e == event)
                    .map(|(_, _, to, w)| (*to, *w));
                assert_eq!(
                    part_transition(stage, event),
                    expected,
                    "{stage:?} {event:?}"
                );
            }
        }
    }

    #[test]
    fn framing() {
        let response = GraphQLResponseBody::from_errors(vec![GraphQLError::new("a\r\nb")]);
        let mut buf = BytesMut::new();
        let mut hint = 0;
        let mut emitted = 0;
        assert_eq!(
            part_into(&mut buf, &mut hint, &mut emitted, &response),
            "\r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n{\"errors\":[{\"message\":\"a\\r\\nb\"}]}"
        );
        assert_eq!(CLOSE, b"\r\n-----\r\n");
    }

    /// The buffer rows of `spec/MultipartBody.tla` (`WritePart`): a part
    /// rewinds the slab when no frame of it is kept (`reclaim`), takes a
    /// new one when a frame is kept (`new`: at least 4 KiB once two parts
    /// were sent), and a kept frame never changes (`FramesIntact`).
    #[test]
    fn part_buffer_rows() {
        let part =
            |n: usize| GraphQLResponseBody::from_errors(vec![GraphQLError::new("x".repeat(n))]);
        let mut buf = BytesMut::new();
        let mut hint = 0;
        let mut emitted = 0;

        // new: the first part, exactly its size.
        let first = part_into(&mut buf, &mut hint, &mut emitted, &part(10));
        let slab = first.as_ptr();
        let first_copy = first.to_vec();
        assert!(first.len() + buf.capacity() < PART_SLAB_MIN);
        // reclaim: the frame was let go, the next part starts the slab again.
        drop(first);
        let second = part_into(&mut buf, &mut hint, &mut emitted, &part(10));
        assert_eq!(second.as_ptr(), slab);
        assert_eq!(second.to_vec(), first_copy);
        // new: the frame is kept; a slab (two parts were sent).
        let third = part_into(&mut buf, &mut hint, &mut emitted, &part(10));
        assert_ne!(third.as_ptr(), second.as_ptr());
        assert!(third.len() + buf.capacity() >= PART_SLAB_MIN);
        // stay: the next parts go into the slab's spare capacity while the
        // frames before them are kept.
        let fourth = part_into(&mut buf, &mut hint, &mut emitted, &part(10));
        assert_eq!(fourth.as_ptr(), third.as_ptr().wrapping_add(third.len()));
        // A part longer than the hint and than the slab: written whole.
        let big = part_into(&mut buf, &mut hint, &mut emitted, &part(9000));
        assert!(big.ends_with(format!("{}\"}}]}}", "x".repeat(9000)).as_bytes()));
        // Every kept frame still holds its part.
        for frame in [&second, &third, &fourth] {
            assert_eq!(frame.to_vec(), first_copy);
        }
    }
}
