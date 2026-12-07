//! [`GraphQLResponse`]: an executed GraphQL response encoded for HTTP.

use artemis_core::{
    PERSISTED_QUERY_NOT_FOUND_CODE, PERSISTED_QUERY_NOT_IN_LIST_CODE,
    PERSISTED_QUERY_NOT_SUPPORTED_CODE, Value,
};
use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::{Bytes, BytesMut};
use http::HeaderValue;
use http::header::{CACHE_CONTROL, CONTENT_TYPE};
use http_body_util::Full;

use crate::format::ResponseFormat;
use crate::lifecycle::Reply;

/// `Cache-Control` header attached to uncacheable persisted-query miss /
/// unsupported responses (matching Apollo Server and Apollo Router).
const PERSISTED_ERROR_CACHE_CONTROL: &str = "private, no-cache, must-revalidate";

/// Single-pass classification of persisted-operation error responses for HTTP
/// status and `Cache-Control` handling.
#[derive(Clone, Copy)]
enum PersistedErrorKind {
    None,
    ApqNegotiation,
    NotInList,
}

#[inline]
fn classify_persisted_error(response: &artemis_server::Response) -> PersistedErrorKind {
    if response.data.is_some() {
        return PersistedErrorKind::None;
    }
    let mut kind = PersistedErrorKind::None;
    for e in &response.errors {
        match e.extensions.get("code").and_then(Value::as_str) {
            Some(PERSISTED_QUERY_NOT_FOUND_CODE | PERSISTED_QUERY_NOT_SUPPORTED_CODE) => {
                return PersistedErrorKind::ApqNegotiation;
            }
            Some(PERSISTED_QUERY_NOT_IN_LIST_CODE) => {
                kind = PersistedErrorKind::NotInList;
            }
            _ => {}
        }
    }
    kind
}

/// `true` when `response` is an APQ negotiation error (`PERSISTED_QUERY_NOT_FOUND`
/// or `PERSISTED_QUERY_NOT_SUPPORTED`), which Apollo Server and Apollo Router
/// send with HTTP `200 OK` so proxies and client network layers do not mask the
/// retry/fallback signal.
#[inline]
pub(crate) fn is_apq_negotiation_error(response: &artemis_server::Response) -> bool {
    matches!(
        classify_persisted_error(response),
        PersistedErrorKind::ApqNegotiation
    )
}

/// A GraphQL response ready to be sent: the [`artemis_server::Response`]
/// plus the negotiated [`ResponseFormat`]. The status code is
/// [`ResponseFormat::status_for`]; a `200` is labelled with the negotiated
/// media type and a request error (no `data`, `400`) with
/// `application/graphql-response+json` (GraphQL-over-HTTP draft §5.1).
///
/// The body is encoded with `artemis-core`'s JSON serializer
/// ([`artemis_server::Response::to_json_string`]).
#[derive(Debug)]
pub struct GraphQLResponse {
    /// The executed GraphQL response.
    pub response: artemis_server::Response,
    /// The media type to encode it as.
    pub format: ResponseFormat,
}

impl GraphQLResponse {
    /// Pair `response` with the media type to send it as.
    pub const fn new(response: artemis_server::Response, format: ResponseFormat) -> Self {
        Self { response, format }
    }

    /// The HTTP status code this response is sent with.
    pub fn status(&self) -> http::StatusCode {
        if is_apq_negotiation_error(&self.response) {
            return http::StatusCode::OK;
        }
        self.format.status_for(self.response.data.is_some())
    }

    /// The media type the body is labelled with: [`GraphQLResponse::format`]
    /// for a `200` (including APQ negotiation errors),
    /// `application/graphql-response+json` for a `400` request error.
    pub fn content_format(&self) -> ResponseFormat {
        let is_2xx = self.response.data.is_some() || is_apq_negotiation_error(&self.response);
        let reply = Reply::Executed {
            format: self.format,
            has_data: is_2xx,
        };
        reply.format().unwrap_or(self.format)
    }
}

impl IntoResponse for GraphQLResponse {
    fn into_response(self) -> Response {
        let kind = classify_persisted_error(&self.response);
        let is_apq_200 = matches!(kind, PersistedErrorKind::ApqNegotiation);
        let is_2xx = self.response.data.is_some() || is_apq_200;
        let status = if is_apq_200 {
            http::StatusCode::OK
        } else {
            self.format.status_for(self.response.data.is_some())
        };
        let format = Reply::Executed {
            format: self.format,
            has_data: is_2xx,
        }
        .format()
        .unwrap_or(self.format);
        let no_cache = !matches!(kind, PersistedErrorKind::None);
        let mut buf = BytesMut::with_capacity(self.response.json_size_hint());
        self.response
            .write_json_bytes(|chunk| buf.extend_from_slice(chunk));
        let mut resp = json_response_bytes(status, format, buf.freeze());
        if no_cache {
            resp.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static(PERSISTED_ERROR_CACHE_CONTROL),
            );
        }
        resp
    }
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
