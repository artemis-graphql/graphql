//! [`GraphQLResponse`]: an executed GraphQL response encoded for HTTP.

use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::{Bytes, BytesMut};
use http::header::CONTENT_TYPE;
use http_body_util::Full;

use crate::format::ResponseFormat;
use crate::lifecycle::Reply;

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
        self.format.status_for(self.response.data.is_some())
    }

    /// The media type the body is labelled with: [`GraphQLResponse::format`]
    /// for a `200`, `application/graphql-response+json` for a request error.
    pub fn content_format(&self) -> ResponseFormat {
        let reply = Reply::Executed {
            format: self.format,
            has_data: self.response.data.is_some(),
        };
        reply.format().unwrap_or(self.format)
    }
}

impl IntoResponse for GraphQLResponse {
    fn into_response(self) -> Response {
        let mut buf = BytesMut::with_capacity(self.response.json_size_hint());
        self.response
            .write_json_bytes(|chunk| buf.extend_from_slice(chunk));
        json_response_bytes(self.status(), self.content_format(), buf.freeze())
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
