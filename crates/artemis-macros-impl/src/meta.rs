//! Shared schema-metadata emission helpers used by both the unified derives
//! (`SimpleObject`, `InputObject`, `Enum`, `Scalar`) and the code-first-only
//! macros (`#[object]`, `Union`, `Interface`).

use proc_macro2::{Delimiter, Spacing, Span, TokenStream};
use quote::ToTokens;
use syn::meta::ParseNestedMeta;
use syn::{Attribute, Expr, Lit, LitBool, LitStr, Meta, Type};

use crate::diag::Errors;
use crate::emit::{self, CratePath};
use crate::names::RenameRule;

/// Target module path for schema metadata types (`DirectiveMeta`, `ObjectMeta`,
/// `GraphQLType`, `TypeRegistry`, etc.).
#[derive(Clone, Copy)]
pub(crate) enum MetaPath<'a> {
    /// `#server::schema` (used by the unified derives `SimpleObject`,
    /// `InputObject`, `Enum`, `Scalar`, which depend only on `artemis-server`).
    ServerSchema(CratePath<'a>),
    /// `#cf` (used by `artemis-code-first` macros `#[object]`, `Union`,
    /// `Interface`, which re-export `artemis_server::schema::*`).
    CodeFirst(Option<&'a Type>),
}

impl MetaPath<'_> {
    pub(crate) fn emit(self, out: &mut TokenStream, span: Span) {
        match self {
            Self::ServerSchema(server) => {
                server.emit(out, span);
                emit::colon2(out, span);
                emit::ident(out, "schema", span);
            }
            Self::CodeFirst(cf) => {
                if let Some(ty) = cf {
                    ty.to_tokens(out);
                } else {
                    emit::colon2(out, span);
                    emit::ident(out, "artemis_code_first", span);
                }
            }
        }
    }
}

impl ToTokens for MetaPath<'_> {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        self.emit(tokens, Span::call_site());
    }
}

/// Which directives are valid at a given GraphQL schema site.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy)]
pub(crate) struct DirectiveMask {
    pub(crate) deprecation: bool,
    pub(crate) key: bool,
    pub(crate) shareable: bool,
    pub(crate) external: bool,
    pub(crate) requires: bool,
    pub(crate) provides: bool,
    pub(crate) override_from: bool,
    pub(crate) inaccessible: bool,
    pub(crate) tag: bool,
    pub(crate) interface_object: bool,
    pub(crate) one_of: bool,
    pub(crate) specified_by: bool,
    pub(crate) raw: bool,
}

impl DirectiveMask {
    pub(crate) const OBJECT: Self = Self {
        deprecation: false,
        key: true,
        shareable: true,
        external: false,
        requires: false,
        provides: false,
        override_from: false,
        inaccessible: true,
        tag: true,
        interface_object: true,
        one_of: false,
        specified_by: false,
        raw: true,
    };

    pub(crate) const FIELD: Self = Self {
        deprecation: true,
        key: false,
        shareable: true,
        external: true,
        requires: true,
        provides: true,
        override_from: true,
        inaccessible: true,
        tag: true,
        interface_object: false,
        one_of: false,
        specified_by: false,
        raw: true,
    };

    pub(crate) const INPUT_OBJECT: Self = Self {
        deprecation: false,
        key: false,
        shareable: false,
        external: false,
        requires: false,
        provides: false,
        override_from: false,
        inaccessible: true,
        tag: true,
        interface_object: false,
        one_of: true,
        specified_by: false,
        raw: true,
    };

    pub(crate) const INPUT_VALUE: Self = Self {
        deprecation: true,
        key: false,
        shareable: false,
        external: false,
        requires: false,
        provides: false,
        override_from: false,
        inaccessible: true,
        tag: true,
        interface_object: false,
        one_of: false,
        specified_by: false,
        raw: true,
    };

    pub(crate) const ENUM: Self = Self {
        deprecation: false,
        key: false,
        shareable: false,
        external: false,
        requires: false,
        provides: false,
        override_from: false,
        inaccessible: true,
        tag: true,
        interface_object: false,
        one_of: false,
        specified_by: false,
        raw: true,
    };

    pub(crate) const ENUM_VALUE: Self = Self {
        deprecation: true,
        key: false,
        shareable: false,
        external: false,
        requires: false,
        provides: false,
        override_from: false,
        inaccessible: true,
        tag: true,
        interface_object: false,
        one_of: false,
        specified_by: false,
        raw: true,
    };

    pub(crate) const SCALAR: Self = Self {
        deprecation: false,
        key: false,
        shareable: false,
        external: false,
        requires: false,
        provides: false,
        override_from: false,
        inaccessible: true,
        tag: true,
        interface_object: false,
        one_of: false,
        specified_by: true,
        raw: true,
    };

