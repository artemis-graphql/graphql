//! Expansion logic for `artemis-code-first-macros` (`#[object]`, `SimpleObject`,
//! `InputObject`, `Enum`, `Union`, `Interface`, `Scalar`).
//!
//! Every expansion targets `artemis-code-first`'s public runtime API
//! (`GraphQLType`, `OutputType`, `InputType`, `ObjectType`, `ComplexObject`,
//! `ObjectExtension`, `SubscriptionType`, `TypeRegistry`) and `artemis-server`'s
//! `ServerBuilder`.

mod derives;
mod object;

use proc_macro2::{Delimiter, Spacing, Span, TokenStream};
use quote::ToTokens;
use syn::meta::ParseNestedMeta;
use syn::{Attribute, Expr, Lit, LitBool, LitStr, Meta, Type};

use crate::diag::Errors;
use crate::emit::{self, CratePath};

/// `#[object]` on an inherent `impl` block.
pub fn object(attr: TokenStream, item: TokenStream) -> TokenStream {
    object::expand(attr, item)
}

/// `#[derive(SimpleObject)]`.
pub fn derive_simple_object(item: TokenStream) -> TokenStream {
    derives::simple_object(item)
}

/// `#[derive(InputObject)]`.
pub fn derive_input_object(item: TokenStream) -> TokenStream {
    derives::input_object(item)
}

/// `#[derive(Enum)]`.
pub fn derive_enum(item: TokenStream) -> TokenStream {
    derives::enumeration(item)
}

/// `#[derive(Union)]`.
pub fn derive_union(item: TokenStream) -> TokenStream {
    derives::union(item)
}

/// `#[derive(Interface)]`.
pub fn derive_interface(item: TokenStream) -> TokenStream {
    derives::interface(item)
}

/// `#[derive(Scalar)]`.
pub fn derive_scalar(item: TokenStream) -> TokenStream {
    derives::scalar(item)
}

/// Path to `artemis_code_first` (`::artemis_code_first` or custom `crate = ...`).
#[derive(Clone)]
pub(crate) struct CfCrate(Option<Type>);

impl CfCrate {
    pub(crate) const fn default_path() -> Self {
        Self(None)
    }

    pub(crate) fn set(&mut self, ty: Type) {
        self.0 = Some(ty);
    }

    pub(crate) fn emit(&self, out: &mut TokenStream, span: Span) {
        if let Some(ty) = &self.0 {
            ty.to_tokens(out);
        } else {
            emit::colon2(out, span);
            emit::ident(out, "artemis_code_first", span);
        }
    }

    /// Path to `artemis_server` via `artemis_code_first::__private::artemis_server`
    /// unless overridden by `server_crate = ...`.
    pub(crate) fn server<'a>(&'a self, server_override: Option<&'a Type>) -> CratePath<'a> {
        match server_override {
            Some(ty) => CratePath::Custom(ty),
            None => CratePath::CodeFirst(self.0.as_ref()),
        }
    }
}

impl ToTokens for CfCrate {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.emit(tokens, Span::call_site());
    }
}

/// A parsed federation or standard directive attached to a GraphQL item.
#[derive(Clone)]
pub(crate) enum Directive {
    Deprecated(Option<String>),
    Key {
        fields: LitStr,
        resolvable: Option<bool>,
    },
    Shareable,
    External,
    Requires(LitStr),
    Provides(LitStr),
    OverrideFrom {
        from: LitStr,
        label: Option<LitStr>,
    },
    Inaccessible,
    Tag(LitStr),
    InterfaceObject,
    OneOf,
    SpecifiedBy(LitStr),
    Raw(LitStr),
}

