//! Zero-copy GraphQL lexer implementing the current GraphQL specification draft.

use std::borrow::Cow;
use std::fmt;

use crate::error::{ErrorKind, ParseError};
use crate::span::Span;

/// The syntactic kind of a GraphQL token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    /// `!`
    Bang,
    /// `$`
    Dollar,
    /// `&`
    Amp,
    /// `(`
    ParenL,
    /// `)`
    ParenR,
    /// `...`
    Spread,
    /// `:`
    Colon,
    /// `=`
    Equals,
    /// `@`
    At,
    /// `[`
    BracketL,
    /// `]`
    BracketR,
    /// `{`
    BraceL,
    /// `|`
    Pipe,
    /// `}`
    BraceR,
    /// Identifier (`/[A-Za-z_][A-Za-z0-9_]*/`).
    Name,
    /// Integer literal.
    Int,
    /// Floating-point literal.
    Float,
    /// Single-line string literal (`"..."`).
    String,
    /// Block string literal (`"""..."""`).
    BlockString,
    /// End of input.
    Eof,
}

impl TokenKind {
    /// Return `true` if this token kind is a GraphQL punctuator.
    pub const fn is_punctuator(self) -> bool {
        matches!(
            self,
            Self::Bang
                | Self::Dollar
                | Self::Amp
                | Self::ParenL
                | Self::ParenR
                | Self::Spread
                | Self::Colon
                | Self::Equals
                | Self::At
                | Self::BracketL
                | Self::BracketR
                | Self::BraceL
                | Self::Pipe
                | Self::BraceR
        )
    }

    /// Return a human-readable description of this token kind for diagnostics.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Bang => "'!'",
            Self::Dollar => "'$'",
            Self::Amp => "'&'",
            Self::ParenL => "'('",
            Self::ParenR => "')'",
            Self::Spread => "'...'",
            Self::Colon => "':'",
            Self::Equals => "'='",
            Self::At => "'@'",
            Self::BracketL => "'['",
            Self::BracketR => "']'",
            Self::BraceL => "'{'",
            Self::BraceR => "'}'",
            Self::Pipe => "'|'",
            Self::Name => "Name",
            Self::Int => "Int",
            Self::Float => "Float",
            Self::String => "String",
            Self::BlockString => "BlockString",
            Self::Eof => "<EOF>",
        }
    }
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.description())
    }
}

/// A single lexical token referencing a slice of the original source string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'src> {
    /// Token kind.
    pub kind: TokenKind,
    /// Byte span in the source document.
    pub span: Span,
    /// Raw source slice corresponding to `span`.
    pub text: &'src str,
}

impl<'src> Token<'src> {
    /// Decode the semantic string value of a [`TokenKind::String`] or
    /// [`TokenKind::BlockString`] token.
    ///
    /// For single-line strings without escape sequences, this borrows directly
    /// from the source text with zero allocations.
    pub fn decode_string(&self, source: &'src str) -> Result<Cow<'src, str>, ParseError> {
        match self.kind {
            TokenKind::String => decode_single_line_string(self.text, self.span, source),
            TokenKind::BlockString => Ok(Cow::Owned(decode_block_string(self.text))),
            _ => Err(ParseError::new(
                ErrorKind::InvalidSyntax,
                format!("expected string token, found {}", self.kind),
                self.span,
                source,
            )),
        }
    }
}

/// Streaming lexer for GraphQL source text.
///
/// The lexer skips ignored tokens (Unicode BOM, whitespace, line terminators,
/// commas, and comments) and yields tokens along with any lexical errors
/// encountered while advancing.
#[derive(Debug, Clone)]
pub struct Lexer<'src> {
    source: &'src str,
    bytes: &'src [u8],
    pos: usize,
    comment_count: usize,
    max_comments: Option<usize>,
}

