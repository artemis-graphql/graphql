//! The explicit lifecycle of one GraphQL-over-HTTP request: where it is
//! ([`Stage`]), what each step observed ([`Event`]), the one transition
//! table between them ([`transition`]), and what is sent at the end
//! ([`Reply`]: status code, media type and `Allow`, decided in one place).
//!
//! [`crate::GraphQL::handle`] and the [`crate::GraphQLRequest`] extractor
//! both drive this machine; the media type is decided once per request by
//! [`negotiate`].
//!
//! The tables here are model-checked by `spec/HttpRequest.tla` and
//! `spec/Negotiation.tla` and pinned to them row by row by the tests at the
//! bottom of this file; change both together. "§" below is the
//! GraphQL-over-HTTP draft (<https://graphql.github.io/graphql-over-http/draft/>);
//! "GraphQL over SSE" is the `graphql-sse` protocol
//! (<https://github.com/enisdenjo/graphql-sse/blob/master/PROTOCOL.md>),
//! whose distinct connections mode is a GraphQL-over-HTTP request answered
//! with `text/event-stream`. "Incremental delivery over HTTP" is the
//! `multipart/mixed` response of the GraphQL-over-HTTP incremental delivery
//! RFC (`rfcs/IncrementalDelivery.md` in the graphql-over-http repository):
//! a query or mutation whose `@defer` / `@stream` payloads are the parts.

use http::header::ACCEPT;
use http::{HeaderMap, StatusCode};

use crate::format::ResponseFormat;

/// The request methods the machine distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MethodKind {
    /// `GET` or `HEAD`: parameters in the query string, no mutations
    /// (§4.3). HEAD is answered as GET (RFC 9110 §9.3.2) without a body.
    Safe,
    /// `POST`: parameters in an `application/json` body (§4.4).
    Post,
    /// Anything else: `405` (§5.4).
    Other,
}

/// The operation types a GET or HEAD request may run: everything but
/// mutations (§4.3: "GET requests MUST NOT be used for executing mutation
/// operations"; subscriptions stay allowed for GraphQL over SSE).
pub(crate) const SAFE_METHOD_OPERATIONS: artemis_server::OperationTypes =
    artemis_server::OperationTypes::ALL.without(artemis_server::OperationTypes::MUTATION);

impl MethodKind {
    /// Restrict `request` to the operation types this method may run
    /// ([`artemis_server::Request::allowed_operations`]): no mutations for
    /// GET and HEAD, so the server refuses one whatever resolves the
    /// document (persisted operations, an instrumentation), after the
    /// transport's last look at it. Narrows, never widens.
    #[inline]
    pub(crate) fn restrict(self, request: &mut artemis_server::Request) {
        if self == Self::Safe {
            request.allowed_operations = request
                .allowed_operations
                .intersection(SAFE_METHOD_OPERATIONS);
        }
    }

    #[inline]
    pub(crate) fn of(method: &http::Method) -> Self {
        if *method == http::Method::GET || *method == http::Method::HEAD {
            Self::Safe
        } else if *method == http::Method::POST {
            Self::Post
        } else {
            Self::Other
        }
    }
}

/// The outcome of content negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Negotiation {
    /// Serve the `GraphiQL` page (feature `graphiql`).
    Page,
    /// Answer as a GraphQL response in this media type.
    Format(ResponseFormat),
    /// Answer as an event stream (GraphQL over SSE, feature `sse`).
    EventStream,
    /// Answer as a `multipart/mixed` response (incremental delivery over
    /// HTTP).
    Multipart,
    /// Nothing supported is acceptable: `406`.
    NotAcceptable,
}

/// How an executed request is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// One GraphQL response in this media type (`Server::execute`).
    Single(ResponseFormat),
    /// A `text/event-stream` of responses (`Server::subscribe`): any
    /// operation, its request errors included (GraphQL over SSE, distinct
    /// connections mode).
    EventStream,
    /// A `multipart/mixed` response of a query or mutation's payloads
    /// (`Server::execute_incremental`): the initial result and every
    /// subsequent `@defer` / `@stream` payload as one part each. A request
    /// error is a single GraphQL response, like [`Delivery::Single`]'s.
    Multipart,
}

