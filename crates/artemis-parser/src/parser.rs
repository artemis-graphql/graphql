//! Recursive-descent GraphQL parser with source spans and error recovery.

use crate::ast::{
    Argument, Definition, Directive, DirectiveDefinition, DirectiveExtension, DirectiveLocation,
    DirectiveLocationKind, Document, EnumTypeDefinition, EnumTypeExtension, EnumValueDefinition,
    Field, FieldDefinition, FragmentDefinition, FragmentSpread, InlineFragment,
    InputObjectTypeDefinition, InputObjectTypeExtension, InputValueDefinition,
    InterfaceTypeDefinition, InterfaceTypeExtension, Name, ObjectField, ObjectTypeDefinition,
    ObjectTypeExtension, OperationDefinition, OperationType, RootOperationTypeDefinition,
    ScalarTypeDefinition, ScalarTypeExtension, SchemaCoordinate, SchemaDefinition, SchemaExtension,
    Selection, SelectionSet, StringValue, Type, TypeDefinition, TypeExtension, UnionTypeDefinition,
    UnionTypeExtension, Value, ValueKind, VariableDefinition,
};
use crate::error::{ErrorKind, ParseError};
use crate::lexer::{Lexer, Token, TokenKind};
use crate::span::Span;

/// Configuration options for the GraphQL parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseOptions {
    /// Maximum nesting depth for recursive constructs (selection sets, values, types).
    ///
    /// Defaults to `256`.
    pub max_depth: usize,
    /// Maximum number of diagnostics recorded before stopping error collection.
    ///
    /// Defaults to `100`.
    pub max_errors: usize,
    /// Whether empty selection sets (`{ }`) are accepted (current GraphQL spec draft).
    ///
    /// Defaults to `true` to match `graphql-js` v17+ / current spec draft. Set to
    /// `false` for strict Oct 2021 grammar compliance.
    pub allow_empty_selection_sets: bool,
    /// Optional maximum number of lexical tokens (excluding comments and EOF).
    pub max_tokens: Option<usize>,
    /// Optional maximum number of `#` comments.
    pub max_comments: Option<usize>,
    /// Optional maximum source length in bytes checked prior to lexing.
    pub max_source_length: Option<usize>,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            max_depth: 256,
            max_errors: 100,
            allow_empty_selection_sets: true,
            max_tokens: None,
            max_comments: None,
            max_source_length: None,
        }
    }
}

/// Output of parsing a GraphQL document, containing both any recovered AST and
/// all lexical/syntax errors encountered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseOutput {
    /// Parsed (or partially recovered) document AST.
    pub document: Document,
    /// All lexical and syntax errors encountered, in source order.
    pub errors: Vec<ParseError>,
    /// Number of lexical tokens consumed (excluding comments and EOF).
    pub token_count: usize,
}

impl ParseOutput {
    /// Return `true` if parsing succeeded with zero errors.
    #[inline]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// Return `true` if one or more errors were recorded.
    #[inline]
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Convert this output into a standard `Result`, returning `Ok(document)`
    /// only when there are no errors.
    pub fn into_result(self) -> Result<Document, Vec<ParseError>> {
        if self.errors.is_empty() {
            Ok(self.document)
        } else {
            Err(self.errors)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocumentMode {
    Any,
    Executable,
    TypeSystem,
}

/// Parse a GraphQL document (executable definitions, type system definitions,
/// and type system extensions).
pub fn parse(source: &str) -> ParseOutput {
    parse_with_options(source, ParseOptions::default())
}

/// Parse a GraphQL document with explicit [`ParseOptions`].
pub fn parse_with_options(source: &str, options: ParseOptions) -> ParseOutput {
    parse_document_in_mode(source, options, DocumentMode::Any)
}

/// Parse an executable GraphQL document (operations and fragments only).
///
/// Type system definitions encountered in the document are reported as
/// [`ErrorKind::InvalidSyntax`] errors while recovery continues.
pub fn parse_executable(source: &str) -> ParseOutput {
    parse_document_in_mode(source, ParseOptions::default(), DocumentMode::Executable)
}

/// Parse a GraphQL type system document (SDL definitions and extensions only).
///
/// Executable definitions encountered in the document are reported as
/// [`ErrorKind::InvalidSyntax`] errors while recovery continues.
pub fn parse_type_system(source: &str) -> ParseOutput {
    parse_document_in_mode(source, ParseOptions::default(), DocumentMode::TypeSystem)
}

/// Parse a single GraphQL value (variables allowed).
pub fn parse_value(source: &str) -> Result<Value, Vec<ParseError>> {
    parse_value_with_options(source, ParseOptions::default())
}

/// Parse a single GraphQL value with explicit [`ParseOptions`].
pub fn parse_value_with_options(
    source: &str,
    options: ParseOptions,
) -> Result<Value, Vec<ParseError>> {
    parse_single_value(source, false, options)
}

/// Parse a single constant GraphQL value (variables disallowed).
pub fn parse_const_value(source: &str) -> Result<Value, Vec<ParseError>> {
    parse_single_value(source, true, ParseOptions::default())
}

/// Parse a GraphQL Schema Coordinate (e.g. `User`, `User.name`, `User.posts(first:)`,
/// `@deprecated`, `@deprecated(reason:)`).
///
/// Per the GraphQL specification, schema coordinates do not allow ignored tokens
/// (whitespace, comments, commas, or BOM).
pub fn parse_schema_coordinate(source: &str) -> Result<SchemaCoordinate, ParseError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    if len > u32::MAX as usize {
        return Err(ParseError::new(
            ErrorKind::DocumentTooLarge,
            "schema coordinate exceeds maximum supported size of 4 GiB",
            Span::empty(0),
            source,
        ));
    }

    let mut pos = 0usize;
    let coord = if bytes.first() == Some(&b'@') {
        pos += 1;
        let name = read_coord_name(source, &mut pos)?;
        if bytes.get(pos) == Some(&b'(') {
            pos += 1;
            let argument_name = read_coord_name(source, &mut pos)?;
            expect_coord_byte(source, &mut pos, b':')?;
            let close = expect_coord_byte(source, &mut pos, b')')?;
            SchemaCoordinate::DirectiveArgument {
                name,
                argument_name,
                span: Span::from_usize(0, close + 1),
            }
        } else {
            SchemaCoordinate::Directive {
                span: Span::from_usize(0, pos),
                name,
            }
        }
    } else {
        let name = read_coord_name(source, &mut pos)?;
        if bytes.get(pos) == Some(&b'.') {
            pos += 1;
            let member = read_coord_name(source, &mut pos)?;
            if bytes.get(pos) == Some(&b'(') {
                pos += 1;
                let argument_name = read_coord_name(source, &mut pos)?;
                expect_coord_byte(source, &mut pos, b':')?;
                let close = expect_coord_byte(source, &mut pos, b')')?;
                SchemaCoordinate::Argument {
                    name,
                    field_name: member,
                    argument_name,
                    span: Span::from_usize(0, close + 1),
                }
            } else {
                SchemaCoordinate::Member {
                    span: Span::from_usize(0, pos),
                    name,
                    member_name: member,
                }
            }
        } else {
            SchemaCoordinate::Type {
                span: Span::from_usize(0, pos),
                name,
            }
        }
    };

    if pos < len {
        let ch = source[pos..].chars().next().unwrap_or('\0');
        let end = pos + ch.len_utf8();
        return Err(ParseError::new(
            ErrorKind::UnexpectedToken,
            format!("expected <EOF>, found '{}'", ch.escape_debug()),
            Span::from_usize(pos, end),
            source,
        ));
    }

    Ok(coord)
}

fn read_coord_name(source: &str, pos: &mut usize) -> Result<Name, ParseError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let start = *pos;
    if start >= len {
        return Err(ParseError::new(
            ErrorKind::UnexpectedEof,
            "expected Name, found <EOF>",
            Span::from_usize(start, start),
            source,
        ));
    }
    let b = bytes[start];
    if !(b.is_ascii_alphabetic() || b == b'_') {
        let ch = source[start..].chars().next().unwrap_or('\0');
        let end = start + ch.len_utf8();
        return Err(ParseError::new(
            ErrorKind::UnexpectedCharacter,
            format!(
                "invalid character '{}' in schema coordinate",
                ch.escape_debug()
            ),
            Span::from_usize(start, end),
            source,
        ));
    }
    *pos += 1;
    while *pos < len && (bytes[*pos].is_ascii_alphanumeric() || bytes[*pos] == b'_') {
        *pos += 1;
    }
    Ok(Name::new(
        &source[start..*pos],
        Span::from_usize(start, *pos),
    ))
}

fn expect_coord_byte(source: &str, pos: &mut usize, expected: u8) -> Result<usize, ParseError> {
    let bytes = source.as_bytes();
    if *pos >= bytes.len() {
        return Err(ParseError::new(
            ErrorKind::UnexpectedEof,
            format!("expected '{}', found <EOF>", expected as char),
            Span::from_usize(*pos, *pos),
            source,
        ));
    }
    if bytes[*pos] != expected {
        let ch = source[*pos..].chars().next().unwrap_or('\0');
        let end = *pos + ch.len_utf8();
        return Err(ParseError::new(
            ErrorKind::UnexpectedCharacter,
            format!(
                "expected '{}', found '{}'",
                expected as char,
                ch.escape_debug()
            ),
            Span::from_usize(*pos, end),
            source,
        ));
    }
    let at = *pos;
    *pos += 1;
    Ok(at)
}

/// Parse a single GraphQL type reference (e.g. `[User!]!`).
pub fn parse_type(source: &str) -> Result<Type, Vec<ParseError>> {
    if source.len() > u32::MAX as usize {
        return Err(vec![ParseError::new(
            ErrorKind::DocumentTooLarge,
            "document exceeds maximum supported size of 4 GiB",
            Span::empty(0),
            source,
        )]);
    }

    let mut parser = Parser::new(source, ParseOptions::default());
    let ty = parser.parse_type();
    if !parser.at(TokenKind::Eof) {
        let tok = parser.current;
        parser.error_unexpected(tok, "end of input");
    }
    match ty {
        Some(t) if parser.errors.is_empty() => Ok(t),
        _ => Err(parser.errors),
    }
}

fn check_source_length(source: &str, options: ParseOptions) -> Result<(), ParseError> {
    if source.len() > u32::MAX as usize {
        return Err(ParseError::new(
            ErrorKind::DocumentTooLarge,
            "document exceeds maximum supported size of 4 GiB",
            Span::empty(0),
            source,
        ));
    }
    if let Some(limit) = options.max_source_length
        && source.len() > limit
    {
        return Err(ParseError::new(
            ErrorKind::DocumentTooLarge,
            format!("source contains more than {limit} bytes; parsing aborted"),
            Span::from_usize(limit, limit),
            source,
        ));
    }
    Ok(())
}

fn parse_single_value(
    source: &str,
    const_only: bool,
    options: ParseOptions,
) -> Result<Value, Vec<ParseError>> {
    if let Err(err) = check_source_length(source, options) {
        return Err(vec![err]);
    }

    let mut parser = Parser::new(source, options);
    let value = parser.parse_value(const_only);
    if !parser.at(TokenKind::Eof) {
        let tok = parser.current;
        parser.error_unexpected(tok, "end of input");
    }
    match value {
        Some(v) if parser.errors.is_empty() => Ok(v),
        _ => Err(parser.errors),
    }
}

fn parse_document_in_mode(source: &str, options: ParseOptions, mode: DocumentMode) -> ParseOutput {
    if let Err(err) = check_source_length(source, options) {
        return ParseOutput {
            document: Document {
                definitions: Vec::new(),
                span: Span::empty(0),
            },
            errors: vec![err],
            token_count: 0,
        };
    }

    let mut parser = Parser::new(source, options);
    let document = parser.parse_document(mode);
    ParseOutput {
        document,
        errors: parser.errors,
        token_count: parser.token_count,
    }
}

/// Internal recursive-descent parser with 2-token lookahead.
struct Parser<'src> {
    source: &'src str,
    lexer: Lexer<'src>,
    current: Token<'src>,
    peeked: Option<Token<'src>>,
    errors: Vec<ParseError>,
    options: ParseOptions,
    depth: usize,
    /// Monotonically incremented each time `advance()` consumes a token.
    /// Used to guarantee forward progress during error recovery.
    token_index: usize,
    /// Total non-EOF lexical tokens produced by the lexer.
    token_count: usize,
}

