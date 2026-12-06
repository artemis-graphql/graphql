//! PR #47 gave `SseDecoder` read and scan cursors (it used to drain the
//! buffer on every event), parsed blocks borrowed, made
//! `HttpResponse::sse_events` / `sse_responses` scan the body in place
//! (interleaving decoding with the GraphQL-over-SSE checks) and replaced
//! the multipart part header check. This suite compares all of it with
//! PR #46's code ([`reference`], a test-only copy):
//!
//! - the decoder fed a body in chunks split at every byte offset, and in
//!   random multi-way splits, against PR #46's decoder fed the same chunks
//!   and against the unsplit body: the same items, errors and end check;
//! - `sse_events` and `sse_responses` on the whole body, and (feature
//!   `ws`, which brings a `Stream` to build a chunked body) `SseStream`'s
//!   `next_response`, `next_event` and `rest` on chunked bodies: the same
//!   results and the same panic messages;
//! - `parse_multipart`: the same parts or error;
//!
//! on hand-built bodies (comments, CRLF / LF / CR, multi-line `data:`,
//! fields without a space, an `event:` without data, a BOM, multi-byte
//! characters, invalid UTF-8, a cut-off last event, no `complete`, events
//! after `complete`), bodies written by a real `artemis-axum` server, and
//! seeded random bodies with byte-level mutations.

use super::*;
use crate::test_support::{Rng, outcome, quietly, settings, shrink};

/// PR #46's event-stream readers (`origin/stack/36-test-implicit-states`,
/// `src/http.rs`), with PR #46's `response_from_json`.
mod reference {
    use super::super::{SseEvent, SseInput, SseItem, SseState, sse_transition};
    use crate::decode::equivalence::reference::response_from_json;
    use crate::response::TestResponse;

    #[derive(Debug, Default)]
    pub(super) struct SseDecoder {
        buf: Vec<u8>,
    }

    impl SseDecoder {
        pub(super) fn push(&mut self, bytes: &[u8]) {
            self.buf.extend_from_slice(bytes);
        }

        pub(super) fn next_item(&mut self) -> Result<Option<SseItem>, String> {
            let Some(end) = self.buf.windows(2).position(|w| w == b"\n\n") else {
                return Ok(None);
            };
            let raw: Vec<u8> = self.buf.drain(..end + 2).collect();
            let raw = String::from_utf8(raw).map_err(|e| format!("an event is not UTF-8 ({e})"))?;
            Ok(Some(parse_block(&raw)))
        }

