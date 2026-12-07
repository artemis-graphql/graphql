//! [`GraphQLResponse`]: an executed GraphQL response encoded for HTTP.

use artemis_core::GraphQLError;
use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::{Bytes, BytesMut};
use http::HeaderValue;
use http::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE};
use http_body_util::Full;

use crate::format::ResponseFormat;
use crate::lifecycle::{Delivery, Event, Failure, Reply, Stage};
use crate::rejection::GraphQLRejection;

/// A GraphQL response ready to be sent: the [`artemis_server::Response`]
/// plus the negotiated [`ResponseFormat`]. What is sent is the request
/// lifecycle's reply table (`src/lifecycle.rs`, `spec/HttpRequest.tla`):
/// a result with `data` is `200` in the negotiated media type, a request
/// error `400` in `application/graphql-response+json` (GraphQL-over-HTTP
/// draft §5.1, §5.4); an APQ retry signal (`PERSISTED_QUERY_NOT_FOUND`,
/// `PERSISTED_QUERY_NOT_SUPPORTED`) is `200` in the negotiated media type
/// and a trusted-store miss (`PERSISTED_QUERY_NOT_IN_LIST`) `400`, both
/// with `Cache-Control: private, no-cache, must-revalidate`, as Apollo
/// Server and Apollo Router send them. A GET's mutation is refused with
/// `405` and `Allow: POST`: by [`crate::GraphQLRequest::execute`] when it
/// looks a persisted operation up, and for a response that is the server's
/// refusal by the request's operation types
/// ([`artemis_server::OPERATION_NOT_ALLOWED_CODE`] without `data`, which
/// `artemis-axum` asks for on GET and HEAD only): the same status, headers
/// and body as the transport's own check.
///
/// The body is encoded with `artemis-core`'s JSON serializer
/// ([`artemis_server::Response::to_json_string`]).
#[derive(Debug)]
pub struct GraphQLResponse {
    /// The executed GraphQL response.
    pub response: artemis_server::Response,
    /// The media type to encode it as.
    pub format: ResponseFormat,
    /// Set when the request was refused rather than executed; `response`
    /// then holds the refusal's error.
    refused: Option<Failure>,
}

impl GraphQLResponse {
    /// Pair `response` with the media type to send it as.
    pub const fn new(response: artemis_server::Response, format: ResponseFormat) -> Self {
        Self {
            response,
            format,
            refused: None,
        }
    }

    /// A request refused before execution, answered like the rejection.
    pub(crate) fn refused(rejection: &GraphQLRejection, format: ResponseFormat) -> Self {
        Self {
            response: artemis_server::Response::from_errors(vec![GraphQLError::new(
                rejection.message(),
            )]),
            format,
            refused: Some(rejection.failure()),
        }
    }

    /// The lifecycle's final reply for this response.
    fn reply(&self) -> Reply {
        match self.refused {
            Some(failure) => Reply::Rejected(failure),
            None => match Stage::Executing(Delivery::Single(self.format))
                .on(Event::of_response(&self.response))
            {
                Stage::Done(reply) => reply,
                stage => unreachable!("after execution: {stage:?}"),
            },
        }
    }

    /// The HTTP status code this response is sent with.
    pub fn status(&self) -> http::StatusCode {
        self.reply().status().unwrap_or(http::StatusCode::OK)
    }

    /// The media type the body is labelled with: [`GraphQLResponse::format`]
    /// for a `200` (including APQ retry signals),
    /// `application/graphql-response+json` otherwise.
    pub fn content_format(&self) -> ResponseFormat {
        self.reply().format().unwrap_or(self.format)
    }
}

impl IntoResponse for GraphQLResponse {
    fn into_response(self) -> Response {
        match self.reply() {
            // The server's refusal of a GET's mutation: the transport's own
            // rejection, body included.
            Reply::Rejected(Failure::MutationOverGet) if self.refused.is_none() => {
                crate::extract::mutation_over_get().into_response()
            }
            reply => reply_response(reply, &self.response),
        }
    }
}

/// Encode `response` as `reply` says: status, media type, `Allow` and
/// `Cache-Control` all come from the reply table, the one route from an
/// executed (or refused) request to its HTTP response.
pub(crate) fn reply_response(reply: Reply, response: &artemis_server::Response) -> Response {
    let (Some(status), Some(format)) = (reply.status(), reply.format()) else {
        unreachable!("not a GraphQL body: {reply:?}")
    };
    let mut buf = BytesMut::with_capacity(response.json_size_hint());
    response.write_json_bytes(|chunk| buf.extend_from_slice(chunk));
    let mut resp = json_response_bytes(status, format, buf.freeze());
    if let Some(allow) = reply.allow() {
        resp.headers_mut()
            .insert(ALLOW, HeaderValue::from_static(allow));
    }
    if let Some(cache) = reply.cache_control() {
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    }
    resp
}

/// A response with `body` as its content, labelled `format`: the encoded
/// JSON is handed to the body without a copy, and the only header set is
/// `Content-Type` (HTTP servers derive `Content-Length` from the body's
/// exact size).
pub(crate) fn json_response(
    status: http::StatusCode,
    format: ResponseFormat,
    body: String,
) -> Response {
    // An exactly sized buffer becomes a `Bytes` without allocating the
    // shared-ownership header a partly filled one needs.
    let body = Bytes::from(body.into_boxed_str().into_boxed_bytes());
    json_response_bytes(status, format, body)
}

fn json_response_bytes(status: http::StatusCode, format: ResponseFormat, body: Bytes) -> Response {
    let mut response = Response::new(Body::new(Full::new(body)));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, format.header_value());
    response
}
