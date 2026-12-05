//! GraphQL error types, locations, response paths, and schema build errors.

use std::fmt;

use artemis_parser::{Location, ParseError, Span};

use crate::map::OrderedMap;
use crate::value::Value;

/// A 1-based line and column source location reported on a [`GraphQLError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ErrorLocation {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number (Unicode scalar offset).
    pub column: usize,
}

impl ErrorLocation {
    /// Create a new 1-based source location.
    pub const fn new(line: usize, column: usize) -> Self {
        Self { line, column }
    }

    /// Compute a 1-based [`ErrorLocation`] from a source string and byte [`Span`].
    pub fn from_span(source: &str, span: Span) -> Self {
        let loc = Location::from_offset(source, span.start as usize);
        Self {
            line: loc.line,
            column: loc.column,
        }
    }
}

impl From<Location> for ErrorLocation {
    fn from(loc: Location) -> Self {
        Self {
            line: loc.line,
            column: loc.column,
        }
    }
}

/// A single segment in a GraphQL execution error `path`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PathSegment {
    /// Object field response name (alias if present, otherwise field name).
    Field(String),
    /// 0-based index within a GraphQL list.
    Index(usize),
}

impl fmt::Display for PathSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field(name) => f.write_str(name),
            Self::Index(idx) => write!(f, "{idx}"),
        }
    }
}

/// A GraphQL error as specified in Section 7.1.2 (Response Format: Errors).
#[derive(Debug, Clone, PartialEq)]
pub struct GraphQLError {
    /// Human-readable error message.
    pub message: String,
    /// Optional 1-based source locations associated with this error.
    pub locations: Vec<ErrorLocation>,
    /// Optional response path to the field that produced this error.
    pub path: Vec<PathSegment>,
    /// Optional extensions map (e.g. `code`, custom metadata).
    pub extensions: OrderedMap<String, Value>,
}

