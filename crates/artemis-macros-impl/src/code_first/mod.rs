//! Expansion logic for `artemis-code-first-macros` (`#[object]`, `SimpleObject`,
//! `InputObject`, `Enum`, `Union`, `Interface`, `Scalar`).
//!
//! Every expansion targets `artemis-code-first`'s public runtime API
//! (`GraphQLType`, `OutputType`, `InputType`, `ObjectType`, `ComplexObject`,
//! `ObjectExtension`, `SubscriptionType`, `TypeRegistry`) and `artemis-server`'s
//! `ServerBuilder`.

mod derives;
mod object;

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use syn::meta::ParseNestedMeta;
use syn::{Attribute, Expr, Lit, LitBool, LitStr, Meta, Type};

use crate::diag::Errors;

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

    pub(crate) fn tokens(&self) -> TokenStream {
        if let Some(ty) = &self.0 {
            ty.to_token_stream()
        } else {
            quote!(::artemis_code_first)
        }
    }

    /// Path to `artemis_server` via `artemis_code_first::__private::artemis_server`
    /// unless overridden by `server_crate = ...`.
    pub(crate) fn server_tokens(&self, server_override: Option<&Type>) -> TokenStream {
        if let Some(ty) = server_override {
            ty.to_token_stream()
        } else {
            let cf = self.tokens();
            quote!(#cf::__private::artemis_server)
        }
    }
}

/// Collected directives from `#[graphql(...)]` and `#[deprecated]`.
#[derive(Default, Clone)]
pub(crate) struct Directives {
    /// Tokens producing `DirectiveMeta` expressions.
    pub(crate) exprs: Vec<TokenStream>,
}