/// Why a request was rejected before execution. Each kind has one status
/// code ([`Failure::status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    /// No acceptable response media type: `406` (§5.1, §5.4).
    NotAcceptable,
    /// A method other than GET, HEAD and POST: `405` with
    /// `Allow: GET, HEAD, POST` (§5.4, RFC 9110 §15.5.6).
    MethodNotAllowed,
    /// A GET (or HEAD) selecting a mutation: `405` with `Allow: POST`
    /// (§4.3).
    MutationOverGet,
    /// A POST body that is not `application/json`: `415` (§5.4).
    UnsupportedMediaType,
    /// A POST body over the limit: `413` (§5.4).
    PayloadTooLarge,
    /// Reading a POST request body exceeded the request timeout: `408`
    /// (RFC 9110 §15.5.9).
    RequestTimeout,
    /// Not a GraphQL-over-HTTP request the server can interpret: malformed
    /// JSON or query string, a missing or ill-typed parameter, an
    /// unreadable body: `400` (§5.4, see `spec/README.md` on `422`).
    BadRequest,
}

impl Failure {
    /// The status code (§5.4).
    pub(crate) const fn status(self) -> StatusCode {
        match self {
            Self::NotAcceptable => StatusCode::NOT_ACCEPTABLE,
            Self::MethodNotAllowed | Self::MutationOverGet => StatusCode::METHOD_NOT_ALLOWED,
            Self::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::RequestTimeout => StatusCode::REQUEST_TIMEOUT,
            Self::BadRequest => StatusCode::BAD_REQUEST,
        }
    }

    /// The `Allow` header a `405` carries (§4.3 Note, RFC 9110 §15.5.6).
    pub(crate) const fn allow(self) -> Option<&'static str> {
        match self {
            Self::MethodNotAllowed => Some("GET, HEAD, POST"),
            Self::MutationOverGet => Some("POST"),
            _ => None,
        }
    }

    /// The media type its GraphQL error body is labelled with. A rejection
    /// is a GraphQL request error result, so it is
    /// `application/graphql-response+json` whatever was negotiated (§5.1:
    /// a legacy client is answered "as if the request had specified Accept:
    /// application/graphql-response+json, except any response that produces
    /// a 2xx status code" gets `application/json`). A `406` cannot be in an
    /// acceptable type; it says `application/json`, the type every client
    /// reads.
    pub(crate) const fn format(self) -> ResponseFormat {
        match self {
            Self::NotAcceptable => ResponseFormat::Json,
            _ => ResponseFormat::GraphQLResponseJson,
        }
    }
}

/// What the parameter decoding of a GET (or HEAD) found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selection {
    /// Well-formed; `query` and `operationName` do not select a mutation.
    Query,
    /// Well-formed; they select a mutation.
    Mutation,
    /// Not well-formed.
    Failed(Failure),
}

/// What an executed request's response is, for the status code and
/// headers it is sent with: the one classification of its errors
/// ([`Event::of_response`], or [`Outcome::from_has_data`] from `has_data`
/// alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The result has `data`.
    Data,
    /// A request error (no `data`).
    RequestError,
    /// An APQ retry signal: `PERSISTED_QUERY_NOT_FOUND` (register the
    /// query) or `PERSISTED_QUERY_NOT_SUPPORTED` (send the full query).
    /// Apollo Server and Apollo Router send it as `200` with
    /// `Cache-Control: private, no-cache, must-revalidate`, so client and
    /// router retry logic sees it (a request error, which the
    /// GraphQL-over-HTTP draft would make `4xx`: see `spec/README.md`).
    PersistedRetry,
    /// A trusted-store miss, `PERSISTED_QUERY_NOT_IN_LIST`: a request
    /// error (`400`) that must not be cached either.
    PersistedNotInList,
    /// Execution aborted by a server or request timeout (`REQUEST_TIMEOUT`):
    /// `504 Gateway Timeout`.
    Timeout,
}

impl Outcome {
    /// The outcome of a result with or without `data` and no persisted
    /// operation error.
    pub(crate) const fn from_has_data(has_data: bool) -> Self {
        if has_data {
            Self::Data
        } else {
            Self::RequestError
        }
    }
}

/// `Cache-Control` of a persisted-operation error (Apollo Server and
/// Apollo Router send the same).
pub(crate) const PERSISTED_ERROR_CACHE_CONTROL: &str = "private, no-cache, must-revalidate";