impl GraphQLError {
    /// Create a new error with only a message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            locations: Vec::new(),
            path: Vec::new(),
            extensions: OrderedMap::new(),
        }
    }

    /// Attach a source location.
    pub fn with_location(mut self, location: ErrorLocation) -> Self {
        self.locations.push(location);
        self
    }

    /// Attach a source location computed from `source` and `span`.
    pub fn with_span(mut self, source: Option<&str>, span: Span) -> Self {
        if let Some(src) = source {
            self.locations.push(ErrorLocation::from_span(src, span));
        }
        self
    }

    /// Attach a response path.
    pub fn with_path(mut self, path: Vec<PathSegment>) -> Self {
        self.path = path;
        self
    }

    /// Attach an extension entry.
    pub fn with_extension(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extensions.insert(key.into(), value);
        self
    }

    /// Convert a [`ParseError`] from `artemis-parser` into a [`GraphQLError`].
    pub fn from_parse_error(err: &ParseError) -> Self {
        Self {
            message: err.message.clone(),
            locations: vec![ErrorLocation::from(err.location)],
            path: Vec::new(),
            extensions: OrderedMap::new(),
        }
    }

    /// Convert this error into its spec-compliant GraphQL JSON [`Value`] representation.
    pub fn to_value(&self) -> Value {
        let mut obj = OrderedMap::with_capacity(4);
        obj.insert("message".to_owned(), Value::String(self.message.clone()));
        if !self.locations.is_empty() {
            let locs = self
                .locations
                .iter()
                .map(|loc| {
                    let mut m = OrderedMap::with_capacity(2);
                    m.insert(
                        "line".to_owned(),
                        Value::Int(i64::try_from(loc.line).unwrap_or(i64::MAX)),
                    );
                    m.insert(
                        "column".to_owned(),
                        Value::Int(i64::try_from(loc.column).unwrap_or(i64::MAX)),
                    );
                    Value::Object(m)
                })
                .collect();
            obj.insert("locations".to_owned(), Value::List(locs));
        }
        if !self.path.is_empty() {
            let path = self
                .path
                .iter()
                .map(|seg| match seg {
                    PathSegment::Field(name) => Value::String(name.clone()),
                    PathSegment::Index(idx) => Value::Int(i64::try_from(*idx).unwrap_or(i64::MAX)),
                })
                .collect();
            obj.insert("path".to_owned(), Value::List(path));
        }
        if !self.extensions.is_empty() {
            obj.insert(
                "extensions".to_owned(),
                Value::Object(self.extensions.clone()),
            );
        }
        Value::Object(obj)
    }

    /// Append this error as compact JSON directly into `sink` without cloning into a [`Value`].
    pub(crate) fn write_json_into(&self, sink: &mut crate::value::JsonSink<'_>) {
        sink.push_str("{\"message\":");
        sink.write_json_string(&self.message);
        if !self.locations.is_empty() {
            sink.push_str(",\"locations\":[");
            for (i, loc) in self.locations.iter().enumerate() {
                if i > 0 {
                    sink.push_ascii(b',');
                }
                sink.push_str("{\"line\":");
                sink.write_usize(loc.line);
                sink.push_str(",\"column\":");
                sink.write_usize(loc.column);
                sink.push_ascii(b'}');
            }
            sink.push_ascii(b']');
        }
        if !self.path.is_empty() {
            sink.push_str(",\"path\":[");
            for (i, seg) in self.path.iter().enumerate() {
                if i > 0 {
                    sink.push_ascii(b',');
                }
                match seg {
                    PathSegment::Field(name) => sink.write_json_string(name),
                    PathSegment::Index(idx) => sink.write_usize(*idx),
                }
            }
            sink.push_ascii(b']');
        }
        if !self.extensions.is_empty() {
            sink.push_str(",\"extensions\":{");
            for (i, (k, v)) in self.extensions.as_slice().iter().enumerate() {
                if i > 0 {
                    sink.push_ascii(b',');
                }
                sink.write_json_key_colon(k);
                sink.write_value(v);
            }
            sink.push_ascii(b'}');
        }
        sink.push_ascii(b'}');
    }
}

impl fmt::Display for GraphQLError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GraphQLError {}

/// An error returned by a field resolver.
///
/// The executor automatically attaches the field's source location and response
/// path when turning a `FieldError` into a [`GraphQLError`].
#[derive(Debug, Clone, PartialEq)]
pub struct FieldError {
    /// Human-readable error message.
    pub message: String,
    /// Optional structured extensions.
    pub extensions: OrderedMap<String, Value>,
}

impl FieldError {
    /// Create a new field error with a message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            extensions: OrderedMap::new(),
        }
    }

    /// Attach an extension key-value pair.
    pub fn with_extension(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extensions.insert(key.into(), value);
        self
    }

    /// Convert into a [`GraphQLError`] with optional location and response path.
    pub fn into_graphql_error(
        self,
        location: Option<ErrorLocation>,
        path: Vec<PathSegment>,
    ) -> GraphQLError {
        let mut locations = Vec::new();
        if let Some(loc) = location {
            locations.push(loc);
        }
        GraphQLError {
            message: self.message,
            locations,
            path,
            extensions: self.extensions,
        }
    }
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FieldError {}

impl From<String> for FieldError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for FieldError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

/// Errors encountered while building or validating a GraphQL [`crate::Schema`].
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaError {
    /// One or more schema validation or SDL build diagnostics.
    pub errors: Vec<GraphQLError>,
}

impl SchemaError {
    /// Create a `SchemaError` containing a single message.
    pub fn single(message: impl Into<String>) -> Self {
        Self {
            errors: vec![GraphQLError::new(message)],
        }
    }

    /// Create a `SchemaError` from a non-empty list of errors.
    pub fn new(errors: Vec<GraphQLError>) -> Self {
        Self { errors }
    }
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, err) in self.errors.iter().enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            f.write_str(&err.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for SchemaError {}
