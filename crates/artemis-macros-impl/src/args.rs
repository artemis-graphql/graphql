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

use proc_macro2::{Span, TokenStream};
use quote::ToTokens;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{Expr, Ident, LitBool, LitStr, Token, Type, bracketed};

/// A positional attribute argument.
#[derive(Clone)]
pub(crate) enum Positional {
    /// `a` or `a.b`.
    Path(Vec<Ident>),
    /// `"a"`.
    Str(LitStr),
}

impl Positional {
    pub(crate) fn span(&self) -> Span {
        match self {
            Self::Path(idents) => idents[0].span(),
            Self::Str(s) => s.span(),
        }
    }

    /// The single identifier, if this is one (`batch`).
    pub(crate) fn as_ident(&self) -> Option<&Ident> {
        match self {
            Self::Path(idents) if idents.len() == 1 => Some(&idents[0]),
            _ => None,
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
                    args.positional.push(Positional::Path(vec![ident, field]));
                } else {
                    args.positional.push(Positional::Path(vec![ident]));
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

impl Args {
    /// Parse the arguments of an attribute macro invocation.
    pub(crate) fn parse_tokens(tokens: TokenStream) -> syn::Result<Self> {
        syn::parse2(tokens)
    }

    /// Parse the arguments of a helper attribute (`#[arg("x")]`, `#[data]`).
    pub(crate) fn from_attr(attr: &syn::Attribute) -> syn::Result<Self> {
        match &attr.meta {
            syn::Meta::Path(_) => Ok(Self::default()),
            syn::Meta::List(list) => list.parse_args(),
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

    /// A string-valued `key`.
    pub(crate) fn str(&self, key: &str) -> syn::Result<Option<LitStr>> {
        match self.get(key) {
            None => Ok(None),
            Some(Named {
                value: Value::Str(s),
                ..
            }) => Ok(Some(s.clone())),
            Some(n) => Err(syn::Error::new(
                n.value.span(),
                format!("`{key}` takes a string literal"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use quote::quote;

    fn parse(tokens: TokenStream) -> Args {
        Args::parse_tokens(tokens).unwrap()
    }

    #[test]
    fn positional_forms() {
        let a = parse(quote!(Product.warehouse, batch, "x"));
        assert_eq!(a.positional.len(), 3);
        match &a.positional[0] {
            Positional::Path(p) => assert_eq!(
                p.iter().map(ToString::to_string).collect::<Vec<_>>(),
                ["Product", "warehouse"]
            ),
            Positional::Str(_) => panic!("expected a path"),
        }
        assert!(a.flag("batch").is_some());
        assert!(a.flag("loader").is_none());
        assert!(matches!(&a.positional[2], Positional::Str(s) if s.value() == "x"));
    }

    #[test]
    fn named_values() {
        let a = parse(quote!(
            name = "productById",
            schema = ["a.graphql", "b.graphql"],
            loader = ProductLoader<String>,
            crate = ::my::server,
            default = 1 + 2,
            flag = true,
        ));
        assert_eq!(a.str("name").unwrap().unwrap().value(), "productById");
        assert!(matches!(&a.get("schema").unwrap().value, Value::StrList(l, _) if l.len() == 2));
        assert!(a.ty("loader").is_some());
        assert!(a.ty("crate").is_some());
        assert!(a.expr("default").is_some());
        assert!(matches!(&a.get("flag").unwrap().value, Value::Bool(b) if b.value));
        assert!(a.str("loader").is_err());
    }

    #[test]
    fn unknown_keys_are_reported_with_suggestions() {
        let a = parse(quote!(nmae = "x"));
        let err = a.check("#[query]", &["name", "schema"], 0).unwrap_err();
        assert_eq!(
            err.to_string(),
            "unknown argument `nmae` for #[query] (did you mean `name`?); expected one of: `name`, `schema`"
        );
        let a = parse(quote!(Foo));
        let err = a.check("#[query]", &["name"], 0).unwrap_err();
        assert_eq!(err.to_string(), "unexpected argument for #[query]");
    }

    #[test]
    fn syntax_errors() {
        assert!(Args::parse_tokens(quote!(name = 3)).is_err());
        assert!(Args::parse_tokens(quote!(a b)).is_err());
        assert!(Args::parse_tokens(quote!(42)).is_err());
    }

    #[test]
    fn helper_names() {
        let attr: syn::Attribute = syn::parse_quote!(#[arg("updatedSince")]);
        let a = Args::from_attr(&attr).unwrap();
        assert_eq!(a.name("#[arg]").unwrap().unwrap().value(), "updatedSince");
        let attr: syn::Attribute = syn::parse_quote!(#[arg(name = "x")]);
        assert_eq!(
            Args::from_attr(&attr)
                .unwrap()
                .name("#[arg]")
                .unwrap()
                .unwrap()
                .value(),
            "x"
        );
        let attr: syn::Attribute = syn::parse_quote!(#[arg]);
        assert!(
            Args::from_attr(&attr)
                .unwrap()
                .name("#[arg]")
                .unwrap()
                .is_none()
        );
        let attr: syn::Attribute = syn::parse_quote!(#[arg = "x"]);
        assert!(Args::from_attr(&attr).is_err());
        let attr: syn::Attribute = syn::parse_quote!(#[arg(x)]);
        assert!(Args::from_attr(&attr).unwrap().name("#[arg]").is_err());
    }
}