        pub(super) fn finish(&self) -> Result<(), String> {
            if self.buf.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "the body ends inside an event ({:?} left)",
                    String::from_utf8_lossy(&self.buf)
                ))
            }
        }
    }

    fn parse_block(raw: &str) -> SseItem {
        let mut event = None;
        let mut data: Option<String> = None;
        for line in raw.lines() {
            if line.starts_with(':') || line.is_empty() {
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => event = Some(value.to_owned()),
                "data" => match &mut data {
                    Some(d) => {
                        d.push('\n');
                        d.push_str(value);
                    }
                    None => data = Some(value.to_owned()),
                },
                _ => {}
            }
        }
        if event.is_none() && data.is_none() {
            return SseItem::Comment;
        }
        SseItem::Event(SseEvent {
            event,
            data: data.unwrap_or_default(),
        })
    }

    pub(super) fn of(item: &SseItem) -> SseInput {
        match item {
            SseItem::Comment => SseInput::Comment,
            SseItem::Event(e) => match e.event.as_deref() {
                Some("next") => SseInput::Next,
                Some("complete") => SseInput::Complete,
                _ => SseInput::Other,
            },
        }
    }

    pub(super) fn graphql(e: &SseEvent) -> TestResponse {
        match response_from_json(&e.data) {
            Ok(r) => TestResponse::new(r),
            Err(err) => panic!("event data is not a GraphQL response ({err}): {e:?}"),
        }
    }

    fn sse_items(body: &[u8]) -> Result<Vec<SseItem>, String> {
        let mut decoder = SseDecoder::default();
        decoder.push(body);
        let mut items = Vec::new();
        while let Some(item) = decoder.next_item()? {
            items.push(item);
        }
        decoder.finish()?;
        Ok(items)
    }

    /// `HttpResponse::sse_events`; `show` is the response's `Debug`.
    pub(super) fn sse_events(body: &[u8], show: &str) -> Vec<SseEvent> {
        match sse_items(body) {
            Ok(items) => items
                .into_iter()
                .filter_map(|i| match i {
                    SseItem::Event(e) => Some(e),
                    SseItem::Comment => None,
                })
                .collect(),
            Err(e) => panic!("{e}: {show}"),
        }
    }

    /// `HttpResponse::sse_responses`.
    pub(super) fn sse_responses(body: &[u8], show: &str) -> Vec<TestResponse> {
        let items = match sse_items(body) {
            Ok(items) => items,
            Err(e) => panic!("{e}: {show}"),
        };
        let mut state = SseState::Open;
        let mut out = Vec::new();
        for (i, item) in items
            .iter()
            .chain(std::iter::once(&SseItem::Comment))
            .enumerate()
        {
            let input = if i == items.len() {
                SseInput::End
            } else {
                of(item)
            };
            state = match sse_transition(state, input) {
                Ok(next) => next,
                Err(e) => panic!("{e} (item {i}): {show}"),
            };
            if let SseItem::Event(e) = item
                && input == SseInput::Next
            {
                out.push(graphql(e));
            }
        }
        out
    }

    /// `SseStream` over a body arriving in `chunks`.
    #[cfg(feature = "ws")]
    pub(super) struct SseStream {
        status: http::StatusCode,
        chunks: std::collections::VecDeque<Vec<u8>>,
        decoder: SseDecoder,
        state: SseState,
    }

    #[cfg(feature = "ws")]
    impl SseStream {
        pub(super) fn new(chunks: &[Vec<u8>]) -> Self {
            Self {
                status: http::StatusCode::OK,
                chunks: chunks.iter().cloned().collect(),
                decoder: SseDecoder::default(),
                state: SseState::Open,
            }
        }

        fn next_item(&mut self) -> Option<SseItem> {
            loop {
                match self.decoder.next_item() {
                    Ok(Some(item)) => return Some(item),
                    Ok(None) => {}
                    Err(e) => panic!("{e} ({} event stream)", self.status),
                }
                let Some(frame) = self.chunks.pop_front() else {
                    if let Err(e) = self.decoder.finish() {
                        panic!("{e} ({} event stream)", self.status);
                    }
                    return None;
                };
                self.decoder.push(&frame);
            }
        }

        pub(super) fn next_event(&mut self) -> Option<SseEvent> {
            loop {
                match self.next_item()? {
                    SseItem::Event(e) => return Some(e),
                    SseItem::Comment => {}
                }
            }
        }

        pub(super) fn next_response(&mut self) -> Option<TestResponse> {
            loop {
                let item = self.next_item();
                let input = item.as_ref().map_or(SseInput::End, of);
                self.state = match sse_transition(self.state, input) {
                    Ok(state) => state,
                    Err(e) => panic!("{e}: {} event stream, got {item:?}", self.status),
                };
                match (input, item) {
                    (SseInput::Next, Some(SseItem::Event(e))) => return Some(graphql(&e)),
                    (SseInput::Complete | SseInput::End, _) => return None,
                    _ => {}
                }
            }
        }
    }

    pub(super) fn parse_multipart(
        content_type: &str,
        body: &str,
    ) -> Result<Vec<artemis_server::Response>, String> {
        let (mime, params) = content_type.split_once(';').unwrap_or((content_type, ""));
        if mime.trim() != "multipart/mixed" {
            return Err(format!(
                "content type {content_type:?} is not multipart/mixed"
            ));
        }
        let boundary = params
            .split(';')
            .filter_map(|p| p.trim().strip_prefix("boundary="))
            .map(|b| b.trim_matches('"'))
            .next()
            .ok_or("no boundary parameter")?;
        let delimiter = format!("\r\n--{boundary}");
        let mut chunks = body.split(delimiter.as_str());
        let preamble = chunks.next().unwrap_or("");
        if !preamble.is_empty() {
            return Err(format!("unexpected preamble {preamble:?}"));
        }
        let mut parts = Vec::new();
        let mut closed = false;
        for chunk in chunks {
            if closed {
                return Err("a part follows the close delimiter".to_owned());
            }
            if let Some(rest) = chunk.strip_prefix("--") {
                if rest != "\r\n" && !rest.is_empty() {
                    return Err(format!("unexpected epilogue {rest:?}"));
                }
                closed = true;
                continue;
            }
            let chunk = chunk
                .strip_prefix("\r\n")
                .ok_or_else(|| format!("a delimiter is not followed by CRLF: {chunk:?}"))?;
            let (headers, payload) = chunk
                .split_once("\r\n\r\n")
                .ok_or_else(|| format!("a part has no blank line after its headers: {chunk:?}"))?;
            if !headers.lines().any(|h| {
                h.to_ascii_lowercase()
                    .starts_with("content-type: application/json")
            }) {
                return Err(format!("a part is not application/json: {headers:?}"));
            }
            parts.push(response_from_json(payload)?);
        }
        if !closed {
            return Err("the body has no close delimiter".to_owned());
        }
        Ok(parts)
    }
}