/// What is sent. Terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reply {
    /// The `GraphiQL` page, `200 text/html`.
    Page,
    /// A rejection before execution (a GraphQL error body).
    Rejected(Failure),
    /// The context hook's own response, sent as is.
    Hook,
    /// The executed GraphQL response.
    Executed {
        format: ResponseFormat,
        outcome: Outcome,
    },
    /// An event stream, `200 text/event-stream`: the operation's responses
    /// as `next` events, then `complete` — a request error too, as one
    /// `next` carrying it (GraphQL over SSE: validation errors "MUST be
    /// reported through an accepted SSE connection").
    EventStream,
    /// A `200 multipart/mixed` response: one part per payload.
    Multipart,
}

impl Reply {
    /// The status code (§5.4): a result with `data` is `200` (it MUST be
    /// 2xx; see `spec/README.md` on `294`), one without is a request error
    /// and MUST be 4xx under every media type, `400` here, except the APQ
    /// retry signal, `200` as Apollo sends it ([`Outcome::PersistedRetry`]).
    /// `None` for [`Reply::Hook`] (the hook's own).
    pub(crate) const fn status(self) -> Option<StatusCode> {
        match self {
            Self::Page
            | Self::EventStream
            | Self::Multipart
            | Self::Executed {
                outcome: Outcome::Data | Outcome::PersistedRetry,
                ..
            } => Some(StatusCode::OK),
            Self::Executed {
                outcome: Outcome::RequestError | Outcome::PersistedNotInList,
                ..
            } => Some(StatusCode::BAD_REQUEST),
            Self::Executed {
                outcome: Outcome::Timeout,
                ..
            } => Some(StatusCode::GATEWAY_TIMEOUT),
            Self::Rejected(failure) => Some(failure.status()),
            Self::Hook => None,
        }
    }

    /// The GraphQL media type of the body: the negotiated one for a 2xx,
    /// `application/graphql-response+json` otherwise (§5.1, see
    /// [`Failure::format`]). `None` for the page, the event stream and the
    /// hook's response.
    pub(crate) const fn format(self) -> Option<ResponseFormat> {
        match self {
            Self::Executed {
                format,
                outcome: Outcome::Data | Outcome::PersistedRetry,
            } => Some(format),
            Self::Executed {
                outcome: Outcome::RequestError | Outcome::PersistedNotInList | Outcome::Timeout,
                ..
            } => Some(ResponseFormat::GraphQLResponseJson),
            Self::Rejected(failure) => Some(failure.format()),
            Self::Page | Self::EventStream | Self::Multipart | Self::Hook => None,
        }
    }

    /// The `Allow` header.
    pub(crate) const fn allow(self) -> Option<&'static str> {
        match self {
            Self::Rejected(failure) => failure.allow(),
            _ => None,
        }
    }

    /// The `Cache-Control` header: persisted-operation errors must not be
    /// cached (a later request with the same hash or id may succeed).
    pub(crate) const fn cache_control(self) -> Option<&'static str> {
        match self {
            Self::Executed {
                outcome: Outcome::PersistedRetry | Outcome::PersistedNotInList,
                ..
            } => Some(PERSISTED_ERROR_CACHE_CONTROL),
            _ => None,
        }
    }
}

/// Where a request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Request line and headers in hand.
    Received(MethodKind),
    /// A GET or HEAD whose response type is decided; its query string is
    /// decoded next.
    DecodingQuery(Delivery),
    /// A POST whose response type is decided; its `Content-Type` is checked
    /// next.
    CheckingContentType(Delivery),
    /// A POST with an `application/json` body, being read and decoded.
    ReadingBody(Delivery),
    /// A well-formed GraphQL request; the context hook runs next.
    Decoded(Delivery),
    /// The hook accepted it; it is executed (or subscribed) next.
    Executing(Delivery),
    /// Finished. Terminal.
    Done(Reply),
}

