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
    pub(crate) fn restrict(self, request: &mut artemis_server::Request) {
        if self == Self::Safe {
            request.allowed_operations = request
                .allowed_operations
                .intersection(SAFE_METHOD_OPERATIONS);
        }
    }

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
/// ([`Outcome::of`]).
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
}

impl Outcome {
    /// Classify `response` in one pass over its errors: `data` wins; an
    /// APQ retry code anywhere wins over a not-in-list code anywhere.
    pub(crate) fn of(response: &artemis_server::Response) -> Self {
        use artemis_core::{
            PERSISTED_QUERY_NOT_FOUND_CODE, PERSISTED_QUERY_NOT_IN_LIST_CODE,
            PERSISTED_QUERY_NOT_SUPPORTED_CODE, Value,
        };
        if response.data.is_some() {
            return Self::Data;
        }
        let mut outcome = Self::RequestError;
        for error in &response.errors {
            match error.extensions.get("code").and_then(Value::as_str) {
                Some(PERSISTED_QUERY_NOT_FOUND_CODE | PERSISTED_QUERY_NOT_SUPPORTED_CODE) => {
                    return Self::PersistedRetry;
                }
                Some(PERSISTED_QUERY_NOT_IN_LIST_CODE) => outcome = Self::PersistedNotInList,
                _ => {}
            }
        }
        outcome
    }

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
                outcome: Outcome::RequestError | Outcome::PersistedNotInList,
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
    /// `data`), else [`Event::Executed`] with [`Outcome::of`].
    pub(crate) fn of_response(response: &artemis_server::Response) -> Self {
        use artemis_core::{OPERATION_NOT_ALLOWED_CODE, Value};
        if response.data.is_none()
            && response.errors.iter().any(|e| {
                e.extensions.get("code").and_then(Value::as_str) == Some(OPERATION_NOT_ALLOWED_CODE)
            })
        {
            Self::Refused
        } else {
            Self::Executed(Outcome::of(response))
        }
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
        // A request error: one GraphQL response (it has no payloads).
        (
            S::Executing(Delivery::Multipart),
            E::Executed(
                outcome @ (Outcome::RequestError
                | Outcome::PersistedRetry
                | Outcome::PersistedNotInList),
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
/// defaults, `EventSource`), with the matches [`scan_ranges`] finds in them (pinned by
/// the `common_accept_values_scan_as_listed` test): one comparison
/// replaces splitting and parsing them on every request.
const COMMON_ACCEPT: [(&str, AcceptMatches); 8] = [
    (
        "application/graphql-response+json",
        AcceptMatches {
            seen_any: true,
            gql: at(1000, EXACT),
            json: Match::NONE,
            html: Match::NONE,
            sse: Match::NONE,
            mixed: Match::NONE,
        },
    ),
    (
        "application/json",
        AcceptMatches {
            seen_any: true,
            gql: Match::NONE,
            json: at(1000, EXACT),
            html: Match::NONE,
            sse: Match::NONE,
            mixed: Match::NONE,
        },
    ),
    (
        "application/graphql-response+json, application/json",
        AcceptMatches {
            seen_any: true,
            gql: at(1000, EXACT),
            json: at(1000, EXACT),
            html: Match::NONE,
            sse: Match::NONE,
            mixed: Match::NONE,
        },
    ),
    (
        "application/graphql-response+json, application/json;q=0.9",
        AcceptMatches {
            seen_any: true,
            gql: at(1000, EXACT),
            json: at(900, EXACT),
            html: Match::NONE,
            sse: Match::NONE,
            mixed: Match::NONE,
        },
    ),
    (
        "*/*",
        AcceptMatches {
            seen_any: true,
            gql: at(1000, 1),
            json: at(1000, 1),
            html: at(1000, 1),
            sse: at(1000, 1),
            mixed: at(1000, 1),
        },
    ),
    (
        "application/json, text/plain, */*",
        AcceptMatches {
            seen_any: true,
            gql: at(1000, 1),
            json: at(1000, EXACT),
            html: at(1000, 1),
            sse: at(1000, 1),
            mixed: at(1000, 1),
        },
    ),
    (
        "text/event-stream",
        AcceptMatches {
            seen_any: true,
            gql: Match::NONE,
            json: Match::NONE,
            html: Match::NONE,
            sse: at(1000, EXACT),
            mixed: Match::NONE,
        },
    ),
    (
        "multipart/mixed;deferSpec=20220824,application/json",
        AcceptMatches {
            seen_any: true,
            gql: Match::NONE,
            json: at(1000, EXACT),
            html: Match::NONE,
            sse: Match::NONE,
            mixed: at(1000, EXACT),
        },
    ),
];

/// Scan every `Accept` header once.
pub(crate) fn scan_accept(headers: &HeaderMap) -> AcceptMatches {
    let mut values = headers.get_all(ACCEPT).into_iter();
    if let (Some(only), None) = (values.next(), values.next())
        && let Some((_, m)) = COMMON_ACCEPT
            .iter()
            .find(|(common, _)| only.as_bytes() == common.as_bytes())
    {
        return *m;
    }
    scan_ranges(headers)
}

/// [`scan_accept`] without the [`COMMON_ACCEPT`] shortcut: parse every
/// range of every `Accept` header.
pub(crate) fn scan_ranges(headers: &HeaderMap) -> AcceptMatches {
    let mut m = AcceptMatches::NONE;
    for value in headers.get_all(ACCEPT) {
        let Ok(text) = value.to_str() else { continue };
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
    m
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
    use super::*;
    use ResponseFormat::{GraphQLResponseJson as Gql, Json};

    fn methods() -> [MethodKind; 3] {
        [MethodKind::Safe, MethodKind::Post, MethodKind::Other]
    }

    fn formats() -> [ResponseFormat; 2] {
        [Gql, Json]
    }

    fn failures() -> [Failure; 6] {
        [
            Failure::NotAcceptable,
            Failure::MethodNotAllowed,
            Failure::MutationOverGet,
            Failure::UnsupportedMediaType,
            Failure::PayloadTooLarge,
            Failure::BadRequest,
        ]
    }

    fn deliveries() -> [Delivery; 4] {
        [
            Delivery::Single(Gql),
            Delivery::Single(Json),
            Delivery::EventStream,
            Delivery::Multipart,
        ]
    }

    fn replies() -> Vec<Reply> {
        let mut r = vec![
            Reply::Page,
            Reply::Hook,
            Reply::EventStream,
            Reply::Multipart,
        ];
        r.extend(failures().map(Reply::Rejected));
        for format in formats() {
            for outcome in outcomes() {
                r.push(Reply::Executed { format, outcome });
            }
        }
        r
    }

    fn outcomes() -> [Outcome; 4] {
        [
            Outcome::Data,
            Outcome::RequestError,
            Outcome::PersistedRetry,
            Outcome::PersistedNotInList,
        ]
    }

    fn stages() -> Vec<Stage> {
        let mut s: Vec<Stage> = methods().map(Stage::Received).to_vec();
        for d in deliveries() {
            s.extend([
                Stage::DecodingQuery(d),
                Stage::CheckingContentType(d),
                Stage::ReadingBody(d),
                Stage::Decoded(d),
                Stage::Executing(d),
            ]);
        }
        s.extend(replies().into_iter().map(Stage::Done));
        s
    }

    fn events() -> Vec<Event> {
        let mut e = vec![
            Event::Negotiated(Negotiation::Page),
            Event::Negotiated(Negotiation::NotAcceptable),
            Event::QueryDecoded(Selection::Query),
            Event::QueryDecoded(Selection::Mutation),
            Event::ContentType(true),
            Event::ContentType(false),
            Event::BodyDecoded(Ok(())),
            Event::Context(true),
            Event::Context(false),
            Event::Negotiated(Negotiation::EventStream),
            Event::Negotiated(Negotiation::Multipart),
            Event::Streamed,
            Event::Refused,
        ];
        e.extend(outcomes().map(Event::Executed));
        e.extend(formats().map(|f| Event::Negotiated(Negotiation::Format(f))));
        e.extend(failures().map(|f| Event::QueryDecoded(Selection::Failed(f))));
        e.extend(failures().map(|f| Event::BodyDecoded(Err(f))));
        e
    }

    /// The actions of `spec/HttpRequest.tla` (`Receive`, `DecodeQuery`,
    /// `CheckContentType`, `ReadBody`, `Context`, `Execute`, `Stream`),
    /// restated as a table, for every `(Stage, Event)` pair.
    #[test]
    fn transition_agrees_with_the_model_on_every_pair() {
        use Event as E;
        use Stage as S;
        let spec = |s: Stage, e: Event| -> Option<Stage> {
            let done = |r| Some(S::Done(r));
            let reject = |f| done(Reply::Rejected(f));
            match (s, e) {
                // Receive
                (S::Received(m), E::Negotiated(n)) => {
                    let delivery = match n {
                        Negotiation::Page if m == MethodKind::Safe => return done(Reply::Page),
                        Negotiation::Page => return None,
                        Negotiation::NotAcceptable => return reject(Failure::NotAcceptable),
                        Negotiation::Format(f) => Delivery::Single(f),
                        Negotiation::EventStream => Delivery::EventStream,
                        Negotiation::Multipart => Delivery::Multipart,
                    };
                    match m {
                        MethodKind::Safe => Some(S::DecodingQuery(delivery)),
                        MethodKind::Post => Some(S::CheckingContentType(delivery)),
                        MethodKind::Other => reject(Failure::MethodNotAllowed),
                    }
                }
                // DecodeQuery
                (S::DecodingQuery(f), E::QueryDecoded(sel)) => match sel {
                    Selection::Query => Some(S::Decoded(f)),
                    Selection::Mutation => reject(Failure::MutationOverGet),
                    Selection::Failed(x) => reject(x),
                },
                // CheckContentType
                (S::CheckingContentType(f), E::ContentType(ok)) => {
                    if ok {
                        Some(S::ReadingBody(f))
                    } else {
                        reject(Failure::UnsupportedMediaType)
                    }
                }
                // ReadBody
                (S::ReadingBody(f), E::BodyDecoded(r)) => match r {
                    Ok(()) => Some(S::Decoded(f)),
                    Err(x) => reject(x),
                },
                // Context
                (S::Decoded(f), E::Context(ok)) => {
                    if ok {
                        Some(S::Executing(f))
                    } else {
                        done(Reply::Hook)
                    }
                }
                // Execute
                (S::Executing(Delivery::Single(format)), E::Executed(outcome)) => {
                    done(Reply::Executed { format, outcome })
                }
                // Stream
                (S::Executing(_), E::Refused) => reject(Failure::MutationOverGet),
                (S::Executing(Delivery::EventStream), E::Streamed) => done(Reply::EventStream),
                // Multipart: the payload stream, or a request error as one
                // GraphQL response.
                (S::Executing(Delivery::Multipart), E::Streamed) => done(Reply::Multipart),
                (S::Executing(Delivery::Multipart), E::Executed(outcome))
                    if outcome != Outcome::Data =>
                {
                    done(Reply::Executed {
                        format: Gql,
                        outcome,
                    })
                }
                _ => None,
            }
        };
        let mut defined = 0;
        for s in stages() {
            for e in events() {
                assert_eq!(transition(s, e), spec(s, e), "{s:?} {e:?}");
                defined += usize::from(spec(s, e).is_some());
            }
        }
        assert_eq!(stages().len(), 41);
        assert_eq!(events().len(), 31);
        assert_eq!(
            defined,
            5 * 3 + 1 + 2 * (8 + 2 + 7 + 2 + 5) + (8 + 2 + 7 + 2 + 2) + (8 + 2 + 7 + 2 + 5)
        );
    }

    /// `Respond` and `CacheOf` in `spec/HttpRequest.tla`: status, media
    /// type, `Allow` and `Cache-Control` for every reply.
    #[test]
    fn reply_table_agrees_with_the_model() {
        use Outcome::{
            Data, PersistedNotInList as NotInList, PersistedRetry as Retry, RequestError,
        };
        use StatusCode as C;
        type Row = (
            Reply,
            Option<C>,
            Option<ResponseFormat>,
            Option<&'static str>,
            Option<&'static str>,
        );
        const NC: Option<&str> = Some(PERSISTED_ERROR_CACHE_CONTROL);
        #[rustfmt::skip]
        let rows: [Row; 18] = [
            (Reply::Page,                                    Some(C::OK),                     None,      None, None),
            (Reply::EventStream,                             Some(C::OK),                     None,      None, None),
            (Reply::Multipart,                               Some(C::OK),                     None,      None, None),
            (Reply::Hook,                                    None,                            None,      None, None),
            (Reply::Rejected(Failure::NotAcceptable),        Some(C::NOT_ACCEPTABLE),         Some(Json), None, None),
            (Reply::Rejected(Failure::MethodNotAllowed),     Some(C::METHOD_NOT_ALLOWED),     Some(Gql), Some("GET, HEAD, POST"), None),
            (Reply::Rejected(Failure::MutationOverGet),      Some(C::METHOD_NOT_ALLOWED),     Some(Gql), Some("POST"), None),
            (Reply::Rejected(Failure::UnsupportedMediaType), Some(C::UNSUPPORTED_MEDIA_TYPE), Some(Gql), None, None),
            (Reply::Rejected(Failure::PayloadTooLarge),      Some(C::PAYLOAD_TOO_LARGE),      Some(Gql), None, None),
            (Reply::Rejected(Failure::BadRequest),           Some(C::BAD_REQUEST),            Some(Gql), None, None),
            // Every 2xx GraphQL body is in the negotiated type, every
            // other one in application/graphql-response+json (but 406).
            (Reply::Executed { format: Gql,  outcome: Data },         Some(C::OK),          Some(Gql),  None, None),
            (Reply::Executed { format: Gql,  outcome: RequestError }, Some(C::BAD_REQUEST), Some(Gql),  None, None),
            (Reply::Executed { format: Gql,  outcome: Retry },        Some(C::OK),          Some(Gql),  None, NC),
            (Reply::Executed { format: Gql,  outcome: NotInList },    Some(C::BAD_REQUEST), Some(Gql),  None, NC),
            (Reply::Executed { format: Json, outcome: Data },         Some(C::OK),          Some(Json), None, None),
            (Reply::Executed { format: Json, outcome: RequestError }, Some(C::BAD_REQUEST), Some(Gql),  None, None),
            (Reply::Executed { format: Json, outcome: Retry },        Some(C::OK),          Some(Json), None, NC),
            (Reply::Executed { format: Json, outcome: NotInList },    Some(C::BAD_REQUEST), Some(Gql),  None, NC),
        ];
        for (reply, status, format, allow, cache) in rows {
            assert_eq!(reply.status(), status, "{reply:?}");
            assert_eq!(reply.format(), format, "{reply:?}");
            assert_eq!(reply.allow(), allow, "{reply:?}");
            assert_eq!(reply.cache_control(), cache, "{reply:?}");
        }
        assert_eq!(replies().len(), rows.len());
    }

    /// `Outcome::of` classifies a response by its errors exactly as PR
    /// #53's three scans did (`data` wins; any retry code, then any
    /// not-in-list code), for every sequence of up to three error codes.
    #[test]
    fn outcome_agrees_with_the_three_scans_on_every_error_sequence() {
        use artemis_core::{
            GraphQLError, PERSISTED_QUERY_NOT_FOUND_CODE, PERSISTED_QUERY_NOT_IN_LIST_CODE,
            PERSISTED_QUERY_NOT_SUPPORTED_CODE, Value,
        };
        let codes = [
            None,
            Some("OTHER"),
            Some(PERSISTED_QUERY_NOT_FOUND_CODE),
            Some(PERSISTED_QUERY_NOT_SUPPORTED_CODE),
            Some(PERSISTED_QUERY_NOT_IN_LIST_CODE),
        ];
        let error = |code: Option<&str>| {
            let mut e = GraphQLError::new("e");
            if let Some(code) = code {
                e.extensions
                    .insert("code".to_owned(), Value::String(code.to_owned()));
            }
            e
        };
        let mut sequences: Vec<Vec<Option<&str>>> = vec![vec![]];
        for len in 1..=3 {
            let mut next = Vec::new();
            for seq in sequences.iter().filter(|s| s.len() == len - 1) {
                for c in codes {
                    let mut s = seq.clone();
                    s.push(c);
                    next.push(s);
                }
            }
            sequences.extend(next);
        }
        for seq in &sequences {
            for has_data in [false, true] {
                let mut response =
                    artemis_server::Response::from_errors(seq.iter().map(|c| error(*c)).collect());
                if has_data {
                    response.data = Some(Value::Null);
                }
                let any = |set: &[&str]| {
                    !has_data && seq.iter().any(|c| c.is_some_and(|c| set.contains(&c)))
                };
                let retry = any(&[
                    PERSISTED_QUERY_NOT_FOUND_CODE,
                    PERSISTED_QUERY_NOT_SUPPORTED_CODE,
                ]);
                let no_cache = any(&[
                    PERSISTED_QUERY_NOT_FOUND_CODE,
                    PERSISTED_QUERY_NOT_SUPPORTED_CODE,
                    PERSISTED_QUERY_NOT_IN_LIST_CODE,
                ]);
                let reply = Reply::Executed {
                    format: Json,
                    outcome: Outcome::of(&response),
                };
                let status = if retry {
                    StatusCode::OK
                } else {
                    Json.status_for(has_data)
                };
                assert_eq!(reply.status(), Some(status), "{seq:?} {has_data}");
                assert_eq!(
                    reply.cache_control().is_some(),
                    no_cache,
                    "{seq:?} {has_data}"
                );
            }
        }
        assert_eq!(sequences.len(), 1 + 5 + 25 + 125);
    }

    /// `Decide` in `spec/Negotiation.tla` for every row: each of the seven
    /// ranges unlisted or listed with one of three qualities, an unrelated
    /// range or not, page candidate or not, event streams on or not,
    /// multipart on or not. The header is built for real, in two orders,
    /// and run through `negotiate`.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn negotiation_agrees_with_the_model() {
        const Q: [i8; 4] = [-1, 0, 1, 2];
        // The model's qualities 0 < 1 < 2 as real q-values.
        let qv = |q: i8| ["0", "0.5", "1"][usize::try_from(q).unwrap()];
        let spec = |r: [i8; 7], other: bool, candidate: bool, sse_on: bool, mixed_on: bool| {
            let [gql_r, json_r, app_r, any_r, html_r, sse_r, mixed_r] = r;
            let m = |exact: i8, top: i8| -> (i8, u8) {
                if exact >= 0 {
                    (exact, 3)
                } else if top >= 0 {
                    (top, 2)
                } else if any_r >= 0 {
                    (any_r, 1)
                } else {
                    (0, 0)
                }
            };
            let (gql, json) = (m(gql_r, app_r), m(json_r, app_r));
            let seen_any = r.iter().any(|&q| q >= 0) || other;
            // Only an exact `text/event-stream` (`multipart/mixed`) range
            // selects the stream (the multipart response).
            let sse = if sse_on { sse_r.max(0) } else { 0 };
            let mixed = if mixed_on { mixed_r.max(0) } else { 0 };
            let page = candidate
                && html_r > 0
                && html_r >= gql.0
                && html_r >= json.0
                && html_r >= sse
                && html_r >= mixed;
            let stream = sse > 0 && sse >= gql.0 && sse >= json.0 && sse >= mixed;
            let multipart = mixed > 0 && mixed >= gql.0 && mixed >= json.0;
            let format = if !seen_any {
                Some(Json)
            } else if gql.0 == 0 && json.0 == 0 {
                None
            } else if gql > json {
                Some(Gql)
            } else if json > gql {
                Some(Json)
            } else if gql.1 == 3 {
                Some(Gql)
            } else {
                Some(Json)
            };
            if page {
                Negotiation::Page
            } else if stream {
                Negotiation::EventStream
            } else if multipart {
                Negotiation::Multipart
            } else {
                format.map_or(Negotiation::NotAcceptable, Negotiation::Format)
            }
        };
        let names = [
            "application/graphql-response+json",
            "application/json",
            "application/*",
            "*/*",
            "text/html",
            "text/event-stream",
            "multipart/mixed",
        ];
        let mut rows = 0;
        let mut ranges: Vec<String> = Vec::with_capacity(8);
        for code in 0..4usize.pow(7) {
            let mut r = [0i8; 7];
            let mut c = code;
            for slot in &mut r {
                *slot = Q[c % 4];
                c /= 4;
            }
            for other in [false, true] {
                ranges.clear();
                ranges.extend(
                    names
                        .iter()
                        .zip(r)
                        .filter(|(_, q)| *q >= 0)
                        .map(|(n, q)| format!("{n};q={}", qv(q))),
                );
                if other {
                    ranges.push("application/xml".to_owned());
                }
                for flags in 0..8u8 {
                    let (candidate, sse_on, mixed_on) =
                        (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
                    let expected = spec(r, other, candidate, sse_on, mixed_on);
                    for order in [false, true] {
                        if order {
                            ranges.reverse();
                        }
                        let mut headers = HeaderMap::new();
                        if !ranges.is_empty() {
                            headers.insert(ACCEPT, ranges.join(", ").parse().unwrap());
                        }
                        assert_eq!(
                            negotiate(&headers, candidate, sse_on, mixed_on),
                            expected,
                            "{ranges:?} candidate={candidate} sse={sse_on} multipart={mixed_on}"
                        );
                    }
                    rows += 1;
                }
            }
        }
        assert_eq!(rows, 2 * 4usize.pow(7) * 8);
    }

    fn negotiate_strs(accept: &[&str], candidate: bool) -> Negotiation {
        let mut headers = HeaderMap::new();
        for a in accept {
            headers.append(ACCEPT, a.parse().unwrap());
        }
        negotiate(&headers, candidate, true, true)
    }

    /// Header syntax the model abstracts away: several headers, parameters,
    /// case, charsets, malformed ranges and q-values.
    #[test]
    fn negotiation_parses_headers() {
        use Negotiation::{EventStream as Sse, Format as F, Multipart, NotAcceptable as No, Page};
        for (accept, expected) in [
            (&[][..], F(Json)),
            (&[""], F(Json)),
            (
                &[
                    "application/json",
                    "application/graphql-response+json;q=0.5",
                ],
                F(Json),
            ),
            (&["APPLICATION/JSON; Charset=UTF-8"], F(Json)),
            (&["application/json; charset=latin1"], No),
            (&["application/json;charset=latin1, */*"], F(Gql)),
            (&["application/json;q=2"], No),
            (&["application/json;q=1.0"], F(Json)),
            (&["application/json;q=0.0001"], No),
            (&["garbage, application/json"], F(Json)),
            (&["application/xml, text/*"], No),
            (&["application/json; version=2"], F(Json)),
            (&["application/json;q=0, application/json"], No),
            (&["text/html"], Page),
            (&["text/*"], No),
            (&["text/html;q=0, application/json"], F(Json)),
            (
                &["text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"],
                Page,
            ),
            (&["text/event-stream"], Sse),
            (&["Text/Event-Stream; charset=utf-8"], Sse),
            (&["text/event-stream; charset=latin1"], No),
            (&["text/event-stream", "application/json"], Sse),
            (&["text/event-stream;q=0.5, application/json"], F(Json)),
            (&["text/event-stream;q=0, */*"], F(Json)),
            (&["text/*"], No),
            (&["text/event-stream, text/html"], Page),
            (&["multipart/mixed"], Multipart),
            (
                &["multipart/mixed;deferSpec=20220824, application/json"],
                Multipart,
            ),
            (&["multipart/mixed;q=0.5, application/json"], F(Json)),
            (&["multipart/*, */*"], F(Json)),
            (&["Multipart/Mixed; charset=utf-8"], Multipart),
            (
                &["multipart/mixed; charset=latin1, application/json"],
                F(Json),
            ),
            (&["multipart/mixed, text/event-stream"], Sse),
            (&["multipart/mixed, text/event-stream;q=0.5"], Multipart),
        ] {
            assert_eq!(negotiate_strs(accept, true), expected, "{accept:?}");
        }
        assert_eq!(negotiate_strs(&["text/html"], false), No);
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, "text/event-stream".parse().unwrap());
        assert_eq!(negotiate(&headers, false, false, false), No);
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, "multipart/mixed".parse().unwrap());
        assert_eq!(negotiate(&headers, false, true, false), No);
    }

    #[test]
    fn common_accept_values_scan_as_listed() {
        for (value, listed) in COMMON_ACCEPT {
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT, http::HeaderValue::from_static(value));
            assert_eq!(scan_ranges(&headers), listed, "{value}");
            assert_eq!(scan_accept(&headers), listed, "{value}");
            // Twice (or with a second header) it is not the listed value:
            // the full scan decides.
            headers.append(ACCEPT, http::HeaderValue::from_static("text/html;q=0.5"));
            assert_eq!(scan_accept(&headers), scan_ranges(&headers), "{value}");
        }
        // Not byte for byte (case, spacing): the full scan decides.
        for value in ["Application/JSON", "application/json ", "*/*;q=0.8"] {
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT, http::HeaderValue::from_static(value));
            assert_eq!(scan_accept(&headers), scan_ranges(&headers), "{value}");
        }
    }

    #[test]
    fn qvalues() {
        assert_eq!(parse_q("1"), Some(1000));
        assert_eq!(parse_q("1.000"), Some(1000));
        assert_eq!(parse_q("1."), Some(1000));
        assert_eq!(parse_q("0.5"), Some(500));
        assert_eq!(parse_q("0.123"), Some(123));
        assert_eq!(parse_q("0"), Some(0));
        assert_eq!(parse_q("1.5"), None);
        assert_eq!(parse_q("0.1234"), None);
        assert_eq!(parse_q(".5"), None);
        assert_eq!(parse_q("x"), None);
    }
}
