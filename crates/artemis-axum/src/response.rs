//! [`GraphQLResponse`]: an executed GraphQL response encoded for HTTP.

use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue};
use http_body_util::Full;

use crate::format::ResponseFormat;
use crate::lifecycle::{Delivery, Event, Failure, Reply, Stage};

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
#[non_exhaustive]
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

    /// The lifecycle's final reply for this response, derived directly from
    /// `(&self.response, self.format)`.
    fn reply(&self) -> Reply {
        match Stage::Executing(Delivery::Single(self.format)).on(Event::of_response(&self.response))
        {
            Stage::Done(reply) => reply,
            stage => unreachable!("after execution: {stage:?}"),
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
            // Refusal of a GET's mutation (decode-time in
            // `GraphQLRequest::execute` or execution-time by the server):
            // always answered with the transport's canonical 405 rejection.
            Reply::Rejected(Failure::MutationOverGet) => {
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
    let mut buf = Vec::with_capacity(response.json_size_hint());
    response.write_json_bytes(|chunk| buf.extend_from_slice(chunk));
    let allow = reply.allow();
    let cache = reply.cache_control();
    let header_cap = 1 + usize::from(allow.is_some()) + usize::from(cache.is_some());
    let mut resp = json_response_bytes(
        status,
        format,
        Bytes::from(buf.into_boxed_slice()),
        header_cap,
    );
    if let Some(allow) = allow {
        resp.headers_mut()
            .insert(ALLOW, HeaderValue::from_static(allow));
    }
    if let Some(cache) = cache {
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    }
    resp
}

/// A response with `body` as its content, labelled `format`: the encoded
/// JSON is handed to the body without a copy, and the only header set is
/// `Content-Type` (HTTP servers derive `Content-Length` from the body's
/// exact size).
pub(crate) fn json_response_bytes(
    status: http::StatusCode,
    format: ResponseFormat,
    body: Bytes,
    header_cap: usize,
) -> Response {
    let mut response = Response::new(Body::new(Full::new(body)));
    *response.status_mut() = status;
    let mut headers = HeaderMap::with_capacity(header_cap);
    headers.insert(CONTENT_TYPE, format.header_value());
    *response.headers_mut() = headers;
    response
}

#[cfg(test)]
mod tests {
    use artemis_core::{
        GraphQLError, OPERATION_NOT_ALLOWED_CODE, PERSISTED_QUERY_NOT_FOUND_CODE,
        PERSISTED_QUERY_NOT_IN_LIST_CODE, Value,
    };
    use http::StatusCode;
    use http::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE};

    use super::*;
    use crate::lifecycle::PERSISTED_ERROR_CACHE_CONTROL;

    /// Pins `GraphQLResponse::status`, `content_format`, and `IntoResponse`
    /// to `spec/ExtractorResponse.tla` for every `(respKind, respFormat)` pair.
    #[test]
    fn response_reply_table_matches_model() {
        let with_code =
            |code: &str| GraphQLError::new("err").with_extension("code", Value::from(code));
        let cases = [
            (
                "data",
                artemis_server::Response::new(Some(Value::Null), Vec::new()),
                StatusCode::OK,
                true,
                None,
                None,
            ),
            (
                "requestError",
                artemis_server::Response::from_errors(vec![GraphQLError::new("bad")]),
                StatusCode::BAD_REQUEST,
                false,
                None,
                None,
            ),
            (
                "apqRetry",
                artemis_server::Response::from_errors(vec![with_code(
                    PERSISTED_QUERY_NOT_FOUND_CODE,
                )]),
                StatusCode::OK,
                true,
                None,
                Some(PERSISTED_ERROR_CACHE_CONTROL),
            ),
            (
                "notInList",
                artemis_server::Response::from_errors(vec![with_code(
                    PERSISTED_QUERY_NOT_IN_LIST_CODE,
                )]),
                StatusCode::BAD_REQUEST,
                false,
                None,
                Some(PERSISTED_ERROR_CACHE_CONTROL),
            ),
            (
                "opNotAllowed",
                artemis_server::Response::from_errors(vec![with_code(OPERATION_NOT_ALLOWED_CODE)]),
                StatusCode::METHOD_NOT_ALLOWED,
                false,
                Some("POST"),
                None,
            ),
        ];

        for format in [ResponseFormat::Json, ResponseFormat::GraphQLResponseJson] {
            for (name, body, expected_status, keeps_format, expected_allow, expected_cache) in
                &cases
            {
                let expected_format = if *keeps_format {
                    format
                } else {
                    ResponseFormat::GraphQLResponseJson
                };
                let gql = GraphQLResponse::new(body.clone(), format);
                assert_eq!(gql.status(), *expected_status, "{name} {format:?}");
                assert_eq!(gql.content_format(), expected_format, "{name} {format:?}");

                // Re-wrapping is an identity for every response kind.
                let rebuilt = GraphQLResponse::new(gql.response, gql.format);
                assert_eq!(rebuilt.status(), *expected_status, "rewrap {name}");
                assert_eq!(rebuilt.content_format(), expected_format, "rewrap {name}");

                let http = rebuilt.into_response();
                assert_eq!(http.status(), *expected_status, "http {name} {format:?}");
                assert_eq!(
                    http.headers().get(CONTENT_TYPE).unwrap(),
                    expected_format.header_value(),
                    "ct {name} {format:?}"
                );
                assert_eq!(
                    http.headers().get(ALLOW).and_then(|v| v.to_str().ok()),
                    *expected_allow,
                    "allow {name} {format:?}"
                );
                assert_eq!(
                    http.headers()
                        .get(CACHE_CONTROL)
                        .and_then(|v| v.to_str().ok()),
                    *expected_cache,
                    "cache {name} {format:?}"
                );
            }
        }
    }
}
