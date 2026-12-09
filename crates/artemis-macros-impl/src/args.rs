//! Attribute argument parsing shared by every macro.
//!
//! The grammar is a comma-separated list of:
//!
//! - positional items: an identifier (`Product`, `batch`), a dotted pair
//!   (`Product.warehouse`) or a string literal (`"warehouseCode"`);
//! - `key = value` pairs, where the value is a string literal, a boolean,
//!   an array of string literals, or — for keys that take code — a type
//!   (`loader = ProductLoader`, `crate = my::server`) or an expression
//!   (`default = 10`, `serialize = my::serialize`).

use proc_macro2::{Spacing, Span, TokenStream, TokenTree};
use quote::ToTokens;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{Expr, Ident, Lit, LitBool, LitStr, Token, Type, bracketed};

/// A positional attribute argument.
#[derive(Clone)]
pub(crate) enum Positional {
    /// `a`.
    Ident(Ident),
    /// `a.b`.
    Dotted(Ident, Ident),
    /// `"a"`.
    Str(LitStr),
}

impl Positional {
    pub(crate) fn span(&self) -> Span {
        match self {
            Self::Ident(ident) | Self::Dotted(ident, _) => ident.span(),
            Self::Str(s) => s.span(),
        }
    }

    /// The single identifier, if this is one (`batch`).
    pub(crate) const fn as_ident(&self) -> Option<&Ident> {
        match self {
            Self::Ident(ident) => Some(ident),
            Self::Dotted(_, _) | Self::Str(_) => None,
        }
    }
}

/// The value of a `key = value` argument.
#[derive(Clone)]
pub(crate) enum Value {
    Str(LitStr),
    Bool(LitBool),
    StrList(Vec<LitStr>, Span),
    Type(Box<Type>),
    Expr(Box<Expr>),
}

impl Value {
    pub(crate) fn span(&self) -> Span {
        match self {
            Self::Str(s) => s.span(),
            Self::Bool(b) => b.span,
            Self::StrList(_, span) => *span,
            Self::Type(t) => t.span(),
            Self::Expr(e) => e.span(),
        }
    }
}

/// A `key = value` argument, or a bare `key` flag (`value` is `None`).
#[derive(Clone)]
pub(crate) struct Named {
    pub(crate) key: Ident,
    pub(crate) value: Value,
}

/// Parsed attribute arguments.
#[derive(Clone, Default)]
pub(crate) struct Args {
    pub(crate) positional: Vec<Positional>,
    pub(crate) named: Vec<Named>,
}

/// Compare an identifier against an ASCII key (matching both `key` and
/// `r#key`) without heap allocation.
fn ident_eq_key(ident: &Ident, key: &str) -> bool {
    if ident == key {
        return true;
    }
    let mut buf = [0u8; 32];
    if key.len() + 2 <= buf.len() {
        buf[0] = b'r';
        buf[1] = b'#';
        buf[2..2 + key.len()].copy_from_slice(key.as_bytes());
        if let Ok(raw) = std::str::from_utf8(&buf[..2 + key.len()]) {
            return ident == raw;
        }
    }
    ident.unraw() == key
}

/// Keys whose value is an expression.
fn is_expr_key(ident: &Ident) -> bool {
    ident_eq_key(ident, "default")
        || ident_eq_key(ident, "serialize")
        || ident_eq_key(ident, "parse")
}

/// Keys whose value is a type or path.
fn is_type_key(ident: &Ident) -> bool {
    ident_eq_key(ident, "loader") || ident_eq_key(ident, "crate")
}

impl Parse for Args {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self::default();
        while !input.is_empty() {
            if input.peek(LitStr) {
                args.positional.push(Positional::Str(input.parse()?));
            } else {
                let ident = input.call(Ident::parse_any).map_err(|e| {
                    syn::Error::new(
                        e.span(),
                        "expected a name, `Type.field`, a string literal, or `key = value`",
                    )
                })?;
                if input.peek(Token![=]) {
                    input.parse::<Token![=]>()?;
                    let value = if is_expr_key(&ident) {
                        Value::Expr(Box::new(input.parse()?))
                    } else if is_type_key(&ident) {
                        Value::Type(Box::new(input.parse()?))
                    } else if input.peek(LitStr) {
                        Value::Str(input.parse()?)
                    } else if input.peek(LitBool) {
                        Value::Bool(input.parse()?)
                    } else if input.peek(syn::token::Bracket) {
                        let content;
                        let bracket = bracketed!(content in input);
                        let items =
                            content.parse_terminated(<LitStr as Parse>::parse, Token![,])?;
                        Value::StrList(items.into_iter().collect(), bracket.span.join())
                    } else {
                        let key = ident.unraw();
                        return Err(
                            input.error(format!("expected a string literal after `{key} =`"))
                        );
                    };
                    args.named.push(Named { key: ident, value });
                } else if input.peek(Token![.]) {
                    input.parse::<Token![.]>()?;
                    let field = input.call(Ident::parse_any)?;
                    args.positional.push(Positional::Dotted(ident, field));
                } else {
                    args.positional.push(Positional::Ident(ident));
                }
            }
            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(args)
    }
}