/// What a step observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    /// From `Received`: the result of [`negotiate`].
    Negotiated(Negotiation),
    /// From `DecodingQuery`.
    QueryDecoded(Selection),
    /// From `CheckingContentType`: whether it is `application/json`.
    ContentType(bool),
    /// From `ReadingBody`: the body read within the limit and decoded into
    /// well-formed parameters, or why not.
    BodyDecoded(Result<(), Failure>),
    /// From `Decoded`: whether the context hook (if any) accepted it.
    Context(bool),
    /// From `Executing` a single response (or a multipart request's
    /// request error): what the response is.
    Executed(Outcome),
    /// From `Executing` an event stream: the response stream (or the
    /// request error in its place) is ready to send. From `Executing` a
    /// multipart response: the payload stream is ready to send.
    Streamed,
    /// From `Executing` (any delivery): the server refused the operation it
    /// selected because the request's operation types exclude it
    /// (`OPERATION_NOT_ALLOWED`; the transport excludes mutations for GET
    /// and HEAD). Nothing was executed. Answered as the GET's decode-time
    /// check answers a mutation it can see.
    Refused,
}

impl Event {
    /// What an executed (or refused) request's response is: [`Event::Refused`]
    /// for the server's refusal by the request's operation types
    /// ([`artemis_server::OPERATION_NOT_ALLOWED_CODE`] on a response without
    /// `data`), else [`Event::Executed`] with the classified [`Outcome`].
    pub(crate) fn of_response(response: &artemis_server::Response) -> Self {
        use artemis_core::{
            OPERATION_NOT_ALLOWED_CODE, PERSISTED_QUERY_NOT_FOUND_CODE,
            PERSISTED_QUERY_NOT_IN_LIST_CODE, PERSISTED_QUERY_NOT_SUPPORTED_CODE,
            REQUEST_TIMEOUT_CODE, Value,
        };
        if response.data.is_some() {
            return Self::Executed(Outcome::Data);
        }
        let mut outcome = Outcome::RequestError;
        for error in &response.errors {
            match error.extensions.get("code").and_then(Value::as_str) {
                Some(OPERATION_NOT_ALLOWED_CODE) => return Self::Refused,
                Some(PERSISTED_QUERY_NOT_FOUND_CODE | PERSISTED_QUERY_NOT_SUPPORTED_CODE) => {
                    outcome = Outcome::PersistedRetry;
                }
                Some(REQUEST_TIMEOUT_CODE) if outcome != Outcome::PersistedRetry => {
                    outcome = Outcome::Timeout;
                }
                Some(PERSISTED_QUERY_NOT_IN_LIST_CODE) if outcome == Outcome::RequestError => {
                    outcome = Outcome::PersistedNotInList;
                }
                _ => {}
            }
        }
        Self::Executed(outcome)
    }
}

/// The request's transition table. `None` for pairs that cannot happen (the
/// drivers never send them; they treat one as a bug).
///
/// The order of the checks is the precedence of failures: negotiation
/// first (§5.1: 406 "and stop processing the request"), then the method,
/// then the parameters (for GET the mutation check needs well-formed
/// parameters; for POST `Content-Type` before the body is read, the size
/// limit while it is read, the JSON after), then the hook, then execution.
#[inline]
pub(crate) const fn transition(stage: Stage, event: Event) -> Option<Stage> {
    use Event as E;
    use Stage as S;
    Some(match (stage, event) {
        (S::Received(MethodKind::Safe), E::Negotiated(Negotiation::Page)) => S::Done(Reply::Page),
        (S::Received(_), E::Negotiated(Negotiation::NotAcceptable)) => {
            S::Done(Reply::Rejected(Failure::NotAcceptable))
        }
        (S::Received(method), E::Negotiated(Negotiation::Format(f))) => {
            accepted(method, Delivery::Single(f))
        }
        (S::Received(method), E::Negotiated(Negotiation::EventStream)) => {
            accepted(method, Delivery::EventStream)
        }
        (S::Received(method), E::Negotiated(Negotiation::Multipart)) => {
            accepted(method, Delivery::Multipart)
        }
        (S::DecodingQuery(f), E::QueryDecoded(Selection::Query))
        | (S::ReadingBody(f), E::BodyDecoded(Ok(()))) => S::Decoded(f),
        (S::DecodingQuery(_), E::QueryDecoded(Selection::Mutation)) => {
            S::Done(Reply::Rejected(Failure::MutationOverGet))
        }
        (S::DecodingQuery(_), E::QueryDecoded(Selection::Failed(failure)))
        | (S::ReadingBody(_), E::BodyDecoded(Err(failure))) => S::Done(Reply::Rejected(failure)),
        (S::CheckingContentType(f), E::ContentType(true)) => S::ReadingBody(f),
        (S::CheckingContentType(_), E::ContentType(false)) => {
            S::Done(Reply::Rejected(Failure::UnsupportedMediaType))
        }
        (S::Decoded(f), E::Context(true)) => S::Executing(f),
        (S::Decoded(_), E::Context(false)) => S::Done(Reply::Hook),
        (S::Executing(Delivery::Single(format)), E::Executed(outcome)) => {
            S::Done(Reply::Executed { format, outcome })
        }
        // The server's late refusal answers as the decode-time check.
        (S::Executing(_), E::Refused) => S::Done(Reply::Rejected(Failure::MutationOverGet)),
        (S::Executing(Delivery::EventStream), E::Streamed) => S::Done(Reply::EventStream),
        (S::Executing(Delivery::Multipart), E::Streamed) => S::Done(Reply::Multipart),
        // A request error or timeout: one GraphQL response (it has no payloads).
        (
            S::Executing(Delivery::Multipart),
            E::Executed(
                outcome @ (Outcome::RequestError
                | Outcome::PersistedRetry
                | Outcome::PersistedNotInList
                | Outcome::Timeout),
            ),
        ) => S::Done(Reply::Executed {
            format: ResponseFormat::GraphQLResponseJson,
            outcome,
        }),
        _ => return None,
    })
}