impl<'src> Lexer<'src> {
    /// Create a new lexer positioned at the start of `source`.
    #[inline]
    pub const fn new(source: &'src str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            pos: 0,
            comment_count: 0,
            max_comments: None,
        }
    }

    /// Create a new lexer enforcing a maximum number of comments.
    #[inline]
    pub const fn with_max_comments(source: &'src str, max_comments: Option<usize>) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            pos: 0,
            comment_count: 0,
            max_comments,
        }
    }

    /// Return the number of `#` comments encountered so far.
    #[inline]
    pub const fn comment_count(&self) -> usize {
        self.comment_count
    }

    /// Return the underlying source string.
    #[inline]
    pub const fn source(&self) -> &'src str {
        self.source
    }

    /// Return the current byte offset of the lexer.
    #[inline]
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Advance and return the next token or a lexical error.
    ///
    /// Once the end of input is reached, subsequent calls continue returning
    /// `Ok(Token { kind: TokenKind::Eof, .. })`.
    pub fn next_token(&mut self) -> Result<Token<'src>, ParseError> {
        self.skip_ignored()?;

        let start = self.pos;
        if start >= self.bytes.len() {
            let eof = Span::from_usize(start, start);
            return Ok(Token {
                kind: TokenKind::Eof,
                span: eof,
                text: "",
            });
        }

        let b = self.bytes[start];
        if let Some(kind) = single_byte_punctuator(b) {
            self.pos += 1;
            return Ok(Token {
                kind,
                span: Span::from_usize(start, self.pos),
                text: &self.source[start..self.pos],
            });
        }

        match b {
            b'.' => {
                if self.bytes.get(start..start + 3) == Some(b"...") {
                    self.pos += 3;
                    Ok(Token {
                        kind: TokenKind::Spread,
                        span: Span::from_usize(start, self.pos),
                        text: &self.source[start..self.pos],
                    })
                } else if self.bytes.get(start..start + 2) == Some(b"..") {
                    self.pos += 2;
                    Err(ParseError::new(
                        ErrorKind::UnexpectedCharacter,
                        "unexpected \"..\", did you mean \"...\"?",
                        Span::from_usize(start, self.pos),
                        self.source,
                    ))
                } else if self.bytes.get(start + 1).is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                    Err(ParseError::new(
                        ErrorKind::InvalidNumber,
                        "invalid number, expected digit before '.'",
                        Span::from_usize(start, self.pos),
                        self.source,
                    ))
                } else {
                    self.pos += 1;
                    Err(ParseError::new(
                        ErrorKind::UnexpectedCharacter,
                        "unexpected character '.'",
                        Span::from_usize(start, self.pos),
                        self.source,
                    ))
                }
            }
            b'\'' => {
                self.pos += 1;
                Err(ParseError::new(
                    ErrorKind::UnexpectedCharacter,
                    "unexpected single quote character ('), did you mean to use a double quote (\")?",
                    Span::from_usize(start, self.pos),
                    self.source,
                ))
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                self.pos += 1;
                while self.pos < self.bytes.len() && is_name_continue(self.bytes[self.pos]) {
                    self.pos += 1;
                }
                Ok(Token {
                    kind: TokenKind::Name,
                    span: Span::from_usize(start, self.pos),
                    text: &self.source[start..self.pos],
                })
            }
            b'-' | b'0'..=b'9' => self.lex_number(start),
            b'"' => {
                if self.bytes.get(start..start + 3) == Some(b"\"\"\"") {
                    self.lex_block_string(start)
                } else {
                    self.lex_string(start)
                }
            }
            _ => {
                let ch = self.source[start..].chars().next().unwrap_or('\0');
                self.pos += ch.len_utf8();
                Err(ParseError::new(
                    ErrorKind::UnexpectedCharacter,
                    format!("unexpected character {}", format_char_for_error(ch)),
                    Span::from_usize(start, self.pos),
                    self.source,
                ))
            }
        }
    }

    /// Skip whitespace, line terminators, commas, Unicode BOM (`U+FEFF`), and `#` comments.
    fn skip_ignored(&mut self) -> Result<(), ParseError> {
        let bytes = self.bytes;
        let len = bytes.len();

        while self.pos < len {
            match bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' | b',' => {
                    self.pos += 1;
                }
                b'#' => {
                    let comment_start = self.pos;
                    if let Some(limit) = self.max_comments
                        && self.comment_count >= limit
                    {
                        self.pos = len;
                        return Err(ParseError::new(
                            ErrorKind::CommentLimitExceeded,
                            format!(
                                "document contains more than {limit} comments; parsing aborted"
                            ),
                            Span::from_usize(comment_start, comment_start + 1),
                            self.source,
                        ));
                    }
                    self.comment_count += 1;
                    self.pos += 1;
                    while self.pos < len {
                        let b = bytes[self.pos];
                        if b == b'\n' || b == b'\r' {
                            break;
                        }
                        if b < 0x20 && b != b'\t' {
                            let start = self.pos;
                            self.pos += 1;
                            return Err(ParseError::new(
                                ErrorKind::UnexpectedCharacter,
                                format!("invalid control character U+{b:04X} inside comment"),
                                Span::from_usize(start, self.pos),
                                self.source,
                            ));
                        }
                        self.pos += 1;
                    }
                }
                // UTF-8 encoding of Unicode BOM U+FEFF: 0xEF 0xBB 0xBF
                0xEF if bytes.get(self.pos..self.pos + 3) == Some(&[0xEF, 0xBB, 0xBF]) => {
                    self.pos += 3;
                }
                _ => break,
            }
        }
        Ok(())
    }

    /// Scan an `IntValue` or `FloatValue` starting at `start`.
    fn lex_number(&mut self, start: usize) -> Result<Token<'src>, ParseError> {
        let bytes = self.bytes;
        let len = bytes.len();
        let mut is_float = false;

        if self.pos < len && bytes[self.pos] == b'-' {
            self.pos += 1;
        }

        if self.pos >= len || !bytes[self.pos].is_ascii_digit() {
            let err_pos = self.pos;
            return Err(ParseError::new(
                ErrorKind::InvalidNumber,
                "invalid number, expected digit after '-'",
                Span::from_usize(err_pos, (err_pos + 1).min(len)),
                self.source,
            ));
        }

        if bytes[self.pos] == b'0' {
            self.pos += 1;
            if self.pos < len && bytes[self.pos].is_ascii_digit() {
                let err_pos = self.pos;
                while self.pos < len && bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
                return Err(ParseError::new(
                    ErrorKind::InvalidNumber,
                    "invalid number, unexpected digit after '0'",
                    Span::from_usize(err_pos, self.pos),
                    self.source,
                ));
            }
        } else {
            while self.pos < len && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }

        // FractionalPart: `.` Digit+
        if self.pos < len && bytes[self.pos] == b'.' {
            is_float = true;
            self.pos += 1;
            if self.pos >= len || !bytes[self.pos].is_ascii_digit() {
                let err_pos = self.pos;
                return Err(ParseError::new(
                    ErrorKind::InvalidNumber,
                    "invalid number, expected digit after '.'",
                    Span::from_usize(err_pos, (err_pos + 1).min(len)),
                    self.source,
                ));
            }
            while self.pos < len && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }

        // ExponentPart: (`e` | `E`) (`+` | `-`)? Digit+
        if self.pos < len && matches!(bytes[self.pos], b'e' | b'E') {
            is_float = true;
            self.pos += 1;
            if self.pos < len && matches!(bytes[self.pos], b'+' | b'-') {
                self.pos += 1;
            }
            if self.pos >= len || !bytes[self.pos].is_ascii_digit() {
                let err_pos = self.pos;
                return Err(ParseError::new(
                    ErrorKind::InvalidNumber,
                    "invalid number, expected digit in exponent",
                    Span::from_usize(err_pos, (err_pos + 1).min(len)),
                    self.source,
                ));
            }
            while self.pos < len && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }

        // Spec lookahead restriction: numbers cannot be immediately followed by
        // NameStart or `.`.
        if self.pos < len && (is_name_start(bytes[self.pos]) || bytes[self.pos] == b'.') {
            let bad = bytes[self.pos] as char;
            let err_start = self.pos;
            self.pos += 1;
            return Err(ParseError::new(
                ErrorKind::InvalidNumber,
                format!(
                    "invalid number, unexpected character '{bad}' immediately following number"
                ),
                Span::from_usize(err_start, self.pos),
                self.source,
            ));
        }

        let kind = if is_float {
            TokenKind::Float
        } else {
            TokenKind::Int
        };
        let span = Span::from_usize(start, self.pos);
        Ok(Token {
            kind,
            span,
            text: &self.source[start..self.pos],
        })
    }

    /// Scan a single-line string literal `"..."` starting at `start`, validating
    /// escape sequences and control characters.
    fn lex_string(&mut self, start: usize) -> Result<Token<'src>, ParseError> {
        let bytes = self.bytes;
        let len = bytes.len();
        self.pos += 1; // opening '"'

        let mut first_error: Option<ParseError> = None;

        while self.pos < len {
            let b = bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    if let Some(err) = first_error {
                        return Err(err);
                    }
                    let span = Span::from_usize(start, self.pos);
                    return Ok(Token {
                        kind: TokenKind::String,
                        span,
                        text: &self.source[start..self.pos],
                    });
                }
                b'\n' | b'\r' => {
                    let span = Span::from_usize(self.pos, self.pos);
                    return Err(first_error.unwrap_or_else(|| {
                        ParseError::new(
                            ErrorKind::UnterminatedString,
                            "unterminated string literal",
                            span,
                            self.source,
                        )
                    }));
                }
                b'\\' => match self.validate_string_escape() {
                    EscapeOutcome::Continue => {}
                    EscapeOutcome::Error(err) => {
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                    }
                    EscapeOutcome::Unterminated(err) => {
                        return Err(first_error.unwrap_or(err));
                    }
                },
                b if b < 0x20 && b != b'\t' => {
                    let bad_start = self.pos;
                    self.pos += 1;
                    if first_error.is_none() {
                        first_error = Some(ParseError::new(
                            ErrorKind::UnexpectedCharacter,
                            format!("invalid character U+{b:04X} within string"),
                            Span::from_usize(bad_start, self.pos),
                            self.source,
                        ));
                    }
                }
                _ => {
                    self.pos += 1;
                }
            }
        }

        let span = Span::from_usize(self.pos, self.pos);
        Err(first_error.unwrap_or_else(|| {
            ParseError::new(
                ErrorKind::UnterminatedString,
                "unterminated string literal",
                span,
                self.source,
            )
        }))
    }

    /// Validate a single escape sequence starting at `\`.
    fn validate_string_escape(&mut self) -> EscapeOutcome {
        let esc_start = self.pos;
        self.pos += 1;
        if self.pos >= self.bytes.len() || matches!(self.bytes[self.pos], b'\n' | b'\r') {
            return EscapeOutcome::Unterminated(ParseError::new(
                ErrorKind::UnterminatedString,
                "unterminated string literal",
                Span::from_usize(self.pos, self.pos),
                self.source,
            ));
        }

        match self.bytes[self.pos] {
            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                self.pos += 1;
                EscapeOutcome::Continue
            }
            b'u' => {
                self.pos += 1;
                match self.validate_unicode_escape(esc_start) {
                    Ok(()) => EscapeOutcome::Continue,
                    Err(err) => EscapeOutcome::Error(err),
                }
            }
            _ => {
                let ch = self.source[self.pos..].chars().next().unwrap_or('\0');
                self.pos += ch.len_utf8();
                EscapeOutcome::Error(ParseError::new(
                    ErrorKind::InvalidEscape,
                    format!("invalid escape sequence '\\{ch}'"),
                    Span::from_usize(esc_start, self.pos),
                    self.source,
                ))
            }
        }
    }

    /// Validate a `\uXXXX` (including surrogate pairs) or `\u{...}` escape
    /// sequence positioned immediately after `\u`.
    fn validate_unicode_escape(&mut self, esc_start: usize) -> Result<(), ParseError> {
        let bytes = self.bytes;
        let len = bytes.len();

        if self.pos < len && bytes[self.pos] == b'{' {
            self.pos += 1;
            let digits_start = self.pos;
            let mut value: u32 = 0;
            let mut overflow = false;

            while self.pos < len && bytes[self.pos].is_ascii_hexdigit() {
                let d = hex_digit(bytes[self.pos]);
                if value > 0x0010_FFFF {
                    overflow = true;
                } else {
                    value = (value << 4) | d;
                }
                self.pos += 1;
            }

            if self.pos >= len || bytes[self.pos] != b'}' {
                return Err(ParseError::new(
                    ErrorKind::InvalidEscape,
                    "invalid Unicode escape sequence, expected '}'",
                    Span::from_usize(esc_start, self.pos),
                    self.source,
                ));
            }
            let digits_end = self.pos;
            self.pos += 1; // consume '}'

            if digits_start == digits_end || overflow || char::from_u32(value).is_none() {
                return Err(ParseError::new(
                    ErrorKind::InvalidEscape,
                    format!(
                        "invalid Unicode escape sequence '{}'",
                        &self.source[esc_start..self.pos]
                    ),
                    Span::from_usize(esc_start, self.pos),
                    self.source,
                ));
            }
            return Ok(());
        }

        // Fixed-width \uXXXX
        let Some(code_unit) = self.read_hex4() else {
            return Err(ParseError::new(
                ErrorKind::InvalidEscape,
                "invalid Unicode escape sequence, expected 4 hex digits",
                Span::from_usize(esc_start, self.pos),
                self.source,
            ));
        };

        if (0xD800..=0xDBFF).contains(&code_unit) {
            // High surrogate: must be followed by \uYYYY low surrogate.
            if self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u") {
                let saved = self.pos;
                self.pos += 2;
                if let Some(low) = self.read_hex4() {
                    if (0xDC00..=0xDFFF).contains(&low) {
                        return Ok(());
                    }
                }
                self.pos = saved;
            }
            return Err(ParseError::new(
                ErrorKind::InvalidEscape,
                format!("unpaired high surrogate '\\u{code_unit:04X}'"),
                Span::from_usize(esc_start, self.pos),
                self.source,
            ));
        }

        if (0xDC00..=0xDFFF).contains(&code_unit) {
            return Err(ParseError::new(
                ErrorKind::InvalidEscape,
                format!("unpaired low surrogate '\\u{code_unit:04X}'"),
                Span::from_usize(esc_start, self.pos),
                self.source,
            ));
        }

        Ok(())
    }

    /// Read exactly 4 ASCII hex digits. Does not consume non-hex bytes on failure.
    fn read_hex4(&mut self) -> Option<u32> {
        let bytes = self.bytes;
        if self.pos + 4 > bytes.len() {
            return None;
        }
        let mut value = 0u32;
        for i in 0..4 {
            let b = bytes[self.pos + i];
            if !b.is_ascii_hexdigit() {
                self.pos += i;
                return None;
            }
            value = (value << 4) | hex_digit(b);
        }
        self.pos += 4;
        Some(value)
    }

    /// Scan a block string literal `"""..."""` starting at `start`.
    fn lex_block_string(&mut self, start: usize) -> Result<Token<'src>, ParseError> {
        let bytes = self.bytes;
        let len = bytes.len();
        self.pos += 3; // opening `"""`

        let mut first_error: Option<ParseError> = None;

        while self.pos < len {
            let b = bytes[self.pos];
            if b == b'"' && bytes.get(self.pos..self.pos + 3) == Some(b"\"\"\"") {
                self.pos += 3;
                if let Some(err) = first_error {
                    return Err(err);
                }
                let span = Span::from_usize(start, self.pos);
                return Ok(Token {
                    kind: TokenKind::BlockString,
                    span,
                    text: &self.source[start..self.pos],
                });
            }
            if b == b'\\' && bytes.get(self.pos..self.pos + 4) == Some(b"\\\"\"\"") {
                self.pos += 4;
                continue;
            }
            if b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r') {
                let bad_start = self.pos;
                self.pos += 1;
                if first_error.is_none() {
                    first_error = Some(ParseError::new(
                        ErrorKind::UnexpectedCharacter,
                        format!("invalid character U+{b:04X} within block string"),
                        Span::from_usize(bad_start, self.pos),
                        self.source,
                    ));
                }
                continue;
            }
            self.pos += 1;
        }

        let span = Span::from_usize(self.pos, self.pos);
        Err(first_error.unwrap_or_else(|| {
            ParseError::new(
                ErrorKind::UnterminatedString,
                "unterminated block string literal",
                span,
                self.source,
            )
        }))
    }
}