impl Directives {
    /// Parse a federation or standard directive meta item if recognized.
    /// Returns `Ok(true)` if consumed, `Ok(false)` if not a directive key.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn try_parse_meta(
        &mut self,
        meta: &ParseNestedMeta<'_>,
        cf: &CfCrate,
    ) -> syn::Result<bool> {
        let cf_tok = cf.tokens();
        let ident = meta.path.get_ident().map(ToString::to_string);
        match ident.as_deref() {
            Some("deprecation") => {
                if meta.input.peek(syn::Token![=]) {
                    let s: LitStr = meta.value()?.parse()?;
                    self.exprs.push(quote! {
                        #cf_tok::DirectiveMeta::deprecated(::core::option::Option::Some(#s))
                    });
                } else {
                    self.exprs.push(quote! {
                        #cf_tok::DirectiveMeta::deprecated(::core::option::Option::<&str>::None)
                    });
                }
                Ok(true)
            }
            Some("key") => {
                if meta.input.peek(syn::Token![=]) {
                    let fields: LitStr = meta.value()?.parse()?;
                    self.exprs.push(quote! {
                        #cf_tok::DirectiveMeta::key(#fields, ::core::option::Option::None)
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
                    let fields = fields
                        .ok_or_else(|| meta.error("`key(...)` requires `fields = \"...\"`"))?;
                    let res_tok = if let Some(b) = resolvable {
                        quote!(::core::option::Option::Some(#b))
                    } else {
                        quote!(::core::option::Option::None)
                    };
                    self.exprs.push(quote! {
                        #cf_tok::DirectiveMeta::key(#fields, #res_tok)
                    });
                }
                Ok(true)
            }
            Some("shareable") => {
                self.exprs.push(quote!(#cf_tok::DirectiveMeta::shareable()));
                Ok(true)
            }
            Some("external") => {
                self.exprs.push(quote!(#cf_tok::DirectiveMeta::external()));
                Ok(true)
            }
            Some("requires") => {
                let fields: LitStr = meta.value()?.parse()?;
                self.exprs
                    .push(quote!(#cf_tok::DirectiveMeta::requires(#fields)));
                Ok(true)
            }
            Some("provides") => {
                let fields: LitStr = meta.value()?.parse()?;
                self.exprs
                    .push(quote!(#cf_tok::DirectiveMeta::provides(#fields)));
                Ok(true)
            }
            Some("override_from") => {
                if meta.input.peek(syn::Token![=]) {
                    let from: LitStr = meta.value()?.parse()?;
                    self.exprs.push(quote! {
                        #cf_tok::DirectiveMeta::override_from(#from, ::core::option::Option::<&str>::None)
                    });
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
                            Err(nested
                                .error("expected `from` or `label` inside `override_from(...)`"))
                        }
                    })?;
                    let from = from.ok_or_else(|| {
                        meta.error("`override_from(...)` requires `from = \"...\"`")
                    })?;
                    let label_tok = if let Some(l) = label {
                        quote!(::core::option::Option::Some(#l))
                    } else {
                        quote!(::core::option::Option::<&str>::None)
                    };
                    self.exprs.push(quote! {
                        #cf_tok::DirectiveMeta::override_from(#from, #label_tok)
                    });
                }
                Ok(true)
            }
            Some("inaccessible") => {
                self.exprs
                    .push(quote!(#cf_tok::DirectiveMeta::inaccessible()));
                Ok(true)
            }
            Some("tag") => {
                let name: LitStr = meta.value()?.parse()?;
                self.exprs.push(quote!(#cf_tok::DirectiveMeta::tag(#name)));
                Ok(true)
            }
            Some("interface_object") => {
                self.exprs
                    .push(quote!(#cf_tok::DirectiveMeta::interface_object()));
                Ok(true)
            }
            Some("one_of") => {
                self.exprs.push(quote!(#cf_tok::DirectiveMeta::one_of()));
                Ok(true)
            }
            Some("specified_by") => {
                let url: LitStr = meta.value()?.parse()?;
                self.exprs
                    .push(quote!(#cf_tok::DirectiveMeta::specified_by(#url)));
                Ok(true)
            }
            Some("directive") => {
                let raw: LitStr = meta.value()?.parse()?;
                self.exprs
                    .push(quote!(#cf_tok::DirectiveMeta::parse_raw(#raw)));
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Add `@deprecated` if a standard Rust `#[deprecated]` attribute is present
    /// and no explicit `deprecation` was already added.
    pub(crate) fn add_rust_deprecated(&mut self, attrs: &[Attribute], cf: &CfCrate) {
        let cf_tok = cf.tokens();
        match extract_rust_deprecated(attrs) {
            RustDeprecation::None => {}
            RustDeprecation::Bare => self.exprs.push(quote! {
                #cf_tok::DirectiveMeta::deprecated(::core::option::Option::<&str>::None)
            }),
            RustDeprecation::Reason(r) => self.exprs.push(quote! {
                #cf_tok::DirectiveMeta::deprecated(::core::option::Option::Some(#r))
            }),
        }
    }
}

/// Extract concatenated `///` / `#[doc = "..."]` doc comments, trimmed cleanly.
pub(crate) fn extract_doc_comment(attrs: &[Attribute]) -> Option<String> {
    let mut lines = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(expr_lit) = &nv.value
            && let Lit::Str(s) = &expr_lit.lit
        {
            let val = s.value();
            lines.push(val.strip_prefix(' ').unwrap_or(&val).to_owned());
        }
    }
    if lines.is_empty() {
        return None;
    }
    let joined = lines.join("\n").trim().to_owned();
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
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

/// Emit an `artemis_parser::Value` AST expression for a `default = <expr>` attribute.
pub(crate) fn default_expr_to_ast(
    expr: &Expr,
    cf: &TokenStream,
    server: &TokenStream,
) -> TokenStream {
    match expr {
        Expr::Lit(el) => match &el.lit {
            Lit::Int(i) => {
                let s = i.base10_digits();
                quote!(#cf::parse_const_value(#s))
            }
            Lit::Float(f) => {
                let s = f.base10_digits();
                quote!(#cf::parse_const_value(#s))
            }
            Lit::Bool(b) => {
                let s = if b.value { "true" } else { "false" };
                quote!(#cf::parse_const_value(#s))
            }
            Lit::Str(s) => quote!(#cf::ast_string(#s)),
            _ => quote!(#cf::value_to_ast(&#server::IntoValue::into_value(#expr))),
        },
        Expr::Unary(u) if matches!(u.op, syn::UnOp::Neg(_)) => {
            if let Expr::Lit(el) = u.expr.as_ref() {
                match &el.lit {
                    Lit::Int(i) => {
                        let s = format!("-{}", i.base10_digits());
                        quote!(#cf::parse_const_value(#s))
                    }
                    Lit::Float(f) => {
                        let s = format!("-{}", f.base10_digits());
                        quote!(#cf::parse_const_value(#s))
                    }
                    _ => quote!(#cf::value_to_ast(&#server::IntoValue::into_value(#expr))),
                }
            } else {
                quote!(#cf::value_to_ast(&#server::IntoValue::into_value(#expr)))
            }
        }
        _ => quote!(#cf::value_to_ast(&#server::IntoValue::into_value(#expr))),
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

/// Emit `Some("desc")` or `None` as a builder call `.description(...)`.
pub(crate) fn opt_desc_call(desc: Option<&str>) -> TokenStream {
    match desc {
        Some(d) => quote!(.description(#d)),
        None => TokenStream::new(),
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

/// Helper to build a `Span`-preserving string literal from an `Ident`.
pub(crate) fn ident_name_span(ident: &syn::Ident) -> (String, Span) {
    (
        crate::names::strip_raw(&ident.to_string()).to_owned(),
        ident.span(),
    )
}
