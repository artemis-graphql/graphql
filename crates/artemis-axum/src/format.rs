//! Response media types and `Accept` negotiation.

use http::HeaderMap;
use http::header::HeaderValue;

/// `application/graphql-response+json`, the GraphQL-over-HTTP response media
/// type.
pub const GRAPHQL_RESPONSE_JSON: &str = "application/graphql-response+json";
/// `application/json`, the legacy response media type.
pub const APPLICATION_JSON: &str = "application/json";

/// The media type a GraphQL response is encoded as. It decides the status
/// code rules (see [`ResponseFormat::status_for`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResponseFormat {
    /// `application/graphql-response+json`: request errors (the response has
    /// no `data`: unparsable or invalid document, unknown operation, bad
    /// variables) are `400 Bad Request`; a response with `data` is `200`.
    GraphQLResponseJson,
    /// `application/json` (legacy clients): a response with `data` is
    /// `200` in `application/json`; anything else (a request error, a
    /// rejection) is answered as under `application/graphql-response+json`
    /// (draft §5.1).
    Json,
}

impl ResponseFormat {
    /// The `Content-Type` header value for this format (with
    /// `charset=utf-8`).
    pub const fn content_type(self) -> &'static str {
        match self {
            Self::GraphQLResponseJson => "application/graphql-response+json; charset=utf-8",
            Self::Json => "application/json; charset=utf-8",
        }
    }

    pub(crate) const fn header_value(self) -> HeaderValue {
        HeaderValue::from_static(self.content_type())
    }

    /// The media type without parameters.
    pub const fn media_type(self) -> &'static str {
        match self {
            Self::GraphQLResponseJson => GRAPHQL_RESPONSE_JSON,
            Self::Json => APPLICATION_JSON,
        }
    }

    /// The HTTP status for a GraphQL response with (`has_data`) or without
    /// a `data` entry, per the GraphQL-over-HTTP status code rules (draft
    /// §5.4): a result with `data` is `200`; one without is a request error,
    /// which "MUST reply with an appropriate 4xx or 5xx status code" under
    /// either media type: `400`.
    pub const fn status_for(self, has_data: bool) -> http::StatusCode {
        let reply = crate::lifecycle::Reply::Executed {
            format: self,
            outcome: crate::lifecycle::Outcome::from_has_data(has_data),
        };
        match reply.status() {
            Some(status) => status,
            None => unreachable!(),
        }
    }

    /// Negotiate the response format from a request's `Accept` header(s).
    ///
    /// - No `Accept` header (or an empty one): [`ResponseFormat::Json`], for
    ///   legacy clients (the draft lets the server choose, §4.2).
    /// - Otherwise the supported type with the highest `q` wins, matched
    ///   through `*/*` and `application/*` too, the most specific matching
    ///   range deciding a type's `q` (RFC 9110 §12.5.1); ranges with a
    ///   `charset` other than UTF-8, and `q=0`, never match.
    /// - On a tie, the more specific match wins; between two exact matches
    ///   `application/graphql-response+json` is preferred, and between two
    ///   wildcard matches `application/json` (what legacy clients sending
    ///   `*/*` expect).
    ///
    /// Returns `None` when neither type is acceptable (`406 Not
    /// Acceptable`).
    pub fn negotiate(headers: &HeaderMap) -> Option<Self> {
        crate::lifecycle::decide_format(crate::lifecycle::scan_accept(headers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::ACCEPT;

    fn negotiate(accept: &[&str]) -> Option<ResponseFormat> {
        let mut headers = HeaderMap::new();
        for a in accept {
            headers.append(ACCEPT, HeaderValue::from_str(a).unwrap());
        }
        ResponseFormat::negotiate(&headers)
    }

    use ResponseFormat::{GraphQLResponseJson as Gql, Json};

    #[test]
    fn negotiation() {
        assert_eq!(negotiate(&[]), Some(Json));
        assert_eq!(negotiate(&[""]), Some(Json));
        assert_eq!(negotiate(&["application/json"]), Some(Json));
        assert_eq!(negotiate(&["application/graphql-response+json"]), Some(Gql));
        assert_eq!(
            negotiate(&["application/graphql-response+json, application/json;q=0.9"]),
            Some(Gql)
        );
        assert_eq!(
            negotiate(&["application/json, application/graphql-response+json"]),
            Some(Gql)
        );
        assert_eq!(
            negotiate(&[
                "application/json",
                "application/graphql-response+json;q=0.5"
            ]),
            Some(Json)
        );
        assert_eq!(negotiate(&["*/*"]), Some(Json));
        assert_eq!(negotiate(&["application/*"]), Some(Json));
        assert_eq!(
            negotiate(&["*/*;q=0.1, application/graphql-response+json"]),
            Some(Gql)
        );
        assert_eq!(negotiate(&["text/html"]), None);
        assert_eq!(negotiate(&["application/xml, text/*"]), None);
        assert_eq!(negotiate(&["application/json;q=0"]), None);
        assert_eq!(negotiate(&["*/*, application/json;q=0"]), Some(Gql));
        assert_eq!(negotiate(&["APPLICATION/JSON; Charset=UTF-8"]), Some(Json));
        assert_eq!(negotiate(&["application/json; charset=latin1"]), None);
        assert_eq!(
            negotiate(&["application/json;charset=latin1, */*"]),
            Some(Gql)
        );
        assert_eq!(negotiate(&["application/json;q=2"]), None);
        assert_eq!(negotiate(&["garbage, application/json"]), Some(Json));
    }

    #[test]
    fn status_rules() {
        use http::StatusCode;
        assert_eq!(Gql.status_for(false), StatusCode::BAD_REQUEST);
        assert_eq!(Gql.status_for(true), StatusCode::OK);
        assert_eq!(Json.status_for(false), StatusCode::BAD_REQUEST);
        assert_eq!(Json.status_for(true), StatusCode::OK);
    }
}