fn response(body: &[u8]) -> HttpResponse {
    HttpResponse {
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        body: Bytes::copy_from_slice(body),
    }
}

fn json(responses: &[TestResponse]) -> Vec<String> {
    responses
        .iter()
        .map(|r| r.response().to_json_string())
        .collect()
}

/// Everything the decoder reports, fed `chunks` one after the other.
fn decoder_trace(chunks: &[&[u8]]) -> Vec<Result<Option<SseItem>, String>> {
    let mut d = SseDecoder::default();
    let mut out = Vec::new();
    for c in chunks {
        d.push(c);
        loop {
            let item = d.next_item();
            let stop = !matches!(item, Ok(Some(_)));
            out.push(item);
            if stop {
                break;
            }
        }
    }
    out.push(d.finish().map(|()| None));
    out
}

fn reference_trace(chunks: &[&[u8]]) -> Vec<Result<Option<SseItem>, String>> {
    let mut d = reference::SseDecoder::default();
    let mut out = Vec::new();
    for c in chunks {
        d.push(c);
        loop {
            let item = d.next_item();
            let stop = !matches!(item, Ok(Some(_)));
            out.push(item);
            if stop {
                break;
            }
        }
    }
    out.push(d.finish().map(|()| None));
    out
}

/// The items up to the first error (when they arrive depends on the
/// chunks; every reader stops at the first error).
fn items(trace: Vec<Result<Option<SseItem>, String>>) -> Vec<Result<SseItem, String>> {
    let mut out = Vec::new();
    for r in trace {
        match r {
            Ok(Some(i)) => out.push(Ok(i)),
            Ok(None) => {}
            Err(e) => {
                out.push(Err(e));
                break;
            }
        }
    }
    out
}

/// The first difference for `body` split at `cuts`.
fn split_difference(body: &[u8], cuts: &[usize]) -> Option<String> {
    let mut chunks: Vec<&[u8]> = Vec::new();
    let mut at = 0;
    for &c in cuts {
        chunks.push(&body[at..c]);
        at = c;
    }
    chunks.push(&body[at..]);
    let new = decoder_trace(&chunks);
    let old = reference_trace(&chunks);
    if new != old {
        return Some(format!("split {cuts:?}: decoder {new:?}\n  PR #46 {old:?}"));
    }
    let whole = items(decoder_trace(&[body]));
    // The decoder stops at its first error; compare up to there.
    let split = items(new);
    if split != whole {
        return Some(format!("split {cuts:?}: {split:?}\n  unsplit: {whole:?}"));
    }
    None
}

/// The first difference between the whole-body readers and PR #46's.
fn whole_body_difference(body: &[u8]) -> Option<String> {
    let r = response(body);
    let show = format!("{r:?}");
    let new = outcome(|| r.sse_events());
    let old = outcome(|| reference::sse_events(body, &show));
    if new != old {
        return Some(format!("sse_events: {new:?}\n  PR #46: {old:?}"));
    }
    let new = outcome(|| json(&r.sse_responses()));
    let old = outcome(|| json(&reference::sse_responses(body, &show)));
    if new != old {
        return Some(format!("sse_responses: {new:?}\n  PR #46: {old:?}"));
    }
    None
}