impl<'src> Parser<'src> {
    fn new(source: &'src str, options: ParseOptions) -> Self {
        let mut lexer = Lexer::with_max_comments(source, options.max_comments);
        let mut errors = Vec::new();
        let mut token_count = 0usize;
        let current = next_valid_token(
            &mut lexer,
            &mut errors,
            &mut token_count,
            options.max_errors,
            options.max_tokens,
        );
        Self {
            source,
            lexer,
            current,
            peeked: None,
            errors,
            options,
            depth: 0,
            token_index: 0,
            token_count,
        }
    }

    #[inline]
    fn at(&self, kind: TokenKind) -> bool {
        self.current.kind == kind
    }

    #[inline]
    fn at_keyword(&self, kw: &str) -> bool {
        self.current.kind == TokenKind::Name && self.current.text == kw
    }

    #[inline]
    fn at_string(&self) -> bool {
        matches!(
            self.current.kind,
            TokenKind::String | TokenKind::BlockString
        )
    }

    #[inline]
    fn peek(&mut self) -> Token<'src> {
        if let Some(tok) = self.peeked {
            return tok;
        }
        let tok = next_valid_token(
            &mut self.lexer,
            &mut self.errors,
            &mut self.token_count,
            self.options.max_errors,
            self.options.max_tokens,
        );
        self.peeked = Some(tok);
        tok
    }

    #[inline]
    fn advance(&mut self) -> Token<'src> {
        let prev = self.current;
        if prev.kind != TokenKind::Eof {
            self.token_index += 1;
            self.current = match self.peeked.take() {
                Some(tok) => tok,
                None => next_valid_token(
                    &mut self.lexer,
                    &mut self.errors,
                    &mut self.token_count,
                    self.options.max_errors,
                    self.options.max_tokens,
                ),
            };
        }
        prev
    }

    #[inline]
    fn eat(&mut self, kind: TokenKind) -> Option<Token<'src>> {
        if self.at(kind) {
            Some(self.advance())
        } else {
            None
        }
    }

    #[inline]
    fn eat_keyword(&mut self, kw: &str) -> Option<Token<'src>> {
        if self.at_keyword(kw) {
            Some(self.advance())
        } else {
            None
        }
    }

    fn expect(&mut self, kind: TokenKind) -> Option<Token<'src>> {
        if self.at(kind) {
            Some(self.advance())
        } else {
            let tok = self.current;
            self.error_unexpected(tok, kind.description());
            None
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> Option<Token<'src>> {
        if self.at_keyword(kw) {
            Some(self.advance())
        } else {
            let tok = self.current;
            self.error_unexpected(tok, &format!("'{kw}'"));
            None
        }
    }

    fn push_error(&mut self, kind: ErrorKind, message: impl Into<String>, span: Span) {
        if self.errors.len() < self.options.max_errors {
            self.errors
                .push(ParseError::new(kind, message, span, self.source));
        }
    }

    fn error_unexpected(&mut self, tok: Token<'src>, expected: &str) {
        let (kind, found) = if tok.kind == TokenKind::Eof {
            (ErrorKind::UnexpectedEof, "<EOF>".to_owned())
        } else {
            let desc = match tok.kind {
                TokenKind::Name => format!("Name '{}'", tok.text),
                TokenKind::Int => format!("Int '{}'", tok.text),
                TokenKind::Float => format!("Float '{}'", tok.text),
                TokenKind::String => "String".to_owned(),
                TokenKind::BlockString => "BlockString".to_owned(),
                other => other.description().to_owned(),
            };
            (ErrorKind::UnexpectedToken, desc)
        };
        self.push_error(
            kind,
            format!("expected {expected}, found {found}"),
            tok.span,
        );
    }

    fn enter_recursion(&mut self, span: Span) -> bool {
        if self.depth >= self.options.max_depth {
            self.push_error(
                ErrorKind::RecursionLimitExceeded,
                format!(
                    "maximum parser nesting depth of {} exceeded",
                    self.options.max_depth
                ),
                span,
            );
            return false;
        }
        self.depth += 1;
        true
    }

    #[inline]
    fn leave_recursion(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    // -------------------------------------------------------------------------
    // Document & Top-level Definitions
    // -------------------------------------------------------------------------

    fn parse_document(&mut self, mode: DocumentMode) -> Document {
        let mut definitions = Vec::new();

        if self.at(TokenKind::Eof) {
            if self.errors.is_empty() {
                self.push_error(
                    ErrorKind::UnexpectedEof,
                    "expected a definition, found <EOF>",
                    self.current.span,
                );
            }
            return Document {
                definitions,
                span: Span::empty(0),
            };
        }

        while !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(def) = self.parse_definition() {
                match mode {
                    DocumentMode::Any => definitions.push(def),
                    DocumentMode::Executable => {
                        if def.is_executable() {
                            definitions.push(def);
                        } else {
                            self.push_error(
                                ErrorKind::InvalidSyntax,
                                "type system definitions are not allowed in an executable document",
                                def.span(),
                            );
                        }
                    }
                    DocumentMode::TypeSystem => {
                        if def.is_type_system() {
                            definitions.push(def);
                        } else {
                            self.push_error(
                                ErrorKind::InvalidSyntax,
                                "executable definitions are not allowed in a type system document",
                                def.span(),
                            );
                        }
                    }
                }
            } else {
                self.recover_top_level(before);
            }
        }

        let span = match (definitions.first(), definitions.last()) {
            (Some(first), Some(last)) => first.span().merge(last.span()),
            _ => Span::empty(0),
        };

        Document { definitions, span }
    }

    fn parse_definition(&mut self) -> Option<Definition> {
        if self.at(TokenKind::BraceL) {
            return self
                .parse_operation_definition(None)
                .map(Definition::Operation);
        }

        if self.at_string() {
            let description = self.parse_string_value()?;
            return self.parse_described_definition(description);
        }

        if self.at(TokenKind::Name) {
            return match self.current.text {
                "query" | "mutation" | "subscription" => self
                    .parse_operation_definition(None)
                    .map(Definition::Operation),
                "fragment" => self
                    .parse_fragment_definition(None)
                    .map(Definition::Fragment),
                "schema" => self.parse_schema_definition(None).map(Definition::Schema),
                "scalar" => self
                    .parse_scalar_type_definition(None)
                    .map(|t| Definition::Type(TypeDefinition::Scalar(t))),
                "type" => self
                    .parse_object_type_definition(None)
                    .map(|t| Definition::Type(TypeDefinition::Object(t))),
                "interface" => self
                    .parse_interface_type_definition(None)
                    .map(|t| Definition::Type(TypeDefinition::Interface(t))),
                "union" => self
                    .parse_union_type_definition(None)
                    .map(|t| Definition::Type(TypeDefinition::Union(t))),
                "enum" => self
                    .parse_enum_type_definition(None)
                    .map(|t| Definition::Type(TypeDefinition::Enum(t))),
                "input" => self
                    .parse_input_object_type_definition(None)
                    .map(|t| Definition::Type(TypeDefinition::InputObject(t))),
                "directive" => self
                    .parse_directive_definition(None)
                    .map(Definition::Directive),
                "extend" => self.parse_extension(),
                _ => {
                    let tok = self.current;
                    self.error_unexpected(tok, "a GraphQL definition");
                    None
                }
            };
        }

        let tok = self.current;
        self.error_unexpected(tok, "a GraphQL definition");
        None
    }

    fn parse_described_definition(&mut self, description: StringValue) -> Option<Definition> {
        if self.at(TokenKind::Name) {
            match self.current.text {
                "schema" => {
                    return self
                        .parse_schema_definition(Some(description))
                        .map(Definition::Schema);
                }
                "scalar" => {
                    return self
                        .parse_scalar_type_definition(Some(description))
                        .map(|t| Definition::Type(TypeDefinition::Scalar(t)));
                }
                "type" => {
                    return self
                        .parse_object_type_definition(Some(description))
                        .map(|t| Definition::Type(TypeDefinition::Object(t)));
                }
                "interface" => {
                    return self
                        .parse_interface_type_definition(Some(description))
                        .map(|t| Definition::Type(TypeDefinition::Interface(t)));
                }
                "union" => {
                    return self
                        .parse_union_type_definition(Some(description))
                        .map(|t| Definition::Type(TypeDefinition::Union(t)));
                }
                "enum" => {
                    return self
                        .parse_enum_type_definition(Some(description))
                        .map(|t| Definition::Type(TypeDefinition::Enum(t)));
                }
                "input" => {
                    return self
                        .parse_input_object_type_definition(Some(description))
                        .map(|t| Definition::Type(TypeDefinition::InputObject(t)));
                }
                "directive" => {
                    return self
                        .parse_directive_definition(Some(description))
                        .map(Definition::Directive);
                }
                "query" | "mutation" | "subscription" => {
                    return self
                        .parse_operation_definition(Some(description))
                        .map(Definition::Operation);
                }
                "fragment" => {
                    return self
                        .parse_fragment_definition(Some(description))
                        .map(Definition::Fragment);
                }
                "extend" => {
                    self.push_error(
                        ErrorKind::InvalidSyntax,
                        "unexpected description, only GraphQL definitions support descriptions",
                        description.span,
                    );
                    return self.parse_extension();
                }
                _ => {}
            }
        } else if self.at(TokenKind::BraceL) {
            self.push_error(
                ErrorKind::InvalidSyntax,
                "unexpected description, descriptions are not supported on shorthand queries",
                description.span,
            );
            return self
                .parse_operation_definition(None)
                .map(Definition::Operation);
        }

        let tok = self.current;
        self.error_unexpected(tok, "a GraphQL definition after description");
        None
    }

    fn recover_top_level(&mut self, before_index: usize) {
        if self.token_index == before_index && !self.at(TokenKind::Eof) {
            self.advance();
        }
        while !self.at(TokenKind::Eof) {
            if self.is_top_level_start() {
                break;
            }
            self.advance();
        }
    }

    fn is_top_level_start(&mut self) -> bool {
        if self.at(TokenKind::BraceL) {
            return true;
        }
        if self.at_string() {
            let next = self.peek();
            return next.kind == TokenKind::Name && is_describable_keyword(next.text);
        }
        self.at(TokenKind::Name) && is_top_level_keyword(self.current.text)
    }

    // -------------------------------------------------------------------------
    // Executable Definitions
    // -------------------------------------------------------------------------

    fn parse_operation_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<OperationDefinition> {
        if self.at(TokenKind::BraceL) {
            let selection_set = self.parse_selection_set()?;
            let span = selection_set.span;
            return Some(OperationDefinition {
                description: None,
                operation_type: OperationType::Query,
                shorthand: true,
                name: None,
                variable_definitions: Vec::new(),
                directives: Vec::new(),
                selection_set,
                span,
            });
        }

        let (operation_type, op_span) = self.parse_operation_type()?;
        let start_span = description.as_ref().map_or(op_span, |d| d.span);
        let name = if self.at(TokenKind::Name) {
            Some(self.parse_name()?)
        } else {
            None
        };
        let variable_definitions = self.parse_variable_definitions();
        let directives = self.parse_directives(false);
        let selection_set = self.parse_selection_set()?;
        let span = start_span.merge(selection_set.span);

        Some(OperationDefinition {
            description,
            operation_type,
            shorthand: false,
            name,
            variable_definitions,
            directives,
            selection_set,
            span,
        })
    }

    fn parse_operation_type(&mut self) -> Option<(OperationType, Span)> {
        if self.at(TokenKind::Name) {
            let op = match self.current.text {
                "query" => Some(OperationType::Query),
                "mutation" => Some(OperationType::Mutation),
                "subscription" => Some(OperationType::Subscription),
                _ => None,
            };
            if let Some(op_ty) = op {
                let tok = self.advance();
                return Some((op_ty, tok.span));
            }
        }
        let tok = self.current;
        self.error_unexpected(tok, "'query', 'mutation', or 'subscription'");
        None
    }

    fn parse_variable_definitions(&mut self) -> Vec<VariableDefinition> {
        let Some(open) = self.eat(TokenKind::ParenL) else {
            return Vec::new();
        };

        let mut vars = Vec::new();
        if self.at(TokenKind::ParenR) {
            let close = self.advance();
            self.push_error(
                ErrorKind::InvalidSyntax,
                "variable definitions cannot be empty",
                open.span.merge(close.span),
            );
            return vars;
        }

        while !self.at(TokenKind::ParenR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(var_def) = self.parse_variable_definition() {
                vars.push(var_def);
            } else {
                self.recover_until(before, TokenKind::ParenR, |p| {
                    p.at(TokenKind::Dollar) || p.at_string()
                });
            }
        }

        self.expect(TokenKind::ParenR);
        vars
    }

    fn parse_variable_definition(&mut self) -> Option<VariableDefinition> {
        let description = if self.at_string() {
            Some(self.parse_string_value()?)
        } else {
            None
        };
        let dollar = self.expect(TokenKind::Dollar)?;
        let start_span = description.as_ref().map_or(dollar.span, |d| d.span);
        let variable = self.parse_name()?;
        self.expect(TokenKind::Colon)?;
        let ty = self.parse_type()?;
        let mut end_span = ty.span();

        let default_value = if self.eat(TokenKind::Equals).is_some() {
            let val = self.parse_value(true)?;
            end_span = val.span;
            Some(val)
        } else {
            None
        };

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        Some(VariableDefinition {
            description,
            variable,
            ty,
            default_value,
            directives,
            span: start_span.merge(end_span),
        })
    }

    fn parse_selection_set(&mut self) -> Option<SelectionSet> {
        let open = self.expect(TokenKind::BraceL)?;
        if !self.enter_recursion(open.span) {
            self.skip_balanced(TokenKind::BraceL, TokenKind::BraceR);
            return None;
        }

        let mut selections = Vec::new();
        if self.at(TokenKind::BraceR) {
            let close = self.advance();
            if !self.options.allow_empty_selection_sets {
                self.push_error(
                    ErrorKind::InvalidSyntax,
                    "selection set cannot be empty",
                    close.span,
                );
            }
            self.leave_recursion();
            return Some(SelectionSet {
                selections,
                span: open.span.merge(close.span),
            });
        }

        while !self.at(TokenKind::BraceR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(sel) = self.parse_selection() {
                selections.push(sel);
            } else {
                self.recover_until(before, TokenKind::BraceR, |p| {
                    p.at(TokenKind::Spread) || p.at(TokenKind::Name)
                });
            }
        }

        let close_span = self
            .expect(TokenKind::BraceR)
            .map_or(self.current.span, |t| t.span);
        self.leave_recursion();

        Some(SelectionSet {
            selections,
            span: open.span.merge(close_span),
        })
    }

    fn parse_selection(&mut self) -> Option<Selection> {
        if self.at(TokenKind::Spread) {
            return self.parse_fragment_spread_or_inline();
        }
        self.parse_field().map(Selection::Field)
    }

    fn parse_field(&mut self) -> Option<Field> {
        let first = self.parse_name()?;
        let (alias, name) = if self.eat(TokenKind::Colon).is_some() {
            let field_name = self.parse_name()?;
            (Some(first), field_name)
        } else {
            (None, first)
        };

        let start_span = alias.as_ref().map_or(name.span, |a| a.span);
        let mut end_span = name.span;

        let (arguments, args_end) = self.parse_arguments(false);
        if let Some(sp) = args_end {
            end_span = sp;
        }

        let directives = self.parse_directives(false);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let selection_set = if self.at(TokenKind::BraceL) {
            let ss = self.parse_selection_set()?;
            end_span = ss.span;
            Some(ss)
        } else {
            None
        };

        Some(Field {
            alias,
            name,
            arguments,
            directives,
            selection_set,
            span: start_span.merge(end_span),
        })
    }

    fn parse_arguments(&mut self, const_only: bool) -> (Vec<Argument>, Option<Span>) {
        let Some(open) = self.eat(TokenKind::ParenL) else {
            return (Vec::new(), None);
        };

        let mut args = Vec::new();
        if self.at(TokenKind::ParenR) {
            let close = self.advance();
            self.push_error(
                ErrorKind::InvalidSyntax,
                "argument list cannot be empty",
                open.span.merge(close.span),
            );
            return (args, Some(close.span));
        }

        while !self.at(TokenKind::ParenR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(arg) = self.parse_argument(const_only) {
                args.push(arg);
            } else {
                self.recover_until(before, TokenKind::ParenR, |p| {
                    p.at(TokenKind::Name) && p.peek().kind == TokenKind::Colon
                });
            }
        }

        let close_span = self.expect(TokenKind::ParenR).map(|t| t.span);
        (args, close_span)
    }

    fn parse_argument(&mut self, const_only: bool) -> Option<Argument> {
        let name = self.parse_name()?;
        self.expect(TokenKind::Colon)?;
        let value = self.parse_value(const_only)?;
        let span = name.span.merge(value.span);
        Some(Argument { name, value, span })
    }

    fn parse_fragment_spread_or_inline(&mut self) -> Option<Selection> {
        let spread = self.expect(TokenKind::Spread)?;

        if self.at(TokenKind::Name) && self.current.text != "on" {
            let fragment_name = self.parse_name()?;
            let mut end_span = fragment_name.span;
            let directives = self.parse_directives(false);
            if let Some(last) = directives.last() {
                end_span = last.span;
            }
            return Some(Selection::FragmentSpread(FragmentSpread {
                fragment_name,
                directives,
                span: spread.span.merge(end_span),
            }));
        }

        let type_condition = if self.eat_keyword("on").is_some() {
            Some(self.parse_name()?)
        } else {
            None
        };

        let directives = self.parse_directives(false);
        let selection_set = self.parse_selection_set()?;
        let span = spread.span.merge(selection_set.span);

        Some(Selection::InlineFragment(InlineFragment {
            type_condition,
            directives,
            selection_set,
            span,
        }))
    }

    fn parse_fragment_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<FragmentDefinition> {
        let kw = self.expect_keyword("fragment")?;
        let start_span = description.as_ref().map_or(kw.span, |d| d.span);
        let name = self.parse_fragment_name()?;
        self.expect_keyword("on")?;
        let type_condition = self.parse_name()?;
        let directives = self.parse_directives(false);
        let selection_set = self.parse_selection_set()?;
        let span = start_span.merge(selection_set.span);

        Some(FragmentDefinition {
            description,
            name,
            type_condition,
            directives,
            selection_set,
            span,
        })
    }

    fn parse_fragment_name(&mut self) -> Option<Name> {
        if self.at_keyword("on") {
            let tok = self.advance();
            self.push_error(
                ErrorKind::InvalidSyntax,
                "fragment name cannot be 'on'",
                tok.span,
            );
            return None;
        }
        self.parse_name()
    }

    // -------------------------------------------------------------------------
    // Values, Types & Directives
    // -------------------------------------------------------------------------

    fn parse_value(&mut self, const_only: bool) -> Option<Value> {
        let tok = self.current;
        match tok.kind {
            TokenKind::Dollar => {
                let dollar = self.advance();
                if const_only && !self.at(TokenKind::Name) {
                    self.error_unexpected(dollar, "a constant value");
                    return None;
                }
                let name = self.parse_name()?;
                let span = dollar.span.merge(name.span);
                if const_only {
                    self.push_error(
                        ErrorKind::InvalidSyntax,
                        format!("unexpected variable '${}' in constant value", name.value),
                        span,
                    );
                }
                Some(Value::new(ValueKind::Variable(name), span))
            }
            TokenKind::Int => {
                self.advance();
                Some(Value::new(ValueKind::Int(tok.text.to_owned()), tok.span))
            }
            TokenKind::Float => {
                self.advance();
                Some(Value::new(ValueKind::Float(tok.text.to_owned()), tok.span))
            }
            TokenKind::String | TokenKind::BlockString => {
                let sv = self.parse_string_value()?;
                let span = sv.span;
                Some(Value::new(ValueKind::String(sv), span))
            }
            TokenKind::Name => {
                self.advance();
                let kind = match tok.text {
                    "true" => ValueKind::Boolean(true),
                    "false" => ValueKind::Boolean(false),
                    "null" => ValueKind::Null,
                    other => ValueKind::Enum(Name::new(other, tok.span)),
                };
                Some(Value::new(kind, tok.span))
            }
            TokenKind::BracketL => self.parse_list_value(const_only),
            TokenKind::BraceL => self.parse_object_value(const_only),
            _ => {
                self.error_unexpected(tok, "a value");
                None
            }
        }
    }

    fn parse_list_value(&mut self, const_only: bool) -> Option<Value> {
        let open = self.expect(TokenKind::BracketL)?;
        if !self.enter_recursion(open.span) {
            self.skip_balanced(TokenKind::BracketL, TokenKind::BracketR);
            return None;
        }

        let mut items = Vec::new();
        while !self.at(TokenKind::BracketR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(val) = self.parse_value(const_only) {
                items.push(val);
            } else {
                self.recover_until(before, TokenKind::BracketR, is_value_start);
            }
        }

        let close_span = self
            .expect(TokenKind::BracketR)
            .map_or(self.current.span, |t| t.span);
        self.leave_recursion();

        Some(Value::new(
            ValueKind::List(items),
            open.span.merge(close_span),
        ))
    }

    fn parse_object_value(&mut self, const_only: bool) -> Option<Value> {
        let open = self.expect(TokenKind::BraceL)?;
        if !self.enter_recursion(open.span) {
            self.skip_balanced(TokenKind::BraceL, TokenKind::BraceR);
            return None;
        }

        let mut fields = Vec::new();
        while !self.at(TokenKind::BraceR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(field) = self.parse_object_field(const_only) {
                fields.push(field);
            } else {
                self.recover_until(before, TokenKind::BraceR, |p| {
                    p.at(TokenKind::Name) && p.peek().kind == TokenKind::Colon
                });
            }
        }

        let close_span = self
            .expect(TokenKind::BraceR)
            .map_or(self.current.span, |t| t.span);
        self.leave_recursion();

        Some(Value::new(
            ValueKind::Object(fields),
            open.span.merge(close_span),
        ))
    }

    fn parse_object_field(&mut self, const_only: bool) -> Option<ObjectField> {
        let name = self.parse_name()?;
        self.expect(TokenKind::Colon)?;
        let value = self.parse_value(const_only)?;
        let span = name.span.merge(value.span);
        Some(ObjectField { name, value, span })
    }

    fn parse_type(&mut self) -> Option<Type> {
        let base = if let Some(open) = self.eat(TokenKind::BracketL) {
            if !self.enter_recursion(open.span) {
                self.skip_balanced(TokenKind::BracketL, TokenKind::BracketR);
                return None;
            }
            let inner = self.parse_type();
            let close = self.expect(TokenKind::BracketR);
            self.leave_recursion();
            let inner = inner?;
            let close_span = close.map_or(inner.span(), |t| t.span);
            Type::List {
                inner: Box::new(inner),
                span: open.span.merge(close_span),
            }
        } else {
            let name = self.parse_name()?;
            Type::Named(name)
        };

        if let Some(bang) = self.eat(TokenKind::Bang) {
            let span = base.span().merge(bang.span);
            // Reject double non-null (`T!!`) with a clear diagnostic.
            if self.at(TokenKind::Bang) {
                let extra = self.advance();
                self.push_error(
                    ErrorKind::InvalidSyntax,
                    "unexpected '!' on already non-null type",
                    extra.span,
                );
            }
            Some(Type::NonNull {
                inner: Box::new(base),
                span,
            })
        } else {
            Some(base)
        }
    }

    fn parse_directives(&mut self, const_only: bool) -> Vec<Directive> {
        let mut directives = Vec::new();
        while self.at(TokenKind::At) {
            let before = self.token_index;
            if let Some(dir) = self.parse_directive(const_only) {
                directives.push(dir);
            } else if self.token_index == before {
                self.advance();
            }
        }
        directives
    }

    fn parse_directive(&mut self, const_only: bool) -> Option<Directive> {
        let at = self.expect(TokenKind::At)?;
        let name = self.parse_name()?;
        let (arguments, args_end) = self.parse_arguments(const_only);
        let end_span = args_end.unwrap_or(name.span);
        Some(Directive {
            name,
            arguments,
            span: at.span.merge(end_span),
        })
    }

    fn parse_name(&mut self) -> Option<Name> {
        let tok = self.expect(TokenKind::Name)?;
        Some(Name::new(tok.text, tok.span))
    }

    fn parse_string_value(&mut self) -> Option<StringValue> {
        if !self.at_string() {
            let tok = self.current;
            self.error_unexpected(tok, "String");
            return None;
        }
        let tok = self.advance();
        let block = tok.kind == TokenKind::BlockString;
        match tok.decode_string(self.source) {
            Ok(decoded) => Some(StringValue::new(decoded.into_owned(), block, tok.span)),
            Err(err) => {
                if self.errors.len() < self.options.max_errors {
                    self.errors.push(err);
                }
                None
            }
        }
    }

    // -------------------------------------------------------------------------
    // Type System Definitions (SDL)
    // -------------------------------------------------------------------------

    fn parse_schema_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<SchemaDefinition> {
        let kw = self.expect_keyword("schema")?;
        let start_span = description.as_ref().map_or(kw.span, |d| d.span);
        let directives = self.parse_directives(true);
        let (root_operation_types, end_span) = self.parse_root_operation_types_required()?;
        Some(SchemaDefinition {
            description,
            directives,
            root_operation_types,
            span: start_span.merge(end_span),
        })
    }

    fn parse_root_operation_types_required(
        &mut self,
    ) -> Option<(Vec<RootOperationTypeDefinition>, Span)> {
        let open = self.expect(TokenKind::BraceL)?;
        let mut ops = Vec::new();
        if self.at(TokenKind::BraceR) {
            let close = self.advance();
            self.push_error(
                ErrorKind::InvalidSyntax,
                "schema root operation types block cannot be empty",
                open.span.merge(close.span),
            );
            return Some((ops, close.span));
        }

        while !self.at(TokenKind::BraceR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(op) = self.parse_root_operation_type_definition() {
                ops.push(op);
            } else {
                self.recover_until(before, TokenKind::BraceR, |p| {
                    p.at(TokenKind::Name)
                        && matches!(p.current.text, "query" | "mutation" | "subscription")
                });
            }
        }

        let close_span = self
            .expect(TokenKind::BraceR)
            .map_or(self.current.span, |t| t.span);
        Some((ops, close_span))
    }

    fn parse_root_operation_type_definition(&mut self) -> Option<RootOperationTypeDefinition> {
        let (operation_type, op_span) = self.parse_operation_type()?;
        self.expect(TokenKind::Colon)?;
        let named_type = self.parse_name()?;
        let span = op_span.merge(named_type.span);
        Some(RootOperationTypeDefinition {
            operation_type,
            named_type,
            span,
        })
    }

    fn parse_scalar_type_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<ScalarTypeDefinition> {
        let kw = self.expect_keyword("scalar")?;
        let start_span = description.as_ref().map_or(kw.span, |d| d.span);
        let name = self.parse_name()?;
        let directives = self.parse_directives(true);
        let end_span = directives.last().map_or(name.span, |d| d.span);
        Some(ScalarTypeDefinition {
            description,
            name,
            directives,
            span: start_span.merge(end_span),
        })
    }

    fn parse_object_type_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<ObjectTypeDefinition> {
        let kw = self.expect_keyword("type")?;
        let start_span = description.as_ref().map_or(kw.span, |d| d.span);
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let implements = self.parse_implements_interfaces();
        if let Some(last) = implements.last() {
            end_span = last.span;
        }

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (fields, fields_end) = self.parse_fields_definition();
        if let Some(sp) = fields_end {
            end_span = sp;
        }

        Some(ObjectTypeDefinition {
            description,
            name,
            implements,
            directives,
            fields,
            span: start_span.merge(end_span),
        })
    }

    fn parse_interface_type_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<InterfaceTypeDefinition> {
        let kw = self.expect_keyword("interface")?;
        let start_span = description.as_ref().map_or(kw.span, |d| d.span);
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let implements = self.parse_implements_interfaces();
        if let Some(last) = implements.last() {
            end_span = last.span;
        }

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (fields, fields_end) = self.parse_fields_definition();
        if let Some(sp) = fields_end {
            end_span = sp;
        }

        Some(InterfaceTypeDefinition {
            description,
            name,
            implements,
            directives,
            fields,
            span: start_span.merge(end_span),
        })
    }

    fn parse_implements_interfaces(&mut self) -> Vec<Name> {
        if self.eat_keyword("implements").is_none() {
            return Vec::new();
        }
        // Optional leading `&` per spec.
        self.eat(TokenKind::Amp);

        let mut types = Vec::new();
        if let Some(first) = self.parse_name() {
            types.push(first);
        } else {
            return types;
        }

        while self.eat(TokenKind::Amp).is_some() {
            if let Some(next) = self.parse_name() {
                types.push(next);
            } else {
                break;
            }
        }
        types
    }

    fn parse_fields_definition(&mut self) -> (Vec<FieldDefinition>, Option<Span>) {
        let Some(open) = self.eat(TokenKind::BraceL) else {
            return (Vec::new(), None);
        };

        let mut fields = Vec::new();
        if self.at(TokenKind::BraceR) {
            let close = self.advance();
            self.push_error(
                ErrorKind::InvalidSyntax,
                "fields definition block cannot be empty",
                open.span.merge(close.span),
            );
            return (fields, Some(close.span));
        }

        while !self.at(TokenKind::BraceR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(field) = self.parse_field_definition() {
                fields.push(field);
            } else {
                self.recover_until(before, TokenKind::BraceR, |p| {
                    p.at_string()
                        || (p.at(TokenKind::Name)
                            && matches!(p.peek().kind, TokenKind::ParenL | TokenKind::Colon))
                });
            }
        }

        let close_span = self.expect(TokenKind::BraceR).map(|t| t.span);
        (fields, close_span)
    }

    fn parse_field_definition(&mut self) -> Option<FieldDefinition> {
        let description = if self.at_string() {
            Some(self.parse_string_value()?)
        } else {
            None
        };
        let name = self.parse_name()?;
        let start_span = description.as_ref().map_or(name.span, |d| d.span);
        let (arguments, _) = self.parse_arguments_definition();
        self.expect(TokenKind::Colon)?;
        let ty = self.parse_type()?;
        let mut end_span = ty.span();
        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        Some(FieldDefinition {
            description,
            name,
            arguments,
            ty,
            directives,
            span: start_span.merge(end_span),
        })
    }

    fn parse_arguments_definition(&mut self) -> (Vec<InputValueDefinition>, Option<Span>) {
        let Some(open) = self.eat(TokenKind::ParenL) else {
            return (Vec::new(), None);
        };

        let mut args = Vec::new();
        if self.at(TokenKind::ParenR) {
            let close = self.advance();
            self.push_error(
                ErrorKind::InvalidSyntax,
                "arguments definition cannot be empty",
                open.span.merge(close.span),
            );
            return (args, Some(close.span));
        }

        while !self.at(TokenKind::ParenR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(arg) = self.parse_input_value_definition() {
                args.push(arg);
            } else {
                self.recover_until(before, TokenKind::ParenR, |p| {
                    p.at_string() || (p.at(TokenKind::Name) && p.peek().kind == TokenKind::Colon)
                });
            }
        }

        let close_span = self.expect(TokenKind::ParenR).map(|t| t.span);
        (args, close_span)
    }

    fn parse_input_value_definition(&mut self) -> Option<InputValueDefinition> {
        let description = if self.at_string() {
            Some(self.parse_string_value()?)
        } else {
            None
        };
        let name = self.parse_name()?;
        let start_span = description.as_ref().map_or(name.span, |d| d.span);
        self.expect(TokenKind::Colon)?;
        let ty = self.parse_type()?;
        let mut end_span = ty.span();

        let default_value = if self.eat(TokenKind::Equals).is_some() {
            let val = self.parse_value(true)?;
            end_span = val.span;
            Some(val)
        } else {
            None
        };

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        Some(InputValueDefinition {
            description,
            name,
            ty,
            default_value,
            directives,
            span: start_span.merge(end_span),
        })
    }

    fn parse_union_type_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<UnionTypeDefinition> {
        let kw = self.expect_keyword("union")?;
        let start_span = description.as_ref().map_or(kw.span, |d| d.span);
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (member_types, _) = self.parse_union_member_types();
        if let Some(last) = member_types.last() {
            end_span = last.span;
        }

        Some(UnionTypeDefinition {
            description,
            name,
            directives,
            member_types,
            span: start_span.merge(end_span),
        })
    }

    fn parse_union_member_types(&mut self) -> (Vec<Name>, bool) {
        if self.eat(TokenKind::Equals).is_none() {
            return (Vec::new(), false);
        }
        // Optional leading `|` per spec.
        self.eat(TokenKind::Pipe);

        let mut members = Vec::new();
        if let Some(first) = self.parse_name() {
            members.push(first);
        } else {
            return (members, true);
        }

        while self.eat(TokenKind::Pipe).is_some() {
            if let Some(next) = self.parse_name() {
                members.push(next);
            } else {
                break;
            }
        }
        (members, true)
    }

    fn parse_enum_type_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<EnumTypeDefinition> {
        let kw = self.expect_keyword("enum")?;
        let start_span = description.as_ref().map_or(kw.span, |d| d.span);
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (values, values_end) = self.parse_enum_values_definition();
        if let Some(sp) = values_end {
            end_span = sp;
        }

        Some(EnumTypeDefinition {
            description,
            name,
            directives,
            values,
            span: start_span.merge(end_span),
        })
    }

    fn parse_enum_values_definition(&mut self) -> (Vec<EnumValueDefinition>, Option<Span>) {
        let Some(open) = self.eat(TokenKind::BraceL) else {
            return (Vec::new(), None);
        };

        let mut values = Vec::new();
        if self.at(TokenKind::BraceR) {
            let close = self.advance();
            self.push_error(
                ErrorKind::InvalidSyntax,
                "enum values definition block cannot be empty",
                open.span.merge(close.span),
            );
            return (values, Some(close.span));
        }

        while !self.at(TokenKind::BraceR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(val) = self.parse_enum_value_definition() {
                values.push(val);
            } else {
                self.recover_until(before, TokenKind::BraceR, |p| {
                    p.at_string()
                        || (p.at(TokenKind::Name)
                            && !matches!(p.current.text, "true" | "false" | "null"))
                });
            }
        }

        let close_span = self.expect(TokenKind::BraceR).map(|t| t.span);
        (values, close_span)
    }

    fn parse_enum_value_definition(&mut self) -> Option<EnumValueDefinition> {
        let description = if self.at_string() {
            Some(self.parse_string_value()?)
        } else {
            None
        };
        let name = self.parse_enum_value_name()?;
        let start_span = description.as_ref().map_or(name.span, |d| d.span);
        let directives = self.parse_directives(true);
        let end_span = directives.last().map_or(name.span, |d| d.span);
        Some(EnumValueDefinition {
            description,
            name,
            directives,
            span: start_span.merge(end_span),
        })
    }

    fn parse_enum_value_name(&mut self) -> Option<Name> {
        let name = self.parse_name()?;
        if matches!(name.value.as_str(), "true" | "false" | "null") {
            self.push_error(
                ErrorKind::InvalidSyntax,
                format!("enum value cannot be named '{}'", name.value),
                name.span,
            );
            return None;
        }
        Some(name)
    }

    fn parse_input_object_type_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<InputObjectTypeDefinition> {
        let kw = self.expect_keyword("input")?;
        let start_span = description.as_ref().map_or(kw.span, |d| d.span);
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (fields, fields_end) = self.parse_input_fields_definition();
        if let Some(sp) = fields_end {
            end_span = sp;
        }

        Some(InputObjectTypeDefinition {
            description,
            name,
            directives,
            fields,
            span: start_span.merge(end_span),
        })
    }

    fn parse_input_fields_definition(&mut self) -> (Vec<InputValueDefinition>, Option<Span>) {
        let Some(open) = self.eat(TokenKind::BraceL) else {
            return (Vec::new(), None);
        };

        let mut fields = Vec::new();
        if self.at(TokenKind::BraceR) {
            let close = self.advance();
            self.push_error(
                ErrorKind::InvalidSyntax,
                "input fields definition block cannot be empty",
                open.span.merge(close.span),
            );
            return (fields, Some(close.span));
        }

        while !self.at(TokenKind::BraceR) && !self.at(TokenKind::Eof) {
            let before = self.token_index;
            if let Some(field) = self.parse_input_value_definition() {
                fields.push(field);
            } else {
                self.recover_until(before, TokenKind::BraceR, |p| {
                    p.at_string() || (p.at(TokenKind::Name) && p.peek().kind == TokenKind::Colon)
                });
            }
        }

        let close_span = self.expect(TokenKind::BraceR).map(|t| t.span);
        (fields, close_span)
    }

    fn parse_directive_definition(
        &mut self,
        description: Option<StringValue>,
    ) -> Option<DirectiveDefinition> {
        let kw = self.expect_keyword("directive")?;
        let start_span = description.as_ref().map_or(kw.span, |d| d.span);
        self.expect(TokenKind::At)?;
        let name = self.parse_name()?;
        let (arguments, _) = self.parse_arguments_definition();
        let directives = self.parse_directives(true);
        let repeatable = self.eat_keyword("repeatable").is_some();
        self.expect_keyword("on")?;
        let locations = self.parse_directive_locations()?;
        let end_span = locations.last().map_or(name.span, |l| l.span);

        Some(DirectiveDefinition {
            description,
            name,
            arguments,
            directives,
            repeatable,
            locations,
            span: start_span.merge(end_span),
        })
    }

    fn parse_directive_locations(&mut self) -> Option<Vec<DirectiveLocation>> {
        // Optional leading `|` per spec.
        self.eat(TokenKind::Pipe);

        let mut locations = Vec::new();
        locations.push(self.parse_directive_location()?);

        while self.eat(TokenKind::Pipe).is_some() {
            if let Some(loc) = self.parse_directive_location() {
                locations.push(loc);
            } else {
                break;
            }
        }
        Some(locations)
    }

    fn parse_directive_location(&mut self) -> Option<DirectiveLocation> {
        let tok = self.expect(TokenKind::Name)?;
        if let Some(kind) = DirectiveLocationKind::from_str_name(tok.text) {
            Some(DirectiveLocation {
                kind,
                span: tok.span,
            })
        } else {
            self.push_error(
                ErrorKind::InvalidSyntax,
                format!("unknown directive location '{}'", tok.text),
                tok.span,
            );
            None
        }
    }

    // -------------------------------------------------------------------------
    // Type System Extensions
    // -------------------------------------------------------------------------

    fn parse_extension(&mut self) -> Option<Definition> {
        let extend_kw = self.expect_keyword("extend")?;
        if !self.at(TokenKind::Name) {
            let tok = self.current;
            self.error_unexpected(
                tok,
                "'schema', 'scalar', 'type', 'interface', 'union', 'enum', 'input', or 'directive'",
            );
            return None;
        }

        match self.current.text {
            "schema" => self
                .parse_schema_extension(extend_kw.span)
                .map(Definition::SchemaExtension),
            "scalar" => self
                .parse_scalar_type_extension(extend_kw.span)
                .map(|t| Definition::TypeExtension(TypeExtension::Scalar(t))),
            "type" => self
                .parse_object_type_extension(extend_kw.span)
                .map(|t| Definition::TypeExtension(TypeExtension::Object(t))),
            "interface" => self
                .parse_interface_type_extension(extend_kw.span)
                .map(|t| Definition::TypeExtension(TypeExtension::Interface(t))),
            "union" => self
                .parse_union_type_extension(extend_kw.span)
                .map(|t| Definition::TypeExtension(TypeExtension::Union(t))),
            "enum" => self
                .parse_enum_type_extension(extend_kw.span)
                .map(|t| Definition::TypeExtension(TypeExtension::Enum(t))),
            "input" => self
                .parse_input_object_type_extension(extend_kw.span)
                .map(|t| Definition::TypeExtension(TypeExtension::InputObject(t))),
            "directive" => self
                .parse_directive_extension(extend_kw.span)
                .map(Definition::DirectiveExtension),
            _ => {
                let tok = self.current;
                self.error_unexpected(
                    tok,
                    "'schema', 'scalar', 'type', 'interface', 'union', 'enum', 'input', or 'directive'",
                );
                None
            }
        }
    }

    fn parse_directive_extension(&mut self, extend_span: Span) -> Option<DirectiveExtension> {
        self.expect_keyword("directive")?;
        self.expect(TokenKind::At)?;
        let name = self.parse_name()?;
        let directives = self.parse_directives(true);
        let end_span = directives.last().map_or(name.span, |d| d.span);
        let span = extend_span.merge(end_span);

        if directives.is_empty() {
            self.push_error(
                ErrorKind::InvalidSyntax,
                format!(
                    "directive extension '@{}' must specify at least one directive",
                    name.value
                ),
                span,
            );
        }

        Some(DirectiveExtension {
            name,
            directives,
            span,
        })
    }

    fn parse_schema_extension(&mut self, extend_span: Span) -> Option<SchemaExtension> {
        let kw = self.expect_keyword("schema")?;
        let directives = self.parse_directives(true);
        let mut end_span = directives.last().map_or(kw.span, |d| d.span);

        let mut has_ops_block = false;
        let root_operation_types = if self.at(TokenKind::BraceL) {
            has_ops_block = true;
            let (ops, brace_end) = self.parse_root_operation_types_required()?;
            end_span = brace_end;
            ops
        } else {
            Vec::new()
        };

        let span = extend_span.merge(end_span);
        if directives.is_empty() && !has_ops_block {
            self.push_error(
                ErrorKind::InvalidSyntax,
                "schema extension must specify directives or root operation types",
                span,
            );
        }

        Some(SchemaExtension {
            directives,
            root_operation_types,
            span,
        })
    }

    fn parse_scalar_type_extension(&mut self, extend_span: Span) -> Option<ScalarTypeExtension> {
        self.expect_keyword("scalar")?;
        let name = self.parse_name()?;
        let directives = self.parse_directives(true);
        let end_span = directives.last().map_or(name.span, |d| d.span);
        let span = extend_span.merge(end_span);

        if directives.is_empty() {
            self.push_error(
                ErrorKind::InvalidSyntax,
                format!(
                    "scalar extension '{}' must specify at least one directive",
                    name.value
                ),
                span,
            );
        }

        Some(ScalarTypeExtension {
            name,
            directives,
            span,
        })
    }

    fn parse_object_type_extension(&mut self, extend_span: Span) -> Option<ObjectTypeExtension> {
        self.expect_keyword("type")?;
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let implements = self.parse_implements_interfaces();
        if let Some(last) = implements.last() {
            end_span = last.span;
        }

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (fields, fields_end) = self.parse_fields_definition();
        if let Some(sp) = fields_end {
            end_span = sp;
        }

        let span = extend_span.merge(end_span);
        if implements.is_empty() && directives.is_empty() && fields_end.is_none() {
            self.push_error(
                ErrorKind::InvalidSyntax,
                format!(
                    "object type extension '{}' must specify implements, directives, or fields",
                    name.value
                ),
                span,
            );
        }

        Some(ObjectTypeExtension {
            name,
            implements,
            directives,
            fields,
            span,
        })
    }

    fn parse_interface_type_extension(
        &mut self,
        extend_span: Span,
    ) -> Option<InterfaceTypeExtension> {
        self.expect_keyword("interface")?;
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let implements = self.parse_implements_interfaces();
        if let Some(last) = implements.last() {
            end_span = last.span;
        }

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (fields, fields_end) = self.parse_fields_definition();
        if let Some(sp) = fields_end {
            end_span = sp;
        }

        let span = extend_span.merge(end_span);
        if implements.is_empty() && directives.is_empty() && fields_end.is_none() {
            self.push_error(
                ErrorKind::InvalidSyntax,
                format!(
                    "interface extension '{}' must specify implements, directives, or fields",
                    name.value
                ),
                span,
            );
        }

        Some(InterfaceTypeExtension {
            name,
            implements,
            directives,
            fields,
            span,
        })
    }

    fn parse_union_type_extension(&mut self, extend_span: Span) -> Option<UnionTypeExtension> {
        self.expect_keyword("union")?;
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (member_types, has_members_clause) = self.parse_union_member_types();
        if let Some(last) = member_types.last() {
            end_span = last.span;
        }

        let span = extend_span.merge(end_span);
        if directives.is_empty() && !has_members_clause {
            self.push_error(
                ErrorKind::InvalidSyntax,
                format!(
                    "union extension '{}' must specify directives or member types",
                    name.value
                ),
                span,
            );
        }

        Some(UnionTypeExtension {
            name,
            directives,
            member_types,
            span,
        })
    }

    fn parse_enum_type_extension(&mut self, extend_span: Span) -> Option<EnumTypeExtension> {
        self.expect_keyword("enum")?;
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (values, values_end) = self.parse_enum_values_definition();
        if let Some(sp) = values_end {
            end_span = sp;
        }

        let span = extend_span.merge(end_span);
        if directives.is_empty() && values_end.is_none() {
            self.push_error(
                ErrorKind::InvalidSyntax,
                format!(
                    "enum extension '{}' must specify directives or enum values",
                    name.value
                ),
                span,
            );
        }

        Some(EnumTypeExtension {
            name,
            directives,
            values,
            span,
        })
    }

    fn parse_input_object_type_extension(
        &mut self,
        extend_span: Span,
    ) -> Option<InputObjectTypeExtension> {
        self.expect_keyword("input")?;
        let name = self.parse_name()?;
        let mut end_span = name.span;

        let directives = self.parse_directives(true);
        if let Some(last) = directives.last() {
            end_span = last.span;
        }

        let (fields, fields_end) = self.parse_input_fields_definition();
        if let Some(sp) = fields_end {
            end_span = sp;
        }

        let span = extend_span.merge(end_span);
        if directives.is_empty() && fields_end.is_none() {
            self.push_error(
                ErrorKind::InvalidSyntax,
                format!(
                    "input object extension '{}' must specify directives or input fields",
                    name.value
                ),
                span,
            );
        }

        Some(InputObjectTypeExtension {
            name,
            directives,
            fields,
            span,
        })
    }

    // -------------------------------------------------------------------------
    // Recovery Helpers
    // -------------------------------------------------------------------------

    /// Advance past invalid tokens inside a delimited construct until reaching
    /// `closing`, `Eof`, or a token for which `is_item_start` holds, always
    /// guaranteeing forward progress past `before_index`.
    fn recover_until<F>(&mut self, before_index: usize, closing: TokenKind, mut is_item_start: F)
    where
        F: FnMut(&mut Self) -> bool,
    {
        if self.token_index == before_index && !self.at(closing) && !self.at(TokenKind::Eof) {
            self.advance();
        }
        while !self.at(closing) && !self.at(TokenKind::Eof) {
            if is_item_start(self) {
                break;
            }
            self.advance();
        }
    }

    /// Skip tokens until the matching closing delimiter when recursion limit is exceeded.
    fn skip_balanced(&mut self, open: TokenKind, close: TokenKind) {
        let mut depth = 1usize;
        while !self.at(TokenKind::Eof) && depth > 0 {
            if self.current.kind == open {
                depth += 1;
                self.advance();
            } else if self.current.kind == close {
                depth -= 1;
                self.advance();
            } else {
                self.advance();
            }
        }
    }
}