/// Decode a validated single-line GraphQL string literal (including outer quotes).
pub(crate) fn decode_single_line_string<'src>(
    raw: &'src str,
    span: Span,
    source: &'src str,
) -> Result<Cow<'src, str>, ParseError> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| {
            ParseError::new(
                ErrorKind::UnterminatedString,
                "unterminated string literal",
                span,
                source,
            )
        })?;

    // Fast path: no escape sequences at all.
    if !inner.as_bytes().contains(&b'\\') {
        return Ok(Cow::Borrowed(inner));
    }

    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(inner.len());
    let mut chunk_start = 0usize;
    let mut i = 0usize;

    while i < len {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }

        if i > chunk_start {
            out.push_str(&inner[chunk_start..i]);
        }

        let (ch, next_i) = decode_escape(bytes, i + 1, span, source)?;
        out.push(ch);
        i = next_i;
        chunk_start = i;
    }

    if chunk_start < len {
        out.push_str(&inner[chunk_start..]);
    }

    Ok(Cow::Owned(out))
}

fn decode_escape(
    bytes: &[u8],
    mut i: usize,
    span: Span,
    source: &str,
) -> Result<(char, usize), ParseError> {
    let len = bytes.len();
    if i >= len {
        return Err(ParseError::new(
            ErrorKind::InvalidEscape,
            "incomplete escape sequence",
            span,
            source,
        ));
    }

    let ch = match bytes[i] {
        b'"' => {
            i += 1;
            '"'
        }
        b'\\' => {
            i += 1;
            '\\'
        }
        b'/' => {
            i += 1;
            '/'
        }
        b'b' => {
            i += 1;
            '\u{0008}'
        }
        b'f' => {
            i += 1;
            '\u{000C}'
        }
        b'n' => {
            i += 1;
            '\n'
        }
        b'r' => {
            i += 1;
            '\r'
        }
        b't' => {
            i += 1;
            '\t'
        }
        b'u' => {
            i += 1;
            return decode_unicode_escape(bytes, i, span, source);
        }
        _ => {
            return Err(ParseError::new(
                ErrorKind::InvalidEscape,
                "invalid escape sequence",
                span,
                source,
            ));
        }
    };
    Ok((ch, i))
}