fn check_body(body: &[u8], what: &str) {
    if let Some(d) = whole_body_difference(body) {
        let small = shrink(body, |b| whole_body_difference(b).is_some());
        panic!(
            "{what}: {d}\n  body: {:?}\n  shrunk: {:?}",
            String::from_utf8_lossy(body),
            String::from_utf8_lossy(&small)
        );
    }
    for cut in 0..=body.len() {
        if let Some(d) = split_difference(body, &[cut]) {
            panic!("{what}: {d}\n  body: {:?}", String::from_utf8_lossy(body));
        }
    }
    let ones: Vec<usize> = (1..body.len()).collect();
    if let Some(d) = split_difference(body, &ones) {
        panic!("{what}: {d}\n  body: {:?}", String::from_utf8_lossy(body));
    }
}

const NEXT_A: &str = "event: next\ndata: {\"data\":{\"a\":1}}\n\n";
const COMPLETE: &str = "event: complete\ndata:\n\n";

/// Hand-built bodies, each a reason to doubt a decoder.
fn corpus() -> Vec<Vec<u8>> {
    let mut bodies: Vec<String> = vec![
        String::new(),
        ":\n\n".to_owned(),
        format!(":\n\n{NEXT_A}{COMPLETE}"),
        format!("{NEXT_A}:\n\n:keep-alive\n\n{NEXT_A}{COMPLETE}"),
        format!("{NEXT_A}{COMPLETE}"),
        // CRLF, CR and mixed line endings (blocks end only at "\n\n").
        format!("{NEXT_A}{COMPLETE}").replace('\n', "\r\n"),
        format!("{NEXT_A}{COMPLETE}").replace('\n', "\r"),
        "event: next\r\ndata: {\"data\":{}}\r\n\n\nevent: complete\n\n".to_owned(),
        "event: next\ndata: {\"data\":{}}\r\n\r\nevent: complete\n\n".to_owned(),
        // Multi-line data, fields without a space, an event without data.
        "event: next\ndata: {\"data\":\ndata: {\"a\":1}}\n\nevent: complete\n\n".to_owned(),
        "event:next\ndata:{\"data\":{\"a\":2}}\n\nevent:complete\n\n".to_owned(),
        "event:  next\ndata:  {\"data\":{}}\n\nevent: complete\n\n".to_owned(),
        "event: next\n\nevent: complete\n\n".to_owned(),
        "data: {\"data\":{}}\n\nevent: complete\n\n".to_owned(),
        "event\ndata\n\nevent: complete\n\n".to_owned(),
        "id: 1\nretry: 10\nfoo: bar\n\nevent: complete\n\n".to_owned(),
        "event: next\nevent: complete\ndata: x\n\n".to_owned(),
        // A BOM, multi-byte characters (split anywhere below).
        format!("\u{feff}{NEXT_A}{COMPLETE}"),
        format!("\u{feff}:\n\n{COMPLETE}"),
        "event: next\ndata: {\"data\":{\"a\":\"é😀\"}}\n\nevent: complete\n\n".to_owned(),
        // Cut off, no complete, events after complete, another event.
        format!("{NEXT_A}event: next\ndata: {{\"da"),
        format!("{NEXT_A}event: complete\ndata:\n"),
        NEXT_A.to_owned(),
        format!("{NEXT_A}:\n\n"),
        format!("{COMPLETE}{NEXT_A}"),
        format!("{COMPLETE}:\n\n"),
        format!("{COMPLETE}{COMPLETE}"),
        format!("{NEXT_A}event: error\ndata: {{}}\n\n{COMPLETE}"),
        // Data that is not a GraphQL response, then a later problem.
        format!("event: next\ndata: nope\n\n{COMPLETE}"),
        format!("event: next\ndata: {{\"x\":1}}\n\n{COMPLETE}"),
        "event: next\ndata: nope\n\nevent: next\ndata: {\"da".to_string(),
        format!("{COMPLETE}{NEXT_A}event: ne"),
        format!("{COMPLETE}event: next\ndata: nope\n\n"),
        format!("event: other\n\n{COMPLETE}event: ne"),
        format!("{NEXT_A}event: other\n\n:\n"),
    ];
    bodies.push(format!("{NEXT_A}{COMPLETE}").repeat(3));
    let mut bytes: Vec<Vec<u8>> = bodies.into_iter().map(String::into_bytes).collect();
    // Invalid UTF-8, alone and after problems the readers see first.
    for tail in [
        &b"event: next\ndata: \xff\n\n"[..],
        b"\xc3\n\n",
        b"\xed\xa0\x80\n\n",
    ] {
        let mut b = NEXT_A.as_bytes().to_vec();
        b.extend_from_slice(tail);
        b.extend_from_slice(COMPLETE.as_bytes());
        bytes.push(b.clone());
        let mut c = COMPLETE.as_bytes().to_vec();
        c.extend_from_slice(NEXT_A.as_bytes());
        c.extend_from_slice(tail);
        bytes.push(c);
        let mut d = b"event: next\ndata: nope\n\n".to_vec();
        d.extend_from_slice(tail);
        bytes.push(d);
    }
    bytes
}

