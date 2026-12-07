//! Decoding GraphQL-over-HTTP request parameters from a GET query string or
//! a POST `application/json` body.

use std::borrow::Cow;
use std::sync::Arc;

use artemis_core::json::{self, TopLevel};
use artemis_core::{OrderedMap, StoredOperation, Value};
use artemis_parser::{Definition, Document, Lexer, OperationType, TokenKind};
use artemis_server::{DocumentCache, Request, Server};
use http::HeaderMap;
use http::header::CONTENT_TYPE;

use crate::lifecycle::Failure;
use crate::rejection::GraphQLRejection;

/// The GraphQL-over-HTTP request parameters (`query`, `documentId`,
/// `operationName`, `variables`, `extensions`), transport-decoded but not yet
/// executed.
#[derive(Debug, Default)]
pub(crate) struct Params {
    pub(crate) query: String,
    pub(crate) document_id: Option<String>,
    pub(crate) operation_name: Option<String>,
    pub(crate) variables: OrderedMap<String, Value>,
    pub(crate) extensions: OrderedMap<String, Value>,
}

impl Params {
    pub(crate) fn into_request(self) -> Request {
        let mut request = Request::new(self.query)
            .variables(self.variables)
            .extensions(self.extensions);
        request.document_id = self.document_id;
        request.operation_name = self.operation_name;
        request
    }
}

/// `true` when `document_id` (non-empty) or `extensions.persistedQuery` is
/// present, making a missing `query` parameter legal for persisted operations
/// and APQ requests.
#[inline]
pub(crate) fn has_persisted_identifier(
    document_id: Option<&str>,
    extensions: &OrderedMap<String, Value>,
) -> bool {
    document_id.is_some_and(|id| !id.is_empty()) || extensions.contains_key("persistedQuery")
}

fn bad_request(message: impl Into<String>) -> GraphQLRejection {
    GraphQLRejection::new(Failure::BadRequest, message)
}

/// Check that a POST body is `application/json` (optionally with
/// `charset=utf-8`).
pub(crate) fn check_content_type(headers: &HeaderMap) -> Result<(), GraphQLRejection> {
    let unsupported =
        |msg: &str| GraphQLRejection::new(Failure::UnsupportedMediaType, msg.to_owned());
    let Some(value) = headers.get(CONTENT_TYPE) else {
        return Err(unsupported(
            "missing Content-Type header; send the request as application/json",
        ));
    };
    let text = value
        .to_str()
        .map_err(|_| unsupported("invalid Content-Type header"))?;
    let mut parts = text.split(';');
    let media_type = parts.next().unwrap_or_default().trim();
    if !media_type.eq_ignore_ascii_case(crate::format::APPLICATION_JSON) {
        return Err(unsupported(&format!(
            "unsupported Content-Type \"{media_type}\"; send the request as application/json"
        )));
    }
    for param in parts {
        if let Some((name, value)) = param.split_once('=')
            && name.trim().eq_ignore_ascii_case("charset")
            && !value.trim().trim_matches('"').eq_ignore_ascii_case("utf-8")
        {
            return Err(unsupported("unsupported charset; only utf-8 is accepted"));
        }
    }
    Ok(())
}

/// The parameters a POST body may carry, in [`from_json_body`]'s slots.
const PARAMS: [&str; 5] = [
    "query",
    "operationName",
    "variables",
    "extensions",
    "documentId",
];