impl Directive {
    #[allow(clippy::too_many_lines)]
    pub(crate) fn emit(&self, cf: &CfCrate, out: &mut TokenStream) {
        let cs = Span::call_site();
        cf.emit(out, cs);
        emit::colon2(out, cs);
        emit::ident(out, "DirectiveMeta", cs);
        emit::colon2(out, cs);
        match self {
            Self::Deprecated(reason) => {
                emit::ident(out, "deprecated", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    if let Some(r) = reason {
                        emit::path(a, &["core", "option", "Option", "Some"], cs);
                        emit::group(a, Delimiter::Parenthesis, cs, |s| emit::str_lit(s, r, cs));
                    } else {
                        emit::path(a, &["core", "option", "Option"], cs);
                        emit::colon2(a, cs);
                        emit::punct(a, '<', Spacing::Alone, cs);
                        emit::punct(a, '&', Spacing::Alone, cs);
                        emit::ident(a, "str", cs);
                        emit::punct(a, '>', Spacing::Alone, cs);
                        emit::colon2(a, cs);
                        emit::ident(a, "None", cs);
                    }
                });
            }
            Self::Key { fields, resolvable } => {
                emit::ident(out, "key", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    fields.to_tokens(a);
                    emit::punct(a, ',', Spacing::Alone, cs);
                    match resolvable {
                        Some(b) => {
                            emit::path(a, &["core", "option", "Option", "Some"], cs);
                            emit::group(a, Delimiter::Parenthesis, cs, |s| {
                                emit::ident(s, if *b { "true" } else { "false" }, cs);
                            });
                        }
                        None => emit::path(a, &["core", "option", "Option", "None"], cs),
                    }
                });
            }
            Self::Shareable => {
                emit::ident(out, "shareable", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |_| {});
            }
            Self::External => {
                emit::ident(out, "external", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |_| {});
            }
            Self::Requires(fields) => {
                emit::ident(out, "requires", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| fields.to_tokens(a));
            }
            Self::Provides(fields) => {
                emit::ident(out, "provides", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| fields.to_tokens(a));
            }
            Self::OverrideFrom { from, label } => {
                emit::ident(out, "override_from", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    from.to_tokens(a);
                    emit::punct(a, ',', Spacing::Alone, cs);
                    if let Some(l) = label {
                        emit::path(a, &["core", "option", "Option", "Some"], cs);
                        emit::group(a, Delimiter::Parenthesis, cs, |s| l.to_tokens(s));
                    } else {
                        emit::path(a, &["core", "option", "Option"], cs);
                        emit::colon2(a, cs);
                        emit::punct(a, '<', Spacing::Alone, cs);
                        emit::punct(a, '&', Spacing::Alone, cs);
                        emit::ident(a, "str", cs);
                        emit::punct(a, '>', Spacing::Alone, cs);
                        emit::colon2(a, cs);
                        emit::ident(a, "None", cs);
                    }
                });
            }
            Self::Inaccessible => {
                emit::ident(out, "inaccessible", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |_| {});
            }
            Self::Tag(name) => {
                emit::ident(out, "tag", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| name.to_tokens(a));
            }
            Self::InterfaceObject => {
                emit::ident(out, "interface_object", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |_| {});
            }
            Self::OneOf => {
                emit::ident(out, "one_of", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |_| {});
            }
            Self::SpecifiedBy(url) => {
                emit::ident(out, "specified_by", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| url.to_tokens(a));
            }
            Self::Raw(raw) => {
                emit::ident(out, "parse_raw", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| raw.to_tokens(a));
            }
        }
    }
}

/// Collected directives from `#[graphql(...)]` and `#[deprecated]`.
#[derive(Default, Clone)]
pub(crate) struct Directives {
    pub(crate) items: Vec<Directive>,
}