/// After a negotiation that found an acceptable response: the method
/// decides where the parameters are read from.
const fn accepted(method: MethodKind, delivery: Delivery) -> Stage {
    match method {
        MethodKind::Safe => Stage::DecodingQuery(delivery),
        MethodKind::Post => Stage::CheckingContentType(delivery),
        MethodKind::Other => Stage::Done(Reply::Rejected(Failure::MethodNotAllowed)),
    }
}

impl Stage {
    /// Apply `event`; a pair outside the table is a bug in the driver.
    #[inline]
    #[track_caller]
    pub(crate) fn on(self, event: Event) -> Self {
        match transition(self, event) {
            Some(next) => next,
            None => unreachable!("no transition from {self:?} on {event:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Content negotiation (spec/Negotiation.tla).

const EXACT: u8 = 3;

/// The match of one media type against an `Accept` header: the quality (in
/// thousandths) and specificity (0 = no range matches, 1 = `*/*`,
/// 2 = `type/*`, 3 = exact) of the most specific matching range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Match {
    pub(crate) q: u16,
    pub(crate) specificity: u8,
}

impl Match {
    pub(crate) const NONE: Self = Self {
        q: 0,
        specificity: 0,
    };

    /// RFC 9110 §12.5.1: the most specific matching range decides the
    /// quality; between two equally specific ranges the first is kept.
    const fn more_specific(self, other: Self) -> Self {
        if other.specificity > self.specificity {
            other
        } else {
            self
        }
    }

    /// `(q, specificity)`, compared lexicographically.
    const fn weight(self) -> (u16, u8) {
        (self.q, self.specificity)
    }
}

/// The four matches of an `Accept` header, from one scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AcceptMatches {
    /// At least one non-empty range was listed.
    pub(crate) seen_any: bool,
    pub(crate) gql: Match,
    pub(crate) json: Match,
    pub(crate) html: Match,
    /// `text/event-stream`.
    pub(crate) sse: Match,
    /// `multipart/mixed`.
    pub(crate) mixed: Match,
}

impl AcceptMatches {
    const NONE: Self = Self {
        seen_any: false,
        gql: Match::NONE,
        json: Match::NONE,
        html: Match::NONE,
        sse: Match::NONE,
        mixed: Match::NONE,
    };
}

/// A match of `q` thousandths at `specificity`.
const fn at(q: u16, specificity: u8) -> Match {
    Match { q, specificity }
}

/// `Accept` values clients commonly send verbatim (GraphQL clients, the
/// GraphQL-over-HTTP draft's recommendation, `fetch` and HTTP library
/// defaults, `EventSource`, incremental delivery), with the matches
/// [`scan_ranges`] finds in them: one length-switched match replaces
/// splitting and parsing them on every request.
fn common_accept(bytes: &[u8]) -> Option<AcceptMatches> {
    Some(match bytes {
        b"application/graphql-response+json" => AcceptMatches {
            seen_any: true,
            gql: at(1000, EXACT),
            json: Match::NONE,
            html: Match::NONE,
            sse: Match::NONE,
            mixed: Match::NONE,
        },
        b"application/json" => AcceptMatches {
            seen_any: true,
            gql: Match::NONE,
            json: at(1000, EXACT),
            html: Match::NONE,
            sse: Match::NONE,
            mixed: Match::NONE,
        },
        b"application/graphql-response+json, application/json" => AcceptMatches {
            seen_any: true,
            gql: at(1000, EXACT),
            json: at(1000, EXACT),
            html: Match::NONE,
            sse: Match::NONE,
            mixed: Match::NONE,
        },
        b"application/graphql-response+json, application/json;q=0.9" => AcceptMatches {
            seen_any: true,
            gql: at(1000, EXACT),
            json: at(900, EXACT),
            html: Match::NONE,
            sse: Match::NONE,
            mixed: Match::NONE,
        },
        b"*/*" => AcceptMatches {
            seen_any: true,
            gql: at(1000, 1),
            json: at(1000, 1),
            html: at(1000, 1),
            sse: at(1000, 1),
            mixed: at(1000, 1),
        },
        b"application/json, text/plain, */*" => AcceptMatches {
            seen_any: true,
            gql: at(1000, 1),
            json: at(1000, EXACT),
            html: at(1000, 1),
            sse: at(1000, 1),
            mixed: at(1000, 1),
        },
        b"text/event-stream" => AcceptMatches {
            seen_any: true,
            gql: Match::NONE,
            json: Match::NONE,
            html: Match::NONE,
            sse: at(1000, EXACT),
            mixed: Match::NONE,
        },
        b"multipart/mixed" => AcceptMatches {
            seen_any: true,
            gql: Match::NONE,
            json: Match::NONE,
            html: Match::NONE,
            sse: Match::NONE,
            mixed: at(1000, EXACT),
        },
        b"multipart/mixed;deferSpec=20220824,application/json"
        | b"multipart/mixed; deferSpec=20220824, application/json" => AcceptMatches {
            seen_any: true,
            gql: Match::NONE,
            json: at(1000, EXACT),
            html: Match::NONE,
            sse: Match::NONE,
            mixed: at(1000, EXACT),
        },
        _ => return None,
    })
}

/// Scan every `Accept` header once.
pub(crate) fn scan_accept(headers: &HeaderMap) -> AcceptMatches {
    let mut values = headers.get_all(ACCEPT).into_iter();
    let Some(first) = values.next() else {
        return AcceptMatches::NONE;
    };
    let Some(second) = values.next() else {
        if let Some(m) = common_accept(first.as_bytes()) {
            return m;
        }
        let mut m = AcceptMatches::NONE;
        scan_value(&mut m, first);
        return m;
    };
    let mut m = AcceptMatches::NONE;
    scan_value(&mut m, first);
    scan_value(&mut m, second);
    for value in values {
        scan_value(&mut m, value);
    }
    m
}

/// [`scan_accept`] without the [`common_accept`] shortcut: parse every
/// range of every `Accept` header.
#[cfg(test)]
pub(crate) fn scan_ranges(headers: &HeaderMap) -> AcceptMatches {
    let mut m = AcceptMatches::NONE;
    for value in headers.get_all(ACCEPT) {
        scan_value(&mut m, value);
    }
    m
}

fn scan_value(m: &mut AcceptMatches, value: &http::HeaderValue) {
    let Ok(text) = value.to_str() else { return };
    for range in text.split(',') {
        let range = range.trim();
        if range.is_empty() {
            continue;
        }
        m.seen_any = true;
        let Some(parsed) = MediaRange::parse(range) else {
            continue;
        };
        m.gql = m
            .gql
            .more_specific(parsed.matches("application", "graphql-response+json"));
        m.json = m.json.more_specific(parsed.matches("application", "json"));
        m.html = m.html.more_specific(parsed.matches("text", "html"));
        m.sse = m.sse.more_specific(parsed.matches("text", "event-stream"));
        m.mixed = m.mixed.more_specific(parsed.matches("multipart", "mixed"));
    }
}

/// The GraphQL media type for `m`, `None` when neither is acceptable.
/// No `Accept` at all is `application/json` (the draft lets the server
/// choose, §4.2 Note; legacy clients send none). Otherwise the higher
/// `(q, specificity)` wins; on a tie two exact ranges prefer
/// `application/graphql-response+json` and two wildcards `application/json`
/// (what legacy clients sending `*/*` expect).
pub(crate) const fn decide_format(m: AcceptMatches) -> Option<ResponseFormat> {
    if !m.seen_any {
        return Some(ResponseFormat::Json);
    }
    let (gql, json) = (m.gql.weight(), m.json.weight());
    if gql.0 == 0 && json.0 == 0 {
        return None;
    }
    let gql_wins = gql.0 > json.0
        || (gql.0 == json.0 && gql.1 > json.1)
        || (gql.0 == json.0 && gql.1 == json.1 && gql.1 == EXACT);
    Some(if gql_wins {
        ResponseFormat::GraphQLResponseJson
    } else {
        ResponseFormat::Json
    })
}

/// Decide the response: the page when it may be served (`page_candidate`:
/// the page is on, the method is GET or HEAD and the query string has no
/// `query`) and an explicit `text/html` is at least as acceptable as both
/// GraphQL types and both streams (§5.1 "the highest priority media type
/// listed that is supported"; ties go to the page, browsers list
/// `text/html` first); then the event stream when it is on
/// (`event_stream`) and an explicit `text/event-stream` is at least as
/// acceptable as both GraphQL types and `multipart/mixed` (ties go to the
/// stream: a client that lists it can read it, and it is the only way to
/// receive a subscription); then the multipart response when it is on
/// (`multipart`) and an explicit `multipart/mixed` is at least as
/// acceptable as both GraphQL types (ties go to it: a client lists it to
/// receive `@defer` / `@stream` payloads). A wildcard never selects either
/// stream, so `*/*` clients keep their JSON. Otherwise [`decide_format`].
pub(crate) const fn decide(
    m: AcceptMatches,
    page_candidate: bool,
    event_stream: bool,
    multipart: bool,
) -> Negotiation {
    let sse_q = if event_stream && m.sse.specificity == EXACT {
        m.sse.q
    } else {
        0
    };
    let mixed_q = if multipart && m.mixed.specificity == EXACT {
        m.mixed.q
    } else {
        0
    };
    let page = page_candidate
        && m.html.specificity == EXACT
        && m.html.q > 0
        && m.html.q >= m.gql.q
        && m.html.q >= m.json.q
        && m.html.q >= sse_q
        && m.html.q >= mixed_q;
    if page {
        return Negotiation::Page;
    }
    if sse_q > 0 && sse_q >= m.gql.q && sse_q >= m.json.q && sse_q >= mixed_q {
        return Negotiation::EventStream;
    }
    if mixed_q > 0 && mixed_q >= m.gql.q && mixed_q >= m.json.q {
        return Negotiation::Multipart;
    }
    match decide_format(m) {
        Some(f) => Negotiation::Format(f),
        None => Negotiation::NotAcceptable,
    }
}

/// Negotiate the response for a request's headers.
pub(crate) fn negotiate(
    headers: &HeaderMap,
    page_candidate: bool,
    event_stream: bool,
    multipart: bool,
) -> Negotiation {
    decide(
        scan_accept(headers),
        page_candidate,
        event_stream,
        multipart,
    )
}

struct MediaRange<'a> {
    kind: &'a str,
    subtype: &'a str,
    q: u16,
    charset_ok: bool,
}

impl<'a> MediaRange<'a> {
    fn parse(range: &'a str) -> Option<Self> {
        let mut parts = range.split(';');
        let (kind, subtype) = parts.next()?.trim().split_once('/')?;
        let mut q = 1000;
        let mut charset_ok = true;
        for param in parts {
            let Some((name, value)) = param.split_once('=') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim().trim_matches('"');
            if name.eq_ignore_ascii_case("q") {
                q = parse_q(value)?;
            } else if name.eq_ignore_ascii_case("charset") {
                charset_ok = value.eq_ignore_ascii_case("utf-8");
            }
        }
        Some(Self {
            kind: kind.trim(),
            subtype: subtype.trim(),
            q,
            charset_ok,
        })
    }