fn decode_unicode_escape(
    bytes: &[u8],
    mut i: usize,
    span: Span,
    source: &str,
) -> Result<(char, usize), ParseError> {
    let len = bytes.len();
    let code_point = if i < len && bytes[i] == b'{' {
        i += 1;
        let mut val = 0u32;
        while i < len && bytes[i] != b'}' {
            val = (val << 4) | hex_digit(bytes[i]);
            i += 1;
        }
        i += 1; // '}'
        val
    } else {
        let hi = parse_hex4(&bytes[i..i + 4]);
        i += 4;
        if (0xD800..=0xDBFF).contains(&hi) {
            i += 2; // `\u`
            let lo = parse_hex4(&bytes[i..i + 4]);
            i += 4;
            0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
        } else {
            hi
        }
    };

    let ch = char::from_u32(code_point).ok_or_else(|| {
        ParseError::new(
            ErrorKind::InvalidEscape,
            "invalid Unicode scalar value",
            span,
            source,
        )
    })?;
    Ok((ch, i))
}

/// Apply the GraphQL specification `BlockStringValue` dedent and blank-line
/// trimming rules to a slice of lines.
pub fn dedent_block_string_lines<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    if lines.is_empty() {
        return Vec::new();
    }

    let mut out: Vec<&'a str> = lines.to_vec();

    let mut common_indent: Option<usize> = None;
    for &line in out.iter().skip(1) {
        let indent = leading_whitespace(line);
        if indent < line.len() {
            common_indent = Some(match common_indent {
                Some(prev) => prev.min(indent),
                None => indent,
            });
        }
    }

    if let Some(common) = common_indent
        && common > 0
    {
        for line in out.iter_mut().skip(1) {
            if line.len() >= common {
                *line = &line[common..];
            } else {
                *line = "";
            }
        }
    }

    let first_non_blank = out
        .iter()
        .position(|line| leading_whitespace(line) < line.len());
    let Some(first) = first_non_blank else {
        return Vec::new();
    };
    let last = out
        .iter()
        .rposition(|line| leading_whitespace(line) < line.len())
        .unwrap_or(first);

    out[first..=last].to_vec()
}