impl Directives {
    /// Parse a federation or standard directive meta item if recognized.
    /// Returns `Ok(true)` if consumed, `Ok(false)` if not a directive key.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn try_parse_meta(&mut self, meta: &ParseNestedMeta<'_>) -> syn::Result<bool> {
        let Some(id) = meta.path.get_ident() else {
            return Ok(false);
        };
        if id == "deprecation" {
            let reason = if meta.input.peek(syn::Token![=]) {
                let s: LitStr = meta.value()?.parse()?;
                Some(s.value())
            } else {
                None
            };
            self.items.push(Directive::Deprecated(reason));
            Ok(true)
        } else if id == "key" {
            if meta.input.peek(syn::Token![=]) {
                let fields: LitStr = meta.value()?.parse()?;
                self.items.push(Directive::Key {
                    fields,
                    resolvable: None,
                });
            } else {
                let mut fields: Option<LitStr> = None;
                let mut resolvable: Option<bool> = None;
                meta.parse_nested_meta(|nested| {
                    if nested.path.is_ident("fields") {
                        fields = Some(nested.value()?.parse()?);
                        Ok(())
                    } else if nested.path.is_ident("resolvable") {
                        let b: LitBool = nested.value()?.parse()?;
                        resolvable = Some(b.value);
                        Ok(())
                    } else {
                        Err(nested.error("expected `fields` or `resolvable` inside `key(...)`"))
                    }
                })?;
                let fields =
                    fields.ok_or_else(|| meta.error("`key(...)` requires `fields = \"...\"`"))?;
                self.items.push(Directive::Key { fields, resolvable });
            }
            Ok(true)
        } else if id == "shareable" {
            self.items.push(Directive::Shareable);
            Ok(true)
        } else if id == "external" {
            self.items.push(Directive::External);
            Ok(true)
        } else if id == "requires" {
            self.items.push(Directive::Requires(meta.value()?.parse()?));
            Ok(true)
        } else if id == "provides" {
            self.items.push(Directive::Provides(meta.value()?.parse()?));
            Ok(true)
        } else if id == "override_from" {
            if meta.input.peek(syn::Token![=]) {
                let from: LitStr = meta.value()?.parse()?;
                self.items
                    .push(Directive::OverrideFrom { from, label: None });
            } else {
                let mut from: Option<LitStr> = None;
                let mut label: Option<LitStr> = None;
                meta.parse_nested_meta(|nested| {
                    if nested.path.is_ident("from") {
                        from = Some(nested.value()?.parse()?);
                        Ok(())
                    } else if nested.path.is_ident("label") {
                        label = Some(nested.value()?.parse()?);
                        Ok(())
                    } else {
                        Err(nested.error("expected `from` or `label` inside `override_from(...)`"))
                    }
                })?;
                let from = from
                    .ok_or_else(|| meta.error("`override_from(...)` requires `from = \"...\"`"))?;
                self.items.push(Directive::OverrideFrom { from, label });
            }
            Ok(true)
        } else if id == "inaccessible" {
            self.items.push(Directive::Inaccessible);
            Ok(true)
        } else if id == "tag" {
            self.items.push(Directive::Tag(meta.value()?.parse()?));
            Ok(true)
        } else if id == "interface_object" {
            self.items.push(Directive::InterfaceObject);
            Ok(true)
        } else if id == "one_of" {
            self.items.push(Directive::OneOf);
            Ok(true)
        } else if id == "specified_by" {
            self.items
                .push(Directive::SpecifiedBy(meta.value()?.parse()?));
            Ok(true)
        } else if id == "directive" {
            self.items.push(Directive::Raw(meta.value()?.parse()?));
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Add `@deprecated` if a standard Rust `#[deprecated]` attribute is present
    /// and no explicit `deprecation` was already added.
    pub(crate) fn add_rust_deprecated(&mut self, attrs: &[Attribute]) {
        match extract_rust_deprecated(attrs) {
            RustDeprecation::None => {}
            RustDeprecation::Bare => self.items.push(Directive::Deprecated(None)),
            RustDeprecation::Reason(r) => self.items.push(Directive::Deprecated(Some(r))),
        }
    }

    /// Emit `.directive(...)` builder calls directly into `out`.
    pub(crate) fn emit_calls(&self, cf: &CfCrate, out: &mut TokenStream) {
        let cs = Span::call_site();
        for d in &self.items {
            emit::punct(out, '.', Spacing::Alone, cs);
            emit::ident(out, "directive", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| d.emit(cf, a));
        }
    }

    /// Emit comma-separated `DirectiveMeta` expressions directly into `out`.
    pub(crate) fn emit_vec_items(&self, cf: &CfCrate, out: &mut TokenStream) {
        let cs = Span::call_site();
        for (i, d) in self.items.iter().enumerate() {
            if i > 0 {
                emit::punct(out, ',', Spacing::Alone, cs);
            }
            d.emit(cf, out);
        }
    }
}

/// Extract concatenated `///` / `#[doc = "..."]` doc comments, trimmed cleanly.
pub(crate) fn extract_doc_comment(attrs: &[Attribute]) -> Option<String> {
    let mut out = String::new();
    let mut any = false;
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(expr_lit) = &nv.value
            && let Lit::Str(s) = &expr_lit.lit
        {
            let mut val = s.value();
            if any {
                out.push('\n');
                out.push_str(val.strip_prefix(' ').unwrap_or(&val));
            } else {
                any = true;
                if val.starts_with(' ') {
                    val.remove(0);
                }
                out = val;
            }
        }
    }
    if !any {
        return None;
    }
    let end = out.trim_end().len();
    out.truncate(end);
    let start = out.len() - out.trim_start().len();
    if start > 0 {
        out.drain(..start);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Parsed Rust `#[deprecated]` state.
pub(crate) enum RustDeprecation {
    None,
    Bare,
    Reason(String),
}

/// Extract Rust's standard `#[deprecated]` / `#[deprecated = "..."]` / `#[deprecated(note = "...")]`.
pub(crate) fn extract_rust_deprecated(attrs: &[Attribute]) -> RustDeprecation {
    for attr in attrs {
        if !attr.path().is_ident("deprecated") {
            continue;
        }
        match &attr.meta {
            Meta::Path(_) => return RustDeprecation::Bare,
            Meta::NameValue(nv) => {
                if let Expr::Lit(expr_lit) = &nv.value
                    && let Lit::Str(s) = &expr_lit.lit
                {
                    return RustDeprecation::Reason(s.value());
                }
                return RustDeprecation::Bare;
            }
            Meta::List(_) => {
                let mut note = None;
                let _ = attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("note") {
                        let s: LitStr = meta.value()?.parse()?;
                        note = Some(s.value());
                    } else if meta.input.peek(syn::Token![=]) {
                        let _: Expr = meta.value()?.parse()?;
                    }
                    Ok(())
                });
                return note.map_or(RustDeprecation::Bare, RustDeprecation::Reason);
            }
        }
    }
    RustDeprecation::None
}

