//! Lexical and syntax errors produced during lexing and parsing.

use std::fmt;

use crate::span::{SourceLocation, Span};

/// Classification of a lexical or syntax error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParseErrorKind {
    /// Document exceeded configured maximum source byte length (or 4 GiB hard limit).
    SourceLimitExceeded,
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
    /// Nesting depth exceeded the configured parser nesting limit.
    NestingLimitExceeded,
}

/// A lexical or syntax error with source span and 1-based line/column location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// Coarse error classification.
    pub kind: ParseErrorKind,
    /// Human-readable error message.
    pub message: String,
    /// Byte span in the original source text.
    pub span: Span,
    /// 1-based line and column corresponding to `span.start`.
    pub location: SourceLocation,
}

impl ParseError {
    /// Create a new [`ParseError`] computing its 1-based [`SourceLocation`] from `source`.
    pub fn new(kind: ParseErrorKind, message: impl Into<String>, span: Span, source: &str) -> Self {
        let location = SourceLocation::from_offset(source, span.start_usize());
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