#[test]
fn hand_built_bodies_read_as_pr46_read_them_split_anywhere() {
    quietly(|| {
        for (i, body) in corpus().iter().enumerate() {
            check_body(body, &format!("corpus body {i}"));
        }
    });
}

/// PR #46's four planted bodies (`spec/SseReaderPlant*.cfg`) are refused,
/// with the same message, by every reader.
#[test]
fn pr46_planted_bodies_are_refused_with_the_same_message() {
    let plants = [
        ("noComplete", format!(":\n\n{NEXT_A}{NEXT_A}")),
        (
            "eventAfterComplete",
            format!(":\n\n{NEXT_A}{COMPLETE}{NEXT_A}"),
        ),
        (
            "commentAfterComplete",
            format!(":\n\n{NEXT_A}{COMPLETE}:\n\n"),
        ),
        (
            "otherEvent",
            format!(":\n\n{NEXT_A}event: error\ndata: {{}}\n\n{COMPLETE}"),
        ),
    ];
    quietly(|| {
        for (name, body) in plants {
            let r = response(body.as_bytes());
            let new = outcome(|| r.sse_responses().len());
            assert!(new.is_err(), "{name} accepted");
            assert_eq!(
                new,
                outcome(|| reference::sse_responses(body.as_bytes(), &format!("{r:?}")).len()),
                "{name}"
            );
            check_body(body.as_bytes(), name);
        }
    });
}

/// A body ending in an incomplete event, after an event the GraphQL-over-SSE
/// reader refuses: PR #46 decoded the whole body first, so the cut is
/// reported; PR #47 interleaved the two and reported the refused event.
#[test]
fn sse_responses_reports_a_cut_body_before_a_refused_event() {
    quietly(|| {
        for body in [
            format!("{COMPLETE}{NEXT_A}event: ne"),
            "event: next\ndata: nope\n\nevent: next\ndata: {\"da".to_string(),
        ] {
            let r = response(body.as_bytes());
            let message = outcome(|| r.sse_responses().len()).unwrap_err();
            assert!(
                message.starts_with("the body ends inside an event"),
                "{message}"
            );
        }
        let mut body = format!("{COMPLETE}{NEXT_A}").into_bytes();
        body.extend_from_slice(b"event: next\ndata: \xff\n\n");
        let r = response(&body);
        let message = outcome(|| r.sse_responses().len()).unwrap_err();
        assert!(message.starts_with("an event is not UTF-8"), "{message}");
    });
}