/// Emit an `artemis_parser::Value` AST expression for a `default = <expr>`
/// attribute directly into `out`.
pub(crate) fn emit_default_expr_to_ast(
    expr: &Expr,
    cf: &CfCrate,
    server: CratePath<'_>,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    let emit_parse = |s: &str, out: &mut TokenStream| {
        cf.emit(out, cs);
        emit::colon2(out, cs);
        emit::ident(out, "parse_const_value", cs);
        emit::group(out, Delimiter::Parenthesis, cs, |a| emit::str_lit(a, s, cs));
    };
    let emit_fallback = |out: &mut TokenStream| {
        cf.emit(out, cs);
        emit::colon2(out, cs);
        emit::ident(out, "value_to_ast", cs);
        emit::group(out, Delimiter::Parenthesis, cs, |a| {
            emit::punct(a, '&', Spacing::Alone, cs);
            server.emit(a, cs);
            emit::colon2(a, cs);
            emit::ident(a, "IntoValue", cs);
            emit::colon2(a, cs);
            emit::ident(a, "into_value", cs);
            emit::group(a, Delimiter::Parenthesis, cs, |e| expr.to_tokens(e));
        });
    };
    match expr {
        Expr::Lit(el) => match &el.lit {
            Lit::Int(i) => emit_parse(i.base10_digits(), out),
            Lit::Float(f) => emit_parse(f.base10_digits(), out),
            Lit::Bool(b) => emit_parse(if b.value { "true" } else { "false" }, out),
            Lit::Str(s) => {
                cf.emit(out, cs);
                emit::colon2(out, cs);
                emit::ident(out, "ast_string", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| s.to_tokens(a));
            }
            _ => emit_fallback(out),
        },
        Expr::Unary(u) if matches!(u.op, syn::UnOp::Neg(_)) => {
            if let Expr::Lit(el) = u.expr.as_ref() {
                match &el.lit {
                    Lit::Int(i) => {
                        let s = format!("-{}", i.base10_digits());
                        emit_parse(&s, out);
                    }
                    Lit::Float(f) => {
                        let s = format!("-{}", f.base10_digits());
                        emit_parse(&s, out);
                    }
                    _ => emit_fallback(out),
                }
            } else {
                emit_fallback(out);
            }
        }
        _ => emit_fallback(out),
    }
}

/// Parse a `crate = ...` or `server_crate = ...` type from a nested meta value.
pub(crate) fn parse_crate_type(meta: &ParseNestedMeta<'_>) -> syn::Result<Type> {
    meta.value()?.parse()
}

/// Helper to push a `syn::Error` into `Errors`.
pub(crate) fn push_syn_err(errors: &mut Errors, err: syn::Error) {
    for e in err {
        errors.at(e.span(), e.to_string());
    }
}

/// Emit `.description("...")` directly into `out` when `desc` is `Some`.
pub(crate) fn emit_opt_desc(desc: Option<&str>, out: &mut TokenStream) {
    if let Some(d) = desc {
        let cs = Span::call_site();
        emit::punct(out, '.', Spacing::Alone, cs);
        emit::ident(out, "description", cs);
        emit::group(out, Delimiter::Parenthesis, cs, |a| emit::str_lit(a, d, cs));
    }
}

/// Validate a rename rule name for `rename_fields` / `rename_items` / `rename_all`.
pub(crate) fn parse_rename_rule(
    lit: &LitStr,
    errors: &mut Errors,
) -> Option<crate::names::RenameRule> {
    let val = lit.value();
    crate::names::RenameRule::parse(&val).or_else(|| {
        errors.at(
            lit.span(),
            format!(
                "unknown rename rule `{val}`; expected one of: {}",
                crate::names::RenameRule::ALL
                    .iter()
                    .map(|(n, _)| format!("\"{n}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
        None
    })
}

/// Helper to extract a raw-prefix-stripped identifier name without extra clones.
pub(crate) fn ident_name(ident: &syn::Ident) -> String {
    crate::names::strip_raw_owned(ident.to_string())
}
