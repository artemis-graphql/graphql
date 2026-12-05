//! [`GraphQLRejection`]: a GraphQL-over-HTTP request that could not be
//! turned into a GraphQL request.

use std::fmt;

use artemis_core::GraphQLError;
use artemis_server::Response as GraphQLResponseBody;
use axum::response::{IntoResponse, Response};
use http::header::{ALLOW, CONTENT_TYPE};
use http::{HeaderValue, StatusCode};

use crate::format::ResponseFormat;

/// A request rejected before execution: not a well-formed GraphQL-over-HTTP
/// request (`400`), a mutation over GET or an unsupported method (`405`),
/// no acceptable response media type (`406`), a body over the size limit
/// (`413`), or an unsupported `Content-Type` (`415`).
///
/// Its response is a GraphQL response holding one error,
/// `{"errors":[{"message":"…"}]}`, encoded as the negotiated media type
/// (or `application/json` when negotiation itself failed).
#[derive(Debug, Clone)]
pub struct GraphQLRejection {
    status: StatusCode,
    message: String,
    format: ResponseFormat,
    allow: Option<&'static str>,
}

impl GraphQLRejection {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            format: ResponseFormat::Json,
            allow: None,
        }
    }

    pub(crate) fn not_acceptable() -> Self {
        Self::new(
            StatusCode::NOT_ACCEPTABLE,
            "none of the media types in the Accept header is supported; accept \
             application/graphql-response+json or application/json",
        )
    }

    pub(crate) fn method_not_allowed(message: impl Into<String>, allow: &'static str) -> Self {
        let mut r = Self::new(StatusCode::METHOD_NOT_ALLOWED, message);
        r.allow = Some(allow);
        r
    }

    pub(crate) fn payload_too_large(limit: usize) -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("request body exceeds the limit of {limit} bytes"),
        )
    }

    pub(crate) const fn with_format(mut self, format: ResponseFormat) -> Self {
        self.format = format;
        self
    }

    /// The HTTP status code.
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    /// The error message sent to the client.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The media type the rejection is encoded as.
    pub const fn format(&self) -> ResponseFormat {
        self.format
    }

    /// The GraphQL response body.
    pub fn body(&self) -> String {
        GraphQLResponseBody::from_errors(vec![GraphQLError::new(self.message.clone())])
            .to_json_string()
    }
}

impl fmt::Display for GraphQLRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.status, self.message)
    }
}

impl std::error::Error for GraphQLRejection {}

impl IntoResponse for GraphQLRejection {
    fn into_response(self) -> Response {
        let mut response = (self.status, self.body()).into_response();
        let headers = response.headers_mut();
        headers.insert(CONTENT_TYPE, self.format.header_value());
        if let Some(allow) = self.allow {
            headers.insert(ALLOW, HeaderValue::from_static(allow));
        }
        response
    }
}
