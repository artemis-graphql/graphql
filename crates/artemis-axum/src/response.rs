//! [`GraphQLResponse`]: an executed GraphQL response encoded for HTTP.

use axum::response::{IntoResponse, Response};
use http::header::CONTENT_TYPE;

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
        let status = self.status();
        let content = self.content_format();
        let mut response = (status, self.response.to_json_string()).into_response();
        response
            .headers_mut()
            .insert(CONTENT_TYPE, content.header_value());
        response
    }
}
