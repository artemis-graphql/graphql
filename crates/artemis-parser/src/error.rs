//! Diagnostic errors produced during lexing and parsing.

use std::fmt;

use crate::span::{Location, Span};

/// Classification of a lexical or syntax error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// Document exceeds configured maximum source length (or 4 GiB hard limit).
    DocumentTooLarge,
    /// Document exceeded configured maximum lexical token count.
    TokenLimitExceeded,
    /// Document exceeded configured maximum comment count.
    CommentLimitExceeded,
    /// Invalid or unexpected source character encountered by the lexer.
    UnexpectedCharacter,
    /// Malformed numeric literal (e.g. leading zero, trailing dot, missing exponent digits).
    InvalidNumber,
    /// Unterminated single-line or block string literal.
    UnterminatedString,
    /// Invalid escape sequence inside a string literal.
    InvalidEscape,
    /// Unexpected token encountered by the parser.
    UnexpectedToken,
    /// Unexpected end of input while expecting more tokens.
    UnexpectedEof,
    /// Disallowed construct in context (e.g. variable in const value, `on` as fragment name).
    InvalidSyntax,
    /// Nesting depth exceeded the parser recursion limit.
    RecursionLimitExceeded,
}

/// A lexical or syntax error with source span and 1-based line/column location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// Coarse error classification.
    pub kind: ErrorKind,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Byte span in the original source text.
    pub span: Span,
    /// 1-based line and column corresponding to `span.start`.
    pub location: Location,
}

impl ParseError {
    /// Create a new [`ParseError`] computing its 1-based [`Location`] from `source`.
    pub fn new(kind: ErrorKind, message: impl Into<String>, span: Span, source: &str) -> Self {
        let location = Location::from_offset(source, span.start_usize());
        Self {
            kind,
            message: message.into(),
            span,
            location,
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "syntax error at {}: {}", self.location, self.message)
    }
}

impl std::error::Error for ParseError {}