    fn matches(&self, kind: &str, subtype: &str) -> Match {
        let specificity = if self.kind == "*" && self.subtype == "*" {
            1
        } else if !self.kind.eq_ignore_ascii_case(kind) {
            0
        } else if self.subtype == "*" {
            2
        } else if self.subtype.eq_ignore_ascii_case(subtype) {
            EXACT
        } else {
            0
        };
        // A range with a non-UTF-8 charset still shadows less specific
        // ranges, with an unusable quality.
        Match {
            specificity,
            q: if specificity == 0 || !self.charset_ok {
                0
            } else {
                self.q
            },
        }
    }
}

/// Parse a `qvalue` (`0`, `0.5`, `1.000`) into thousandths.
pub(crate) fn parse_q(value: &str) -> Option<u16> {
    let (int, frac) = value.split_once('.').unwrap_or((value, ""));
    if frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut thousandths: u16 = 0;
    for (i, b) in frac.bytes().enumerate() {
        thousandths += u16::from(b - b'0') * [100, 10, 1][i];
    }
    match int {
        "0" => Some(thousandths),
        "1" if thousandths == 0 => Some(1000),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use artemis_core::{
        GraphQLError, OPERATION_NOT_ALLOWED_CODE, PERSISTED_QUERY_NOT_FOUND_CODE,
        PERSISTED_QUERY_NOT_IN_LIST_CODE, PERSISTED_QUERY_NOT_SUPPORTED_CODE, REQUEST_TIMEOUT_CODE,
        Value,
    };
    use http::{HeaderMap, HeaderValue, header::ACCEPT};

    use super::{Event, Outcome, common_accept, scan_accept, scan_ranges};

    #[test]
    fn common_accept_matches_scan_ranges() {
        for raw in [
            "application/graphql-response+json",
            "application/json",
            "application/graphql-response+json, application/json",
            "application/graphql-response+json, application/json;q=0.9",
            "*/*",
            "application/json, text/plain, */*",
            "text/event-stream",
            "multipart/mixed",
            "multipart/mixed;deferSpec=20220824,application/json",
            "multipart/mixed; deferSpec=20220824, application/json",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT, HeaderValue::from_static(raw));
            assert_eq!(
                common_accept(raw.as_bytes()),
                Some(scan_ranges(&headers)),
                "{raw}"
            );
            assert_eq!(scan_accept(&headers), scan_ranges(&headers), "{raw}");
        }
    }

    #[test]
    fn event_of_response_precedence() {
        let err_with_code =
            |code: &str| GraphQLError::new("err").with_extension("code", Value::from(code));
        // Refused beats PersistedRetry even when listed after it.
        let resp = artemis_server::Response::from_errors(vec![
            err_with_code(PERSISTED_QUERY_NOT_FOUND_CODE),
            err_with_code(OPERATION_NOT_ALLOWED_CODE),
        ]);
        assert_eq!(Event::of_response(&resp), Event::Refused);

        // PersistedRetry beats PersistedNotInList regardless of order.
        let resp = artemis_server::Response::from_errors(vec![
            err_with_code(PERSISTED_QUERY_NOT_IN_LIST_CODE),
            err_with_code(PERSISTED_QUERY_NOT_SUPPORTED_CODE),
        ]);
        assert_eq!(
            Event::of_response(&resp),
            Event::Executed(Outcome::PersistedRetry)
        );

        let resp = artemis_server::Response::from_errors(vec![
            err_with_code(PERSISTED_QUERY_NOT_SUPPORTED_CODE),
            err_with_code(PERSISTED_QUERY_NOT_IN_LIST_CODE),
        ]);
        assert_eq!(
            Event::of_response(&resp),
            Event::Executed(Outcome::PersistedRetry)
        );

        // Timeout beats PersistedNotInList, and PersistedRetry beats Timeout.
        let resp = artemis_server::Response::from_errors(vec![
            err_with_code(PERSISTED_QUERY_NOT_IN_LIST_CODE),
            err_with_code(REQUEST_TIMEOUT_CODE),
        ]);
        assert_eq!(Event::of_response(&resp), Event::Executed(Outcome::Timeout));

        let resp = artemis_server::Response::from_errors(vec![
            err_with_code(REQUEST_TIMEOUT_CODE),
            err_with_code(PERSISTED_QUERY_NOT_FOUND_CODE),
        ]);
        assert_eq!(
            Event::of_response(&resp),
            Event::Executed(Outcome::PersistedRetry)
        );

        // Data wins over any error code.
        let mut resp =
            artemis_server::Response::from_errors(vec![err_with_code(OPERATION_NOT_ALLOWED_CODE)]);
        resp.data = Some(Value::Null);
        assert_eq!(Event::of_response(&resp), Event::Executed(Outcome::Data));
    }
}