/// Fast path for simple attribute arguments (`Ident`, `Type.field`, `"str"`,
/// `key = "str"`, `key = true|false`), scanning `TokenTree` directly without
/// building a `syn::buffer::TokenBuffer`. Returns `None` for expressions,
/// types, bracketed lists, or any syntax error so `syn::parse2` handles them
/// with identical diagnostics and spans.
fn try_parse_fast(tokens: &TokenStream) -> Option<Args> {
    let mut args = Args::default();
    let mut iter = tokens.clone().into_iter().peekable();
    while let Some(tt) = iter.next() {
        match tt {
            TokenTree::Literal(lit) => match Lit::new(lit) {
                Lit::Str(s) => args.positional.push(Positional::Str(s)),
                _ => return None,
            },
            TokenTree::Ident(ident) => match iter.peek() {
                Some(TokenTree::Punct(p))
                    if p.as_char() == '=' && p.spacing() == Spacing::Alone =>
                {
                    if is_expr_key(&ident) || is_type_key(&ident) {
                        return None;
                    }
                    iter.next();
                    let value = match iter.next()? {
                        TokenTree::Literal(lit) => match Lit::new(lit) {
                            Lit::Str(s) => Value::Str(s),
                            _ => return None,
                        },
                        TokenTree::Ident(b) if b == "true" => {
                            Value::Bool(LitBool::new(true, b.span()))
                        }
                        TokenTree::Ident(b) if b == "false" => {
                            Value::Bool(LitBool::new(false, b.span()))
                        }
                        _ => return None,
                    };
                    args.named.push(Named { key: ident, value });
                }
                Some(TokenTree::Punct(p))
                    if p.as_char() == '.' && p.spacing() == Spacing::Alone =>
                {
                    iter.next();
                    let TokenTree::Ident(field) = iter.next()? else {
                        return None;
                    };
                    args.positional.push(Positional::Dotted(ident, field));
                }
                _ => args.positional.push(Positional::Ident(ident)),
            },
            _ => return None,
        }
        match iter.peek() {
            None => break,
            Some(TokenTree::Punct(p)) if p.as_char() == ',' && p.spacing() == Spacing::Alone => {
                iter.next();
            }
            _ => return None,
        }
    }
    Some(args)
}

impl Args {
    /// Parse the arguments of an attribute macro invocation.
    pub(crate) fn parse_tokens(tokens: TokenStream) -> syn::Result<Self> {
        if tokens.is_empty() {
            return Ok(Self::default());
        }
        if let Some(args) = try_parse_fast(&tokens) {
            return Ok(args);
        }
        syn::parse2(tokens)
    }

    /// Parse the arguments of a helper attribute (`#[arg("x")]`, `#[data]`).
    pub(crate) fn from_attr(attr: &syn::Attribute) -> syn::Result<Self> {
        match &attr.meta {
            syn::Meta::Path(_) => Ok(Self::default()),
            syn::Meta::List(list) => {
                if list.tokens.is_empty() {
                    return Ok(Self::default());
                }
                if let Some(args) = try_parse_fast(&list.tokens) {
                    return Ok(args);
                }
                list.parse_args()
            }
            syn::Meta::NameValue(nv) => Err(syn::Error::new_spanned(
                nv,
                format!(
                    "use `#[{}(...)]` instead of `=`",
                    attr.path().to_token_stream()
                ),
            )),
        }
    }