/// Random bodies: blocks from a pool (events, comments, odd fields) with
/// random line endings, then byte-level mutations.
fn gen_body(rng: &mut Rng) -> Vec<u8> {
    let blocks = [
        ":\n\n",
        ": keep-alive\n\n",
        NEXT_A,
        "event: next\ndata: {\"data\":{\"b\":\"é\"},\"hasNext\":true}\n\n",
        "event: next\ndata: {\"errors\":[{\"message\":\"m\"}]}\n\n",
        "event: next\ndata: {\"data\":\ndata: 1}\n\n",
        "event:next\ndata:{\"data\":null}\n\n",
        "event: next\ndata: nope\n\n",
        "event: next\n\n",
        COMPLETE,
        "event: complete\n\n",
        "event: error\ndata: {}\n\n",
        "data: {}\n\n",
        "id: 7\n\n",
        "\n",
        "\u{feff}",
    ];
    let mut body = Vec::new();
    for _ in 0..rng.below(7) {
        let mut b = (*rng.pick(&blocks)).to_owned();
        if rng.chance(8) {
            b = b.replace('\n', rng.pick::<&str>(&["\r\n", "\r", "\n\r"]));
        }
        body.extend_from_slice(b.as_bytes());
    }
    if rng.chance(60) {
        body.extend_from_slice(COMPLETE.as_bytes());
    }
    if rng.chance(30) {
        for _ in 0..=rng.below(2) {
            let at = rng.below(body.len() + 1);
            match rng.below(4) {
                0 => body.truncate(at),
                1 => {
                    let b = *rng.pick(&[0xffu8, 0xc3, 0x80, b'\n', b':', b'\r', 0]);
                    body.insert(at, b);
                }
                2 if at < body.len() => {
                    body.remove(at);
                }
                _ => {
                    let from = rng.below(body.len() + 1);
                    let to = (from + rng.below(20)).min(body.len());
                    let copy = body[from..to].to_vec();
                    body.splice(at..at, copy);
                }
            }
        }
    }
    body
}

fn random_cuts(rng: &mut Rng, len: usize) -> Vec<usize> {
    let mut cuts: Vec<usize> = (0..rng.below(6)).map(|_| rng.below(len + 1)).collect();
    cuts.sort_unstable();
    cuts
}

#[test]
fn random_bodies_read_as_pr46_read_them_in_random_chunks() {
    let (seed, cases) = settings();
    quietly(|| {
        for case in 0..cases {
            let mut rng = Rng::for_case(seed, "sse", case);
            let body = gen_body(&mut rng);
            if let Some(d) = whole_body_difference(&body) {
                let small = shrink(&body, |b| whole_body_difference(b).is_some());
                panic!(
                    "seed {seed:#x} case {case}: {d}\n  body: {:?}\n  shrunk: {:?}",
                    String::from_utf8_lossy(&body),
                    String::from_utf8_lossy(&small)
                );
            }
            for _ in 0..4 {
                let cuts = random_cuts(&mut rng, body.len());
                if let Some(d) = split_difference(&body, &cuts) {
                    panic!(
                        "seed {seed:#x} case {case}: {d}\n  body: {:?}",
                        String::from_utf8_lossy(&body)
                    );
                }
            }
        }
    });
}