/// Decode a POST body.
///
/// The body is read member by member ([`json::parse_object_members`]):
/// only the five parameters are kept, the last occurrence of a repeated
/// one winning, and they are checked in the order they first appear —
/// exactly as if the body were decoded into an object first (which keeps
/// a repeated key's first position and last value) and its members read
/// in order.
pub(crate) fn from_json_body(body: &[u8]) -> Result<Params, GraphQLRejection> {
    let mut slots: [Option<Value>; 5] = Default::default();
    let mut order = [0usize; 5];
    let mut seen = 0;
    let top = json::parse_object_members(body, |key, value| {
        let Some(i) = PARAMS.iter().position(|p| *p == key) else {
            return;
        };
        if slots[i].is_none() {
            order[seen] = i;
            seen += 1;
        }
        slots[i] = Some(value);
    })
    .map_err(|e| bad_request(format!("request body is not valid JSON: {e}")))?;
    match top {
        TopLevel::Object => {}
        TopLevel::Other(Value::List(_)) => {
            return Err(bad_request(
                "batched requests (a JSON array body) are not supported",
            ));
        }
        TopLevel::Other(_) => return Err(bad_request("request body must be a JSON object")),
    }
    let mut query = None;
    let mut params = Params::default();
    for &i in &order[..seen] {
        let value = slots[i].take().unwrap_or(Value::Null);
        match i {
            0 => match value {
                Value::String(q) => query = Some(q),
                Value::Null => {}
                _ => return Err(bad_request("\"query\" must be a string")),
            },
            1 => {
                params.operation_name = match value {
                    Value::String(name) => Some(name),
                    Value::Null => None,
                    _ => return Err(bad_request("\"operationName\" must be a string or null")),
                };
            }
            2 => params.variables = map_or_null(value, "variables")?,
            3 => params.extensions = map_or_null(value, "extensions")?,
            _ => {
                params.document_id = match value {
                    Value::String(id) => (!id.is_empty()).then_some(id),
                    Value::Null => None,
                    _ => return Err(bad_request("\"documentId\" must be a string or null")),
                };
            }
        }
    }
    if let Some(q) = query {
        params.query = q;
    } else if !has_persisted_identifier(params.document_id.as_deref(), &params.extensions) {
        return Err(bad_request("missing \"query\""));
    }
    Ok(params)
}

fn map_or_null(value: Value, name: &str) -> Result<OrderedMap<String, Value>, GraphQLRejection> {
    match value {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(OrderedMap::new()),
        _ => Err(bad_request(format!(
            "\"{name}\" must be a JSON object or null"
        ))),
    }
}

/// Decode GET query-string parameters.
pub(crate) fn from_query_string(query_string: &str) -> Result<Params, GraphQLRejection> {
    let mut query = None;
    let mut document_id = None;
    let mut operation_name = None;
    let mut variables = None;
    let mut extensions = None;
    for pair in query_string.split('&').filter(|p| !p.is_empty()) {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(raw_key)?;
        let slot = match &*key {
            "query" => &mut query,
            "documentId" => &mut document_id,
            "operationName" => &mut operation_name,
            "variables" => &mut variables,
            "extensions" => &mut extensions,
            _ => continue,
        };
        if slot.is_some() {
            return Err(bad_request(format!(
                "query parameter \"{key}\" must not be repeated"
            )));
        }
        *slot = Some(percent_decode(raw_value)?);
    }
    let variables = decode_json_map(variables.as_deref(), "variables")?;
    let extensions = decode_json_map(extensions.as_deref(), "extensions")?;
    let document_id = document_id.filter(|id| !id.is_empty()).map(Cow::into_owned);
    let query = match query {
        Some(q) => q.into_owned(),
        None if has_persisted_identifier(document_id.as_deref(), &extensions) => String::new(),
        None => return Err(bad_request("missing \"query\" query parameter")),
    };
    Ok(Params {
        query,
        document_id,
        operation_name: operation_name
            .filter(|n| !n.is_empty())
            .map(Cow::into_owned),
        variables,
        extensions,
    })
}

/// `true` if the query string carries a `query`, `documentId`, or `extensions`
/// parameter, its key decoded as [`from_query_string`] decodes it (so `%71uery`
/// counts). Used to avoid answering a GraphQL GET request (including a
/// persisted-operation GET) with the `GraphiQL` HTML page.
#[cfg(any(feature = "graphiql", test))]
pub(crate) fn has_query_key(query_string: &str) -> bool {
    query_string.split('&').any(|pair| {
        let raw_key = pair.split_once('=').map_or(pair, |(k, _)| k);
        matches!(raw_key, "query" | "documentId" | "extensions")
            || (raw_key.bytes().any(|b| b == b'%' || b == b'+')
                && percent_decode(raw_key)
                    .is_ok_and(|k| matches!(&*k, "query" | "documentId" | "extensions")))
    })
}

fn decode_json_map(
    text: Option<&str>,
    name: &str,
) -> Result<OrderedMap<String, Value>, GraphQLRejection> {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return Ok(OrderedMap::new());
    };
    let value =
        json::parse(text).map_err(|e| bad_request(format!("\"{name}\" is not valid JSON: {e}")))?;
    map_or_null(value, name)
}