    /// Error for every named argument whose key is not in `allowed`, and
    /// for unexpected positional arguments beyond `max_positional`.
    pub(crate) fn check(
        &self,
        what: &str,
        allowed: &[&str],
        max_positional: usize,
    ) -> syn::Result<()> {
        if self.named.is_empty() && self.positional.len() <= max_positional {
            return Ok(());
        }
        let mut errors = crate::diag::Errors::default();
        for (i, n) in self.named.iter().enumerate() {
            // Fast path: check allowed directly without allocating a String.
            let is_allowed = allowed.iter().any(|&k| n.key == k);
            let is_dup = self.named[..i]
                .iter()
                .any(|m| m.key == n.key || m.key.unraw() == n.key.unraw());
            if is_dup {
                let key = n.key.unraw();
                errors.at(n.key.span(), format!("`{key}` is given twice"));
                continue;
            }
            if !is_allowed && !allowed.iter().any(|&k| ident_eq_key(&n.key, k)) {
                let key = n.key.unraw().to_string();
                let expected = if allowed.is_empty() {
                    String::from("it takes no `key = value` arguments")
                } else {
                    format!(
                        "expected one of: {}",
                        allowed
                            .iter()
                            .map(|a| format!("`{a}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                errors.at(
                    n.key.span(),
                    format!(
                        "unknown argument `{key}` for {what}{}; {expected}",
                        crate::names::did_you_mean(&key, allowed.iter().copied())
                    ),
                );
            }
        }
        for p in self.positional.iter().skip(max_positional) {
            errors.at(p.span(), format!("unexpected argument for {what}"));
        }
        errors.finish()
    }

    /// The value of `key`, if given (`check` rejects a key given twice).
    pub(crate) fn get(&self, key: &str) -> Option<&Named> {
        self.named
            .iter()
            .rev()
            .find(|n| n.key == key || ident_eq_key(&n.key, key))
    }

    /// A string-valued `key` (borrowed).
    pub(crate) fn str_ref(&self, key: &str) -> syn::Result<Option<&LitStr>> {
        match self.get(key) {
            None => Ok(None),
            Some(Named {
                value: Value::Str(s),
                ..
            }) => Ok(Some(s)),
            Some(n) => Err(syn::Error::new(
                n.value.span(),
                format!("`{key}` takes a string literal"),
            )),
        }
    }

    /// A string-valued `key`.
    pub(crate) fn str(&self, key: &str) -> syn::Result<Option<LitStr>> {
        Ok(self.str_ref(key)?.cloned())
    }

    /// `key = "sku"` (single key field) or `key = ["region", "number"]` (tuple key)
    /// on a declarative `#[entity(..., loader = L)]`.
    pub(crate) fn key_spec(&self) -> syn::Result<Option<Vec<LitStr>>> {
        let Some(named) = self.get("key") else {
            return Ok(None);
        };
        match &named.value {
            Value::Str(s) => {
                if s.value().is_empty() {
                    return Err(syn::Error::new(
                        s.span(),
                        "`key` field name cannot be empty",
                    ));
                }
                Ok(Some(vec![s.clone()]))
            }
            Value::StrList(items, span) => {
                if items.is_empty() {
                    return Err(syn::Error::new(
                        *span,
                        "`key` must name at least one field, e.g. `key = \"sku\"` or `key = [\"region\", \"number\"]`",
                    ));
                }
                if let [only] = items.as_slice() {
                    return Err(syn::Error::new(
                        *span,
                        format!(
                            "use `key = \"{}\"` for a single key field (`key = [\"a\", \"b\"]` builds a tuple key)",
                            only.value()
                        ),
                    ));
                }
                let mut seen: Vec<String> = Vec::with_capacity(items.len());
                for item in items {
                    let val = item.value();
                    if val.is_empty() {
                        return Err(syn::Error::new(
                            item.span(),
                            "`key` field name cannot be empty",
                        ));
                    }
                    if seen.iter().any(|s| s == &val) {
                        return Err(syn::Error::new(
                            item.span(),
                            format!("duplicate key field `{val}`"),
                        ));
                    }
                    seen.push(val);
                }
                Ok(Some(items.clone()))
            }
            other => Err(syn::Error::new(
                other.span(),
                "`key` takes a field name (`key = \"sku\"`) or a list of field names (`key = [\"region\", \"number\"]`)",
            )),
        }
    }

    /// A type-valued `key`.
    pub(crate) fn ty(&self, key: &str) -> Option<&Type> {
        match self.get(key) {
            Some(Named {
                value: Value::Type(t),
                ..
            }) => Some(t),
            _ => None,
        }
    }

    /// An expression-valued `key`.
    pub(crate) fn expr(&self, key: &str) -> Option<&Expr> {
        match self.get(key) {
            Some(Named {
                value: Value::Expr(e),
                ..
            }) => Some(e),
            _ => None,
        }
    }

    /// Whether the bare flag `name` is among the positional arguments.
    pub(crate) fn flag(&self, name: &str) -> Option<Span> {
        self.positional
            .iter()
            .filter_map(Positional::as_ident)
            .find(|i| *i == name)
            .map(Ident::span)
    }

    /// The `name` of a helper attribute: `#[arg("x")]` or `#[arg(name = "x")]`.
    pub(crate) fn name(&self, what: &str) -> syn::Result<Option<LitStr>> {
        use crate::forms::{NameRule, Naming, NamingError, Pos1, decide_naming};
        self.check(what, &["name"], 1)?;
        let key = self.str("name")?;
        let first = self.positional.first();
        match decide_naming(NameRule::Helper, Pos1::of(first), key.is_some()) {
            Naming::Positional => match first {
                Some(Positional::Str(s)) => Ok(Some(s.clone())),
                _ => unreachable!("decided from a positional string"),
            },
            Naming::Key => Ok(key),
            Naming::Default => Ok(None),
            Naming::Error(NamingError::Twice) => Err(syn::Error::new(
                key.map_or_else(Span::call_site, |k| k.span()),
                format!("{what} is named twice: keep either the string or `name = \"...\"`"),
            )),
            Naming::Error(_) => Err(syn::Error::new(
                first.map_or_else(Span::call_site, Positional::span),
                format!("{what} takes a name as a string literal, e.g. {what}(\"updatedSince\")"),
            )),
        }
    }
}