fn next_valid_token<'src>(
    lexer: &mut Lexer<'src>,
    errors: &mut Vec<ParseError>,
    token_count: &mut usize,
    max_errors: usize,
    max_tokens: Option<usize>,
) -> Token<'src> {
    loop {
        match lexer.next_token() {
            Ok(tok) => {
                if tok.kind != TokenKind::Eof {
                    if let Some(limit) = max_tokens
                        && *token_count >= limit
                    {
                        if errors.len() < max_errors {
                            errors.push(ParseError::new(
                                ErrorKind::TokenLimitExceeded,
                                format!(
                                    "document contains more than {limit} tokens; parsing aborted"
                                ),
                                tok.span,
                                lexer.source(),
                            ));
                        }
                        return Token {
                            kind: TokenKind::Eof,
                            span: tok.span,
                            text: "",
                        };
                    }
                    *token_count += 1;
                }
                return tok;
            }
            Err(err) => {
                let abort = err.kind == ErrorKind::CommentLimitExceeded;
                let span = err.span;
                if errors.len() < max_errors {
                    errors.push(err);
                }
                if abort {
                    return Token {
                        kind: TokenKind::Eof,
                        span,
                        text: "",
                    };
                }
            }
        }
    }
}

fn is_value_start(parser: &mut Parser<'_>) -> bool {
    matches!(
        parser.current.kind,
        TokenKind::Dollar
            | TokenKind::Int
            | TokenKind::Float
            | TokenKind::String
            | TokenKind::BlockString
            | TokenKind::Name
            | TokenKind::BracketL
            | TokenKind::BraceL
    )
}

fn is_top_level_keyword(s: &str) -> bool {
    matches!(
        s,
        "query"
            | "mutation"
            | "subscription"
            | "fragment"
            | "schema"
            | "scalar"
            | "type"
            | "interface"
            | "union"
            | "enum"
            | "input"
            | "directive"
            | "extend"
    )
}

fn is_describable_keyword(s: &str) -> bool {
    matches!(
        s,
        "schema"
            | "scalar"
            | "type"
            | "interface"
            | "union"
            | "enum"
            | "input"
            | "directive"
            | "query"
            | "mutation"
            | "subscription"
            | "fragment"
    )
}