    pub(crate) const ALL: Self = Self {
        deprecation: true,
        key: true,
        shareable: true,
        external: true,
        requires: true,
        provides: true,
        override_from: true,
        inaccessible: true,
        tag: true,
        interface_object: true,
        one_of: true,
        specified_by: true,
        raw: true,
    };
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
    pub(crate) fn emit(&self, meta: MetaPath<'_>, out: &mut TokenStream) {
        let cs = Span::call_site();
        meta.emit(out, cs);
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
    /// Parse a federation or standard directive meta item if recognized and
    /// allowed by `mask`. Returns `Ok(true)` if consumed, `Ok(false)` if not a
    /// directive key allowed by `mask`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn try_parse_meta_masked(
        &mut self,
        meta: &ParseNestedMeta<'_>,
        mask: DirectiveMask,
    ) -> syn::Result<bool> {
        let Some(id) = meta.path.get_ident() else {
            return Ok(false);
        };
        if mask.deprecation && id == "deprecation" {
            let reason = if meta.input.peek(syn::Token![=]) {
                let s: LitStr = meta.value()?.parse()?;
                Some(s.value())
            } else {
                None
            };
            self.items.push(Directive::Deprecated(reason));
            Ok(true)
        } else if mask.key && id == "key" {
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
        } else if mask.shareable && id == "shareable" {
            self.items.push(Directive::Shareable);
            Ok(true)
        } else if mask.external && id == "external" {
            self.items.push(Directive::External);
            Ok(true)
        } else if mask.requires && id == "requires" {
            self.items.push(Directive::Requires(meta.value()?.parse()?));
            Ok(true)
        } else if mask.provides && id == "provides" {
            self.items.push(Directive::Provides(meta.value()?.parse()?));
            Ok(true)
        } else if mask.override_from && id == "override_from" {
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
        } else if mask.inaccessible && id == "inaccessible" {
            self.items.push(Directive::Inaccessible);
            Ok(true)
        } else if mask.tag && id == "tag" {
            self.items.push(Directive::Tag(meta.value()?.parse()?));
            Ok(true)
        } else if mask.interface_object && id == "interface_object" {
            self.items.push(Directive::InterfaceObject);
            Ok(true)
        } else if mask.one_of && id == "one_of" {
            self.items.push(Directive::OneOf);
            Ok(true)
        } else if mask.specified_by && id == "specified_by" {
            self.items
                .push(Directive::SpecifiedBy(meta.value()?.parse()?));
            Ok(true)
        } else if mask.raw && id == "directive" {
            self.items.push(Directive::Raw(meta.value()?.parse()?));
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn try_parse_meta(&mut self, meta: &ParseNestedMeta<'_>) -> syn::Result<bool> {
        self.try_parse_meta_masked(meta, DirectiveMask::ALL)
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
    pub(crate) fn emit_calls(&self, meta: MetaPath<'_>, out: &mut TokenStream) {
        let cs = Span::call_site();
        for d in &self.items {
            emit::punct(out, '.', Spacing::Alone, cs);
            emit::ident(out, "directive", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| d.emit(meta, a));
        }
    }

    /// Emit comma-separated `DirectiveMeta` expressions directly into `out`.
    pub(crate) fn emit_vec_items(&self, meta: MetaPath<'_>, out: &mut TokenStream) {
        let cs = Span::call_site();
        for (i, d) in self.items.iter().enumerate() {
            if i > 0 {
                emit::punct(out, ',', Spacing::Alone, cs);
            }
            d.emit(meta, out);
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
    meta: MetaPath<'_>,
    server: CratePath<'_>,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    let emit_parse = |s: &str, out: &mut TokenStream| {
        meta.emit(out, cs);
        emit::colon2(out, cs);
        emit::ident(out, "parse_const_value", cs);
        emit::group(out, Delimiter::Parenthesis, cs, |a| emit::str_lit(a, s, cs));
    };
    let emit_fallback = |out: &mut TokenStream| {
        meta.emit(out, cs);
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
                meta.emit(out, cs);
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

/// Emit `meta::fn_name::<ty>(arg);` directly into `out`.
pub(crate) fn emit_type_fn(
    meta: MetaPath<'_>,
    fn_name: &str,
    ty: &Type,
    arg: Option<&str>,
    semi: bool,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    meta.emit(out, cs);
    emit::colon2(out, cs);
    emit::ident(out, fn_name, cs);
    emit::colon2(out, cs);
    emit::punct(out, '<', Spacing::Alone, cs);
    ty.to_tokens(out);
    emit::punct(out, '>', Spacing::Alone, cs);
    emit::group(out, Delimiter::Parenthesis, cs, |a| {
        if let Some(arg_name) = arg {
            emit::ident(a, arg_name, cs);
        }
    });
    if semi {
        emit::punct(out, ';', Spacing::Alone, cs);
    }
}

/// Emit `.implements("...")` builder calls directly into `out`.
pub(crate) fn emit_implements_calls(implements: &[LitStr], out: &mut TokenStream) {
    let cs = Span::call_site();
    for i in implements {
        emit::punct(out, '.', Spacing::Alone, cs);
        emit::ident(out, "implements", cs);
        emit::group(out, Delimiter::Parenthesis, cs, |a| i.to_tokens(a));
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

/// Helper to push a `syn::Error` into `Errors`.
pub(crate) fn push_syn_err(errors: &mut Errors, err: syn::Error) {
    for e in err {
        errors.at(e.span(), e.to_string());
    }
}

/// Validate a `rename_all` rule name.
pub(crate) fn parse_rename_rule(lit: &LitStr, errors: &mut Errors) -> Option<RenameRule> {
    let val = lit.value();
    RenameRule::parse(&val).or_else(|| {
        errors.at(
            lit.span(),
            format!(
                "unknown rename rule; expected one of: {}",
                RenameRule::ALL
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
