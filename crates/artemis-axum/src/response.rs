//! [`GraphQLResponse`]: an executed GraphQL response encoded for HTTP.

use axum::response::{IntoResponse, Response};
use http::header::CONTENT_TYPE;

use crate::format::ResponseFormat;

/// A GraphQL response ready to be sent: the [`artemis_server::Response`]
/// plus the negotiated [`ResponseFormat`], which decides the status code
/// (see [`ResponseFormat::status_for`]).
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
}

impl IntoResponse for GraphQLResponse {
    fn into_response(self) -> Response {
        let status = self.status();
        let mut response = (status, self.response.to_json_string()).into_response();
        response
            .headers_mut()
            .insert(CONTENT_TYPE, self.format.header_value());
        response
    }
}