/// `application/x-www-form-urlencoded` component decoding: `+` is a space
/// and `%XX` an escaped byte; the result must be UTF-8. Borrowed when there
/// is nothing to decode (parameter names, usually `operationName`).
fn percent_decode(input: &str) -> Result<Cow<'_, str>, GraphQLRejection> {
    if !input.bytes().any(|b| b == b'%' || b == b'+') {
        return Ok(Cow::Borrowed(input));
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                    .ok_or_else(|| bad_request("malformed percent-encoding in query string"))?;
                out.push(hex);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out)
        .map(Cow::Owned)
        .map_err(|_| bad_request("query string is not valid UTF-8"))
}

/// `true` if `params` resolves to a GraphQL document whose selected operation
/// is a mutation (checking both inline `query` text and any known persisted
/// operation when `server` is available).
pub(crate) fn selects_mutation_for_params(params: &Params, server: Option<&Server>) -> bool {
    let cache = server.and_then(|s| s.document_cache().map(Arc::as_ref));
    if !params.query.is_empty() {
        return selects_mutation(&params.query, params.operation_name.as_deref(), cache);
    }
    let Some(persisted) = server.and_then(|s| s.persisted_operations()) else {
        return false;
    };
    match persisted.peek_operation(params.document_id.as_deref(), &params.extensions) {
        Some(StoredOperation::Validated(doc)) => {
            document_selects_mutation(&doc, params.operation_name.as_deref())
        }
        Some(StoredOperation::Source(src)) => {
            selects_mutation(&src, params.operation_name.as_deref(), cache)
        }
        None => false,
    }
}

/// `true` if `query` parses and the operation `operation_name` selects is
/// a mutation. Unparsable documents and unknown operations return `false`:
/// execution reports those errors itself.
pub(crate) fn selects_mutation(
    query: &str,
    operation_name: Option<&str>,
    cache: Option<&DocumentCache>,
) -> bool {
    // The server parses the document again to execute it, so parse it here
    // only when it may hold a mutation at all (and reuse a cached AST when
    // available so repeat GET requests do not re-parse).
    if !may_define_mutation(query) {
        return false;
    }
    if let Some(doc) = cache.and_then(|c| c.peek(query)) {
        return document_selects_mutation(&doc, operation_name);
    }
    let Ok(document) = artemis_parser::parse(query).into_result() else {
        return false;
    };
    document_selects_mutation(&document, operation_name)
}

fn document_selects_mutation(document: &Document, operation_name: Option<&str>) -> bool {
    let mut operations = document.definitions.iter().filter_map(|d| {
        if let Definition::Operation(op) = d {
            Some(op)
        } else {
            None
        }
    });
    let selected = if let Some(name) = operation_name {
        operations.find(|op| op.name.as_ref().is_some_and(|n| n.as_str() == name))
    } else {
        let first = operations.next();
        // Several operations without a name: execution reports the error.
        operations.next().map_or(first, |_| None)
    };
    selected.is_some_and(|op| op.operation_type == OperationType::Mutation)
}