/// The decoder's buffer compaction (at 4 KiB) and scan cursor, over a long
/// body arriving in chunks of every size from 1 to 97 bytes.
#[test]
fn long_bodies_in_chunks_of_every_size() {
    let mut body = Vec::new();
    for i in 0..300 {
        body.extend_from_slice(
            format!("event: next\ndata: {{\"data\":{{\"i\":{i},\"s\":\"é😀\"}}}}\n\n:\n\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(COMPLETE.as_bytes());
    let expected = items(reference_trace(&[&body]));
    assert_eq!(expected.len(), 601);
    for size in 1..=97 {
        let chunks: Vec<&[u8]> = body.chunks(size).collect();
        assert_eq!(items(decoder_trace(&chunks)), expected, "chunks of {size}");
        assert_eq!(
            decoder_trace(&chunks),
            reference_trace(&chunks),
            "chunks of {size}"
        );
    }
}

/// Bodies written by a real `artemis-axum` server: subscriptions (with and
/// without errors) and incremental delivery over GraphQL-over-SSE.
#[tokio::test]
async fn real_server_bodies_read_as_pr46_read_them_split_anywhere() {
    let server = artemis_server::Server::builder()
        .sdl(
            r"
            type Query { fast: String! slow: String! items(n: Int!): [Int!]! }
            type Subscription { count(to: Int!): Int! }
            ",
        )
        .incremental_delivery(true)
        .query("fast", |_| Ok("now"))
        .query("slow", |_| Ok("later é"))
        .list_stream("Query", "items", |ctx| {
            Ok(artemis_server::stream::iter(1..=ctx.arg::<i64>("n")?))
        })
        .subscription("count", |ctx| {
            let to: i64 = ctx.arg("to")?;
            if to < 0 {
                return Err(artemis_server::Error::new("negative"));
            }
            Ok(artemis_server::stream::iter(1..=to))
        })
        .build()
        .expect("valid server");
    let http = HttpTester::new(artemis_axum::GraphQL::new(server).sse_keep_alive(None));
    let mut bodies = Vec::new();
    for query in [
        "subscription { count(to: 3) }",
        "subscription { count(to: -1) }",
        "{ fast ... @defer { slow } }",
        "{ items(n: 3) @stream(initialCount: 1) }",
        "{ nope }",
    ] {
        let r = http.post(query).accept("text/event-stream").send().await;
        bodies.push(r.bytes().to_vec());
    }
    quietly(|| {
        for (i, body) in bodies.iter().enumerate() {
            assert!(body.len() > 1);
            check_body(body, &format!("server body {i}"));
            // Cut anywhere: the same verdict and message as PR #46.
            for cut in 0..body.len() {
                if let Some(d) = whole_body_difference(&body[..cut]) {
                    panic!("server body {i} cut at {cut}: {d}");
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// `SseStream` over chunked bodies (needs a `Stream` to build the body).

#[cfg(feature = "ws")]
mod streaming {
    use std::collections::VecDeque;
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use super::*;

    struct Chunks(VecDeque<Bytes>);

    impl futures_core::Stream for Chunks {
        type Item = Result<Bytes, Infallible>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front().map(Ok))
        }
    }

    fn stream(chunks: &[Vec<u8>]) -> SseStream {
        let body = Body::from_stream(Chunks(
            chunks.iter().map(|c| Bytes::copy_from_slice(c)).collect(),
        ));
        SseStream::new(http::Response::new(body))
    }

    /// What a test sees calling `call` until it returns `None` (and twice
    /// more), or panics.
    fn calls<T: std::fmt::Debug>(mut call: impl FnMut() -> Option<T>) -> Vec<String> {
        let mut out = Vec::new();
        let mut nones = 0;
        while nones < 3 && out.len() < 64 {
            match outcome(&mut call) {
                Ok(Some(v)) => out.push(format!("{v:?}")),
                Ok(None) => {
                    out.push("None".to_owned());
                    nones += 1;
                }
                Err(e) => {
                    out.push(format!("panic: {e}"));
                    break;
                }
            }
        }
        out
    }

    fn stream_difference(chunks: &[Vec<u8>]) -> Option<String> {
        let mut new = stream(chunks);
        let mut old = reference::SseStream::new(chunks);
        let a =
            calls(|| crate::block_on(new.next_response()).map(|r| r.response().to_json_string()));
        let b = calls(|| old.next_response().map(|r| r.response().to_json_string()));
        if a != b {
            return Some(format!("next_response: {a:?}\n  PR #46: {b:?}"));
        }
        let mut new = stream(chunks);
        let mut old = reference::SseStream::new(chunks);
        let a = calls(|| crate::block_on(new.next_event()));
        let b = calls(|| old.next_event());
        if a != b {
            return Some(format!("next_event: {a:?}\n  PR #46: {b:?}"));
        }
        let new = stream(chunks);
        let mut old = reference::SseStream::new(chunks);
        let a = outcome(|| crate::block_on(new.rest()));
        let b = outcome(|| {
            let mut out = Vec::new();
            while let Some(e) = old.next_event() {
                out.push(e);
            }
            out
        });
        if a != b {
            return Some(format!("rest: {a:?}\n  PR #46: {b:?}"));
        }
        None
    }

    fn split(body: &[u8], cuts: &[usize]) -> Vec<Vec<u8>> {
        let mut chunks = Vec::new();
        let mut at = 0;
        for &c in cuts {
            chunks.push(body[at..c].to_vec());
            at = c;
        }
        chunks.push(body[at..].to_vec());
        chunks
    }

    #[test]
    fn sse_stream_reads_chunked_bodies_as_pr46_did() {
        quietly(|| {
            for (i, body) in corpus().iter().enumerate() {
                for cut in 0..=body.len() {
                    let chunks = split(body, &[cut]);
                    if let Some(d) = stream_difference(&chunks) {
                        panic!(
                            "corpus body {i} split at {cut}: {d}\n  body: {:?}",
                            String::from_utf8_lossy(body)
                        );
                    }
                }
                let ones: Vec<usize> = (1..body.len()).collect();
                if let Some(d) = stream_difference(&split(body, &ones)) {
                    panic!("corpus body {i} in bytes: {d}");
                }
            }
        });
    }

    #[test]
    fn sse_stream_reads_random_bodies_as_pr46_did() {
        let (seed, cases) = settings();
        quietly(|| {
            for case in 0..cases / 2 {
                let mut rng = Rng::for_case(seed, "sse-stream", case);
                let body = gen_body(&mut rng);
                let cuts = random_cuts(&mut rng, body.len());
                if let Some(d) = stream_difference(&split(&body, &cuts)) {
                    panic!(
                        "seed {seed:#x} case {case}, cuts {cuts:?}: {d}\n  body: {:?}",
                        String::from_utf8_lossy(&body)
                    );
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------
// multipart/mixed.

fn multipart_difference(ct: &str, body: &str) -> Option<String> {
    let show = |r: Result<Vec<artemis_server::Response>, String>| {
        r.map(|parts| parts.iter().map(|p| format!("{p:?}")).collect::<Vec<_>>())
    };
    let new = show(parse_multipart(ct, body));
    let old = show(reference::parse_multipart(ct, body));
    (new != old).then(|| format!("{new:?}\n  PR #46: {old:?}"))
}

#[test]
fn multipart_bodies_parse_as_pr46_parsed_them() {
    let ct = "multipart/mixed; boundary=\"-\"";
    let part = |headers: &str, json: &str| format!("\r\n---\r\n{headers}\r\n\r\n{json}");
    let first = r#"{"data":{"a":1},"pending":[{"id":"0","path":[]}],"hasNext":true}"#;
    let last =
        r#"{"incremental":[{"id":"0","data":{"b":"é"}}],"completed":[{"id":"0"}],"hasNext":false}"#;
    let mut bodies = Vec::new();
    for headers in [
        "Content-Type: application/json; charset=utf-8",
        "content-type: application/json",
        "CONTENT-TYPE: APPLICATION/JSON",
        "Content-Type:application/json",
        "Content-Type:  application/json",
        "X: y\r\nContent-Type: application/json",
        "Content-Type: application/jso",
        "Content-Type: text/plain",
        "Content-Type: application/jsonp",
        "Content-Type: application/json\u{e9}",
        "Cont\u{e9}nt-Type: application/json",
        "",
        "\u{212a}ontent-Type: application/json",
    ] {
        bodies.push(format!(
            "{}{}\r\n-----\r\n",
            part(headers, first),
            part(headers, last)
        ));
    }
    for (a, b) in [
        (r#"{"errors":5,"foo":1}"#, last),
        (first, r#"{"foo":1,"extensions":[]}"#),
        (first, "nope"),
    ] {
        let h = "Content-Type: application/json";
        bodies.push(format!("{}{}\r\n-----\r\n", part(h, a), part(h, b)));
    }
    for body in &bodies {
        if let Some(d) = multipart_difference(ct, body) {
            panic!("{d}\n  body: {body:?}");
        }
        for cut in 0..body.len() {
            if !body.is_char_boundary(cut) {
                continue;
            }
            if let Some(d) = multipart_difference(ct, &body[..cut]) {
                panic!("cut at {cut}: {d}\n  body: {body:?}");
            }
        }
    }
    for ct in [
        "multipart/mixed",
        "multipart/mixed; boundary=",
        "text/plain",
        "",
    ] {
        assert_eq!(multipart_difference(ct, &bodies[0]), None);
    }
}