/// Decode a GraphQL block string literal (including outer `"""` delimiters)
/// according to the specification `BlockStringValue` algorithm.
pub(crate) fn decode_block_string(raw: &str) -> String {
    let inner = raw
        .strip_prefix("\"\"\"")
        .and_then(|s| s.strip_suffix("\"\"\""))
        .unwrap_or(raw);

    let unescaped: Cow<'_, str> = if inner.contains("\\\"\"\"") {
        Cow::Owned(inner.replace("\\\"\"\"", "\"\"\""))
    } else {
        Cow::Borrowed(inner)
    };

    let mut lines: Vec<&str> = Vec::new();
    let bytes = unescaped.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&unescaped[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&unescaped[start..i]);
                i += 1;
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    lines.push(&unescaped[start..]);

    let trimmed = dedent_block_string_lines(&lines);
    let total_len: usize =
        trimmed.iter().map(|l| l.len()).sum::<usize>() + trimmed.len().saturating_sub(1);
    let mut out = String::with_capacity(total_len);
    for (idx, line) in trimmed.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

enum EscapeOutcome {
    Continue,
    Error(ParseError),
    Unterminated(ParseError),
}

#[inline]
const fn single_byte_punctuator(b: u8) -> Option<TokenKind> {
    match b {
        b'!' => Some(TokenKind::Bang),
        b'$' => Some(TokenKind::Dollar),
        b'&' => Some(TokenKind::Amp),
        b'(' => Some(TokenKind::ParenL),
        b')' => Some(TokenKind::ParenR),
        b':' => Some(TokenKind::Colon),
        b'=' => Some(TokenKind::Equals),
        b'@' => Some(TokenKind::At),
        b'[' => Some(TokenKind::BracketL),
        b']' => Some(TokenKind::BracketR),
        b'{' => Some(TokenKind::BraceL),
        b'|' => Some(TokenKind::Pipe),
        b'}' => Some(TokenKind::BraceR),
        _ => None,
    }
}

#[inline]
fn leading_whitespace(line: &str) -> usize {
    line.bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count()
}

#[inline]
const fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
const fn is_name_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
const fn hex_digit(b: u8) -> u32 {
    match b {
        b'0'..=b'9' => (b - b'0') as u32,
        b'a'..=b'f' => (b - b'a' + 10) as u32,
        b'A'..=b'F' => (b - b'A' + 10) as u32,
        _ => 0,
    }
}

#[inline]
fn parse_hex4(bytes: &[u8]) -> u32 {
    (hex_digit(bytes[0]) << 12)
        | (hex_digit(bytes[1]) << 8)
        | (hex_digit(bytes[2]) << 4)
        | hex_digit(bytes[3])
}

fn format_char_for_error(ch: char) -> String {
    if ch.is_control() {
        format!("U+{:04X}", ch as u32)
    } else {
        format!("'{ch}'")
    }
}