/// `false` when `query` certainly defines no mutation operation: an
/// operation starts at the top level (outside every `{ }`), so a mutation
/// needs the `mutation` keyword there as a name token. Tokens come from
/// the parser's own lexer (strings, block strings and comments skipped
/// exactly as the parser skips them); a lexical error or an unbalanced `}`
/// answers `true`, leaving the decision to the parser.
fn may_define_mutation(query: &str) -> bool {
    // Cheaper still: the keyword's letters must be there.
    if !query.contains("mutation") {
        return false;
    }
    let mut lexer = Lexer::new(query);
    let mut depth = 0usize;
    loop {
        let Ok(token) = lexer.next_token() else {
            return true;
        };
        match token.kind {
            TokenKind::Eof => return false,
            TokenKind::BraceL => depth += 1,
            TokenKind::BraceR => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return true,
            },
            TokenKind::Name if depth == 0 && token.text == "mutation" => return true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a+b%20c").unwrap(), "a b c");
        assert_eq!(percent_decode("%7B%22x%22%3A1%7D").unwrap(), "{\"x\":1}");
        assert_eq!(percent_decode("%C3%A9").unwrap(), "é");
        assert_eq!(percent_decode("plain").unwrap(), "plain");
        assert!(percent_decode("%").is_err());
        assert!(percent_decode("%4").is_err());
        assert!(percent_decode("%zz").is_err());
        assert!(percent_decode("%FF").is_err());
    }

    #[test]
    fn query_key_detection() {
        for (qs, expected) in [
            ("query=%7Ba%7D", true),
            ("query", true),
            ("query=", true),
            ("a=1&query=x", true),
            ("%71uery=x", true),
            ("%71%75ery=x", true),
            ("queryx=1", false),
            ("operationName=query", false),
            ("%zzuery=x", false),
            ("", false),
        ] {
            assert_eq!(has_query_key(qs), expected, "{qs}");
            // It agrees with the decoder on whether `query` is present.
            if !qs.contains("%zz") {
                let missing =
                    from_query_string(qs).is_err_and(|e| e.message().contains("missing \"query\""));
                assert_eq!(missing, !expected, "{qs}");
            }
        }
    }

    /// The body decoder as it was before it read member by member: the
    /// whole body into a `Value`, then its members in order.
    fn reference_from_json_body(body: &[u8]) -> Result<Params, GraphQLRejection> {
        let value = json::parse_slice(body)
            .map_err(|e| bad_request(format!("request body is not valid JSON: {e}")))?;
        let fields = match value {
            Value::Object(fields) => fields,
            Value::List(_) => {
                return Err(bad_request(
                    "batched requests (a JSON array body) are not supported",
                ));
            }
            _ => return Err(bad_request("request body must be a JSON object")),
        };
        let mut query = None;
        let mut params = Params::default();
        for (key, value) in fields {
            match key.as_str() {
                "query" => match value {
                    Value::String(q) => query = Some(q),
                    Value::Null => {}
                    _ => return Err(bad_request("\"query\" must be a string")),
                },
                "operationName" => {
                    params.operation_name = match value {
                        Value::String(name) => Some(name),
                        Value::Null => None,
                        _ => return Err(bad_request("\"operationName\" must be a string or null")),
                    };
                }
                "variables" => params.variables = map_or_null(value, "variables")?,
                "extensions" => params.extensions = map_or_null(value, "extensions")?,
                "documentId" => {
                    params.document_id = match value {
                        Value::String(id) => (!id.is_empty()).then_some(id),
                        Value::Null => None,
                        _ => return Err(bad_request("\"documentId\" must be a string or null")),
                    };
                }
                _ => {}
            }
        }
        if let Some(q) = query {
            params.query = q;
        } else if !has_persisted_identifier(params.document_id.as_deref(), &params.extensions) {
            return Err(bad_request("missing \"query\""));
        }
        Ok(params)
    }

    fn outcome(r: Result<Params, GraphQLRejection>) -> String {
        match r {
            Ok(p) => format!(
                "ok {:?} {:?} {:?} {:?} {:?}",
                p.query, p.document_id, p.operation_name, p.variables, p.extensions
            ),
            Err(e) => format!("err {:?} {}", e.failure(), e.message()),
        }
    }

    #[test]
    fn body_decoding_matches_decoding_the_whole_object() {
        // Every combination of up to three members drawn from valid,
        // ill-typed and null parameters, repeated keys and unknown keys,
        // plus malformed and non-object bodies.
        let members = [
            r#""query":"{ a }""#,
            r#""query":"{ b }""#,
            r#""query":null"#,
            r#""query":1"#,
            r#""operationName":"A""#,
            r#""operationName":null"#,
            r#""operationName":[]"#,
            r#""variables":{"x":1,"x":2}"#,
            r#""variables":null"#,
            r#""variables":"x""#,
            r#""extensions":{"e":true}"#,
            r#""extensions":5"#,
            r#""other":{"query":"no"}"#,
            r#""quer\u0079":"{ escaped }""#,
        ];
        let mut bodies = vec![
            "{}".to_owned(),
            "[]".to_owned(),
            r#"[{"query":"{ a }"}]"#.to_owned(),
            r#""{ a }""#.to_owned(),
            "null".to_owned(),
            r#"{"query":"{ a }""#.to_owned(),
            r#"{"query":1,"#.to_owned(),
            r#"{"query":"{ a }"} x"#.to_owned(),
            "\u{feff}{}".to_owned(),
        ];
        for a in &members {
            bodies.push(format!("{{{a}}}"));
            for b in &members {
                bodies.push(format!("{{{a},{b}}}"));
                for c in &members {
                    bodies.push(format!("{{{a}, {b} ,{c}}}"));
                }
            }
        }
        for body in &bodies {
            assert_eq!(
                outcome(from_json_body(body.as_bytes())),
                outcome(reference_from_json_body(body.as_bytes())),
                "{body}"
            );
        }
        let bad_utf8 = b"{\"query\":\"\xff\"}";
        assert_eq!(
            outcome(from_json_body(bad_utf8)),
            outcome(reference_from_json_body(bad_utf8))
        );
    }

    /// What `selects_mutation` answered before the lexical pre-check: parse
    /// whenever the word appears.
    fn reference_selects_mutation(query: &str, operation_name: Option<&str>) -> bool {
        let Ok(document) = artemis_parser::parse(query).into_result() else {
            return false;
        };
        let mut operations = document.definitions.iter().filter_map(|d| {
            if let Definition::Operation(op) = d {
                Some(op)
            } else {
                None
            }
        });
        let selected = if let Some(name) = operation_name {
            operations.find(|op| op.name.as_ref().is_some_and(|n| n.as_str() == name))
        } else {
            let first = operations.next();
            operations.next().map_or(first, |_| None)
        };
        selected.is_some_and(|op| op.operation_type == OperationType::Mutation)
    }

    #[test]
    fn mutation_pre_check_never_hides_a_mutation() {
        let documents = [
            "mutation { a }",
            "mutation M { a }",
            "  # c\n mutation{a}",
            "\u{feff}mutation { a }",
            "query Q { a } mutation M { b }",
            "mutation M { b } query Q { a }",
            "{ mutation }",
            "{ a { mutation: b } }",
            "query { a(arg: \"mutation { x }\") }",
            "query { a(arg: \"\"\"\n mutation { x } \\\"\"\" mutation\"\"\") }",
            "# mutation { a }\n{ a }",
            "query Q($m: mutation) { a }",
            "fragment F on mutation { a } { ...F }",
            "query mutation { a }",
            "query Q { a } mutation",
            "{ a } } mutation { b }",
            "{ a(x: \"unterminated) } mutation { b }",
            "mutationX { a }",
            "{ a } mutations { b }",
            "subscription { mutation }",
            "query Q { a } mutation M { b } mutation N { c }",
        ];
        for doc in documents {
            for name in [None, Some("Q"), Some("M"), Some("N"), Some("mutation")] {
                assert_eq!(
                    selects_mutation(doc, name, None),
                    reference_selects_mutation(doc, name),
                    "{doc:?} {name:?}"
                );
            }
        }
        // The pre-check itself: no parse for words below the top level.
        assert!(!may_define_mutation("{ a { mutation: b } }"));
        assert!(!may_define_mutation("{ a(arg: \"mutation\") } # mutation"));
        assert!(may_define_mutation("query Q { a } mutation M { b }"));
    }

    #[test]
    fn mutation_detection() {
        assert!(selects_mutation("mutation { a }", None, None));
        assert!(!selects_mutation("{ a }", None, None));
        assert!(!selects_mutation("query { mutation }", None, None));
        assert!(selects_mutation(
            "query Q { a } mutation M { b }",
            Some("M"),
            None
        ));
        assert!(!selects_mutation(
            "query Q { a } mutation M { b }",
            Some("Q"),
            None
        ));
        assert!(!selects_mutation(
            "query Q { a } mutation M { b }",
            None,
            None
        ));
        assert!(!selects_mutation("mutation {", None, None));

        // Cached AST is reused without disturbing cache hit/miss stats.
        let cache = DocumentCache::new();
        let multi = "query Q { a } mutation M { b }";
        let doc = std::sync::Arc::new(artemis_parser::parse(multi).into_result().unwrap());
        assert!(cache.insert(multi, doc));
        assert!(selects_mutation(multi, Some("M"), Some(&cache)));
        assert!(!selects_mutation(multi, Some("Q"), Some(&cache)));
        assert_eq!(cache.stats().hits, 0);
        assert_eq!(cache.stats().misses, 0);
    }
}
