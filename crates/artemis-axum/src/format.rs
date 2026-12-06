//! Response media types and `Accept` negotiation.

use http::HeaderMap;
use http::header::{ACCEPT, HeaderValue};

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
    /// `application/json` (legacy): every well-formed GraphQL-over-HTTP
    /// request gets `200 OK`, whatever errors the GraphQL response holds.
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
    /// a `data` entry, per the GraphQL-over-HTTP status code rules.
    pub const fn status_for(self, has_data: bool) -> http::StatusCode {
        match self {
            Self::GraphQLResponseJson if !has_data => http::StatusCode::BAD_REQUEST,
            _ => http::StatusCode::OK,
        }
    }

    /// Negotiate the response format from a request's `Accept` header(s).
    ///
    /// - No `Accept` header (or an empty one): [`ResponseFormat::Json`], as
    ///   the spec asks for legacy clients.
    /// - Otherwise the supported type with the highest `q` wins, matched
    ///   through `*/*` and `application/*` too; ranges with a `charset`
    ///   other than UTF-8, and `q=0`, never match.
    /// - On a tie, the more specific match wins; between two exact matches
    ///   `application/graphql-response+json` is preferred, and between two
    ///   wildcard matches `application/json` (what legacy clients sending
    ///   `*/*` expect).
    ///
    /// Returns `None` when neither type is acceptable (`406 Not
    /// Acceptable`).
    pub fn negotiate(headers: &HeaderMap) -> Option<Self> {
        let mut seen_any = false;
        let mut best_gql = Match::NONE;
        let mut best_json = Match::NONE;
        for value in headers.get_all(ACCEPT) {
            let Ok(text) = value.to_str() else { continue };
            for range in text.split(',') {
                let range = range.trim();
                if range.is_empty() {
                    continue;
                }
                seen_any = true;
                let Some(parsed) = MediaRange::parse(range) else {
                    continue;
                };
                best_gql = best_gql.more_specific(parsed.matches(GRAPHQL_RESPONSE_JSON));
                best_json = best_json.more_specific(parsed.matches(APPLICATION_JSON));
            }
        }
        if !seen_any {
            return Some(Self::Json);
        }
        let gql = best_gql.weight();
        let json = best_json.weight();
        if gql.0 == 0 && json.0 == 0 {
            return None;
        }
        Some(match gql.cmp(&json) {
            std::cmp::Ordering::Less => Self::Json,
            std::cmp::Ordering::Equal if best_gql.specificity != EXACT => Self::Json,
            _ => Self::GraphQLResponseJson,
        })
    }
}

const EXACT: u8 = 3;

/// The best match of one media type against an `Accept` header:
/// specificity (0 = no match, 1 = `*/*`, 2 = `type/*`, 3 = exact) and the
/// quality of that range in thousandths.
#[derive(Clone, Copy)]
struct Match {
    specificity: u8,
    q: u16,
}

impl Match {
    const NONE: Self = Self {
        specificity: 0,
        q: 0,
    };

    /// RFC 9110: the most specific matching range decides the quality.
    fn more_specific(self, other: Self) -> Self {
        if other.specificity > self.specificity {
            other
        } else {
            self
        }
    }

    const fn weight(self) -> (u16, u8) {
        if self.specificity == 0 {
            (0, 0)
        } else {
            (self.q, self.specificity)
        }
    }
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

    fn matches(&self, media_type: &str) -> Match {
        let (kind, subtype) = media_type.split_once('/').expect("static media type");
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
        if specificity == 0 || !self.charset_ok {
            // A range with a non-UTF-8 charset still shadows less specific
            // ranges with its (unusable) quality.
            return Match {
                specificity: if self.charset_ok { 0 } else { specificity },
                q: 0,
            };
        }
        Match {
            specificity,
            q: self.q,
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
    fn qvalues() {
        assert_eq!(parse_q("1"), Some(1000));
        assert_eq!(parse_q("1.000"), Some(1000));
        assert_eq!(parse_q("0.5"), Some(500));
        assert_eq!(parse_q("0.123"), Some(123));
        assert_eq!(parse_q("0"), Some(0));
        assert_eq!(parse_q("1.5"), None);
        assert_eq!(parse_q("0.1234"), None);
        assert_eq!(parse_q("x"), None);
    }

    #[test]
    fn status_rules() {
        use http::StatusCode;
        assert_eq!(Gql.status_for(false), StatusCode::BAD_REQUEST);
        assert_eq!(Gql.status_for(true), StatusCode::OK);
        assert_eq!(Json.status_for(false), StatusCode::OK);
        assert_eq!(Json.status_for(true), StatusCode::OK);
    }
}
