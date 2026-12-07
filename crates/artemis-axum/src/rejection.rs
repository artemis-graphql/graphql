//! [`GraphQLRejection`]: a GraphQL-over-HTTP request that could not be
//! turned into a GraphQL request.

use std::fmt;

use artemis_core::GraphQLError;
use artemis_server::Response as GraphQLResponseBody;
use axum::response::{IntoResponse, Response};
use http::header::ALLOW;
use http::{HeaderValue, StatusCode};

use crate::format::ResponseFormat;
use crate::lifecycle::{Failure, Reply};
use crate::response::json_response;

/// A request rejected before execution: not a well-formed GraphQL-over-HTTP
/// request (`400`), a mutation over GET or an unsupported method (`405`),
/// no acceptable response media type (`406`), a body over the size limit
/// (`413`), or an unsupported `Content-Type` (`415`).
///
/// Its response is a GraphQL response holding one error,
/// `{"errors":[{"message":"…"}]}`. It is a GraphQL request error result, so
/// it is labelled `application/graphql-response+json` whatever the client
/// negotiated (GraphQL-over-HTTP draft §5.1: legacy `application/json`
/// clients get `application/json` only for 2xx responses), except a `406`,
/// which is labelled `application/json`.
#[derive(Debug, Clone)]
pub struct GraphQLRejection {
    failure: Failure,
    message: String,
}

impl GraphQLRejection {
    pub(crate) fn new(failure: Failure, message: impl Into<String>) -> Self {
        Self {
            failure,
            message: message.into(),
        }
    }

    pub(crate) fn not_acceptable() -> Self {
        Self::new(
            Failure::NotAcceptable,
            "none of the media types in the Accept header is supported; accept \
             application/graphql-response+json or application/json",
        )
    }

    pub(crate) fn payload_too_large(limit: usize) -> Self {
        Self::new(
            Failure::PayloadTooLarge,
            format!("request body exceeds the limit of {limit} bytes"),
        )
    }

    pub(crate) fn request_timeout() -> Self {
        Self::new(Failure::RequestTimeout, "request body timed out")
    }

    pub(crate) const fn failure(&self) -> Failure {
        self.failure
    }

    /// The HTTP status code.
    pub const fn status(&self) -> StatusCode {
        self.failure.status()
    }

    /// The error message sent to the client.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The media type the rejection is encoded as.
    pub const fn format(&self) -> ResponseFormat {
        self.failure.format()
    }

    /// The GraphQL response body.
    pub fn body(&self) -> String {
        let mut error = GraphQLError::new(self.message.clone());
        if self.failure == Failure::RequestTimeout {
            error = error.with_extension(
                "code",
                artemis_core::Value::from(artemis_core::REQUEST_TIMEOUT_CODE),
            );
        }
        GraphQLResponseBody::from_errors(vec![error]).to_json_string()
    }
}

impl fmt::Display for GraphQLRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.status(), self.message)
    }
}

impl std::error::Error for GraphQLRejection {}

impl IntoResponse for GraphQLRejection {
    fn into_response(self) -> Response {
        let mut response = json_response(self.status(), self.format(), self.body());
        if let Some(allow) = Reply::Rejected(self.failure).allow() {
            response
                .headers_mut()
                .insert(ALLOW, HeaderValue::from_static(allow));
        }
        response
    }
}
