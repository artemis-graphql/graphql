//! `#[derive(InputObject)]`, `#[derive(Enum)]` and `#[derive(Scalar)]`:
//! `FromValue` / `IntoValue` implementations written with
//! `artemis-server`'s public helpers, checked against the SDL when the
//! schema is known.

use proc_macro2::{Delimiter, Literal, Spacing, Span, TokenStream};
use quote::{ToTokens, TokenStreamExt, quote};
use syn::{Expr, Fields, Item, ItemEnum, ItemStruct, LitStr};

use crate::args::Args;
use crate::check;
use crate::diag::Errors;
use crate::emit::{self, CratePath, lazy};
use crate::names::{RenameRule, did_you_mean, strip_raw_owned};
use crate::sdl::{Kind, Loaded, Schema, SchemaSource, TypeInfo};
use crate::types::Shape;

/// Container settings from `#[graphql(...)]`.
struct Container {
    args: Args,
    name: String,
    name_span: Span,
    rename_all: Option<RenameRule>,
}

impl Container {
    fn krate(&self) -> CratePath<'_> {
        CratePath::from_args(&self.args)
    }
}

fn graphql_args(attrs: &[syn::Attribute], errors: &mut Errors) -> Args {
    let mut merged = Args::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Some(a) = errors.take(Args::from_attr(attr)) {
            merged.positional.extend(a.positional);
            merged.named.extend(a.named);
        }
    }
    merged
}

fn container(
    what: &str,
    ident: &syn::Ident,
    attrs: &[syn::Attribute],
    allowed: &[&str],
    errors: &mut Errors,
) -> Container {
    let args = graphql_args(attrs, errors);
    errors.take(args.check(what, allowed, 0));
    let (name, name_span) = match errors.take(args.str_ref("name")).flatten() {
        Some(n) => (n.value(), n.span()),
        None => (strip_raw_owned(ident.to_string()), ident.span()),
    };
    let rename_all = match errors.take(args.str_ref("rename_all")).flatten() {
        Some(r) => RenameRule::parse(&r.value()).or_else(|| {
            errors.at(
                r.span(),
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
        }),
        None => None,
    };
    Container {
        args,
        name,
        name_span,
        rename_all,
    }
}

fn schema(c: &Container, errors: &mut Errors) -> Loaded {
    errors
        .take(SchemaSource::from_args(&c.args, c.name_span).and_then(|s| s.load()))
        .unwrap_or_default()
}

/// The SDL type a derive targets, if the schema is known and it exists
/// with the right kind.
fn sdl_type<'a>(
    schema: &'a Schema,
    c: &Container,
    kind: Kind,
    derive: &str,
    errors: &mut Errors,
) -> Option<&'a TypeInfo> {
    let index = &schema.index;
    match index.get(&c.name) {
        None => {
            errors.at(
                c.name_span,
                format!(
                    "the schema has no type `{}`{}; name the GraphQL type with #[graphql(name = \"...\")]",
                    c.name,
                    did_you_mean(&c.name, index.type_names())
                ),
            );
            None
        }
        Some(info) if info.kind != kind => {
            errors.at(
                c.name_span,
                format!(
                    "`{}` is {} in the schema, not {} (`{derive}`)",
                    c.name,
                    info.kind.describe(),
                    kind.describe()
                ),
            );
            None
        }
        Some(info) => Some(info),
    }
}

fn reject_generics(generics: &syn::Generics, derive: &str, errors: &mut Errors) {
    if !generics.params.is_empty() {
        errors.spanned(
            generics,
            format!("`{derive}` does not support generic types"),
        );
    }
}

/// A trait a derive implements.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trait {
    FromValue,
    IntoValue,
}

/// Placeholder impls emitted next to the errors, so that the type still
/// implements what the derive promises and its uses add no errors of
/// their own (`spec/Expansion.tla`, `ImplEmitted`). They are never run:
/// the crate does not compile.
fn fallback(
    krate: CratePath<'_>,
    ident: &syn::Ident,
    generics: &syn::Generics,
    traits: &[Trait],
) -> TokenStream {
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    traits
        .iter()
        .map(|t| match t {
            Trait::FromValue => quote! {
                #[automatically_derived]
                impl #impl_generics #krate::FromValue for #ident #ty_generics #where_clause {
                    fn from_value(_: &#krate::Value) -> ::core::result::Result<Self, #krate::Error> {
                        ::core::unreachable!()
                    }
                }
            },
            Trait::IntoValue => quote! {
                #[automatically_derived]
                impl #impl_generics #krate::IntoValue for #ident #ty_generics #where_clause {
                    fn into_value(self) -> #krate::Value {
                        ::core::unreachable!()
                    }
                }
            },
        })
        .collect()
}

/// The errors and a fallback impl.
fn finish_errors(errors: &Errors, mut fallback: TokenStream) -> TokenStream {
    fallback.extend(errors.to_compile_errors());
    fallback
}

/// The derive's errors for an item of the wrong kind, with the fallback.
fn wrong_item(item: &Item, message: &str, traits: &[Trait]) -> TokenStream {
    let err = syn::Error::new_spanned(item_keyword(item), message).to_compile_error();
    let mut ignored = Errors::default();
    let fallback = match item {
        Item::Struct(s) => {
            let args = graphql_args(&s.attrs, &mut ignored);
            fallback(CratePath::from_args(&args), &s.ident, &s.generics, traits)
        }
        Item::Enum(e) => {
            let args = graphql_args(&e.attrs, &mut ignored);
            fallback(CratePath::from_args(&args), &e.ident, &e.generics, traits)
        }
        Item::Union(u) => {
            let args = graphql_args(&u.attrs, &mut ignored);
            fallback(CratePath::from_args(&args), &u.ident, &u.generics, traits)
        }
        _ => TokenStream::new(),
    };
    quote!(#fallback #err)
}

/// `#[derive(InputObject)]`.
#[allow(clippy::too_many_lines, clippy::items_after_statements)]
pub(crate) fn input_object(item: TokenStream) -> TokenStream {
    let mut errors = Errors::default();
    let s: ItemStruct = match syn::parse2::<Item>(item) {
        Ok(Item::Struct(s)) => s,
        Ok(other) => {
            return wrong_item(
                &other,
                "`InputObject` can only be derived for structs with named fields",
                &[Trait::FromValue],
            );
        }
        Err(e) => return e.to_compile_error(),
    };
    reject_generics(&s.generics, "InputObject", &mut errors);
    let c = container(
        "#[graphql] on an input object",
        &s.ident,
        &s.attrs,
        &["name", "schema", "rename_all", "crate"],
        &mut errors,
    );
    let Fields::Named(named) = &s.fields else {
        errors.spanned(&s.fields, "`InputObject` needs named fields: each one is an input field of the same name (camelCased)");
        return finish_errors(
            &errors,
            fallback(c.krate(), &s.ident, &s.generics, &[Trait::FromValue]),
        );
    };
    let rule = c.rename_all.unwrap_or(RenameRule::CamelCase);
    let krate = c.krate();
    let type_name = &c.name;
    enum DefaultKind {
        None,
        Trait,
        Expr(Box<Expr>),
    }
    struct F<'a> {
        ident: &'a syn::Ident,
        ty: &'a syn::Type,
        name: String,
        span: Span,
        default: DefaultKind,
        skip: bool,
    }
    let mut fields = Vec::with_capacity(named.named.len());
    for field in &named.named {
        let ident = field.ident.as_ref().expect("named field");
        let args = graphql_args(&field.attrs, &mut errors);
        errors.take(args.check("#[graphql] on an input field", &["name", "default"], 2));
        for (i, p) in args.positional.iter().enumerate() {
            match p.as_ident() {
                Some(id) if id == "default" || id == "skip" => {
                    if args.positional[..i]
                        .iter()
                        .any(|q| q.as_ident().is_some_and(|q| q == id))
                    {
                        errors.at(p.span(), format!("`{id}` is given twice"));
                    }
                }
                _ => errors.at(
                    p.span(),
                    "expected `default`, `default = <expr>`, `skip` or `name = \"...\"`",
                ),
            }
        }
        if let (Some(flag), Some(_)) = (args.flag("default"), args.expr("default")) {
            errors.at(
                flag,
                "`default` is given twice: keep `default` (for `Default::default()`) or `default = <expr>`",
            );
        }
        let (name, span) = match errors.take(args.str_ref("name")).flatten() {
            Some(n) => (n.value(), n.span()),
            None => (rule.apply_owned(ident.to_string()), ident.span()),
        };
        let default = if let Some(expr) = args.expr("default") {
            DefaultKind::Expr(Box::new(expr.clone()))
        } else if args.flag("default").is_some() {
            DefaultKind::Trait
        } else {
            DefaultKind::None
        };
        let skip = args.flag("skip").is_some();
        if skip && !matches!(default, DefaultKind::None) {
            errors.at(
                span,
                "`skip` fields always use `Default::default()`; remove `default`",
            );
        }
        if skip && let Some(n) = args.get("name") {
            errors.at(
                n.key.span(),
                "`skip` fields are not read from the input; remove `name`",
            );
        }
        fields.push(F {
            ident,
            ty: &field.ty,
            name,
            span,
            default,
            skip,
        });
    }
    let loaded = schema(&c, &mut errors);
    if let Some(schema) = &loaded.schema
        && let Some(info) = sdl_type(schema, &c, Kind::InputObject, "InputObject", &mut errors)
    {
        for f in fields.iter().filter(|f| !f.skip) {
            match info.input_field(&f.name) {
                None => errors.at(
                    f.span,
                    format!(
                        "input type `{type_name}` has no field `{}`{}",
                        f.name,
                        did_you_mean(&f.name, info.input_fields.iter().map(|i| i.name.as_str()))
                    ),
                ),
                Some(i) => {
                    if let Err(e) = check::input(
                        &schema.index,
                        &i.ty,
                        &Shape::of(f.ty),
                        i.has_default || !matches!(f.default, DefaultKind::None),
                    ) {
                        errors.spanned(f.ty, format!("input field `{type_name}.{}`: {e}", f.name));
                    }
                }
            }
        }
        for i in info.input_fields.iter().filter(|i| i.is_required()) {
            if !fields.iter().any(|f| !f.skip && f.name == i.name) {
                errors.at(
                    s.ident.span(),
                    format!(
                        "input type `{type_name}` has a required field `{}: {}` and the struct has no field for it",
                        i.name, i.ty
                    ),
                );
            }
        }
    }
    let ident = &s.ident;
    if !errors.is_empty() {
        return finish_errors(
            &errors,
            fallback(krate, ident, &s.generics, &[Trait::FromValue]),
        );
    }
    let empty = TokenStream::new();
    let inits = lazy(|out| {
        let cs = Span::call_site();
        for f in &fields {
            f.ident.to_tokens(out);
            emit::punct(out, ':', Spacing::Alone, cs);
            if f.skip {
                emit::path(out, &["core", "default", "Default", "default"], cs);
                emit::empty_parens(out, &empty, cs);
            } else {
                krate.emit(out, cs);
                emit::colon2(out, cs);
                let helper = if matches!(f.default, DefaultKind::None) {
                    "input_field"
                } else {
                    "input_field_or_else"
                };
                emit::ident(out, helper, cs);
                emit::colon2(out, cs);
                emit::punct(out, '<', Spacing::Alone, cs);
                f.ty.to_tokens(out);
                emit::punct(out, '>', Spacing::Alone, cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    emit::ident(a, "__artemis_object", cs);
                    emit::punct(a, ',', Spacing::Alone, cs);
                    emit::str_lit(a, type_name, cs);
                    emit::punct(a, ',', Spacing::Alone, cs);
                    emit::str_lit(a, &f.name, cs);
                    match &f.default {
                        DefaultKind::None => {}
                        DefaultKind::Trait => {
                            emit::punct(a, ',', Spacing::Alone, cs);
                            emit::punct(a, '|', Spacing::Joint, cs);
                            emit::punct(a, '|', Spacing::Alone, cs);
                            emit::path(a, &["core", "default", "Default", "default"], cs);
                            emit::empty_parens(a, &empty, cs);
                        }
                        DefaultKind::Expr(expr) => {
                            emit::punct(a, ',', Spacing::Alone, cs);
                            emit::punct(a, '|', Spacing::Joint, cs);
                            emit::punct(a, '|', Spacing::Alone, cs);
                            expr.to_tokens(a);
                        }
                    }
                });
                emit::punct(out, '?', Spacing::Alone, cs);
            }
            emit::punct(out, ',', Spacing::Alone, cs);
        }
    });
    let tracking = lazy(|out| loaded.emit_tracking(out));
    quote! {
        #[automatically_derived]
        impl #krate::FromValue for #ident {
            fn from_value(__artemis_value: &#krate::Value) -> ::core::result::Result<Self, #krate::Error> {
                let __artemis_object = #krate::input_object(__artemis_value, #type_name)?;
                ::core::result::Result::Ok(Self { #inits })
            }
        }
        #tracking
    }
}

fn item_keyword(item: &Item) -> TokenStream {
    match item {
        Item::Enum(e) => e.enum_token.to_token_stream(),
        Item::Struct(s) => s.struct_token.to_token_stream(),
        Item::Union(u) => u.union_token.to_token_stream(),
        other => other.to_token_stream(),
    }
}

/// `#[derive(Enum)]`.
#[allow(clippy::too_many_lines)]
pub(crate) fn enumeration(item: TokenStream) -> TokenStream {
    let mut errors = Errors::default();
    let e: ItemEnum = match syn::parse2::<Item>(item) {
        Ok(Item::Enum(e)) => e,
        Ok(other) => {
            return wrong_item(
                &other,
                "`Enum` can only be derived for enums with unit variants",
                &[Trait::FromValue, Trait::IntoValue],
            );
        }
        Err(e) => return e.to_compile_error(),
    };
    reject_generics(&e.generics, "Enum", &mut errors);
    let c = container(
        "#[graphql] on an enum",
        &e.ident,
        &e.attrs,
        &["name", "schema", "rename_all", "crate"],
        &mut errors,
    );
    let rule = c.rename_all.unwrap_or(RenameRule::ScreamingSnakeCase);
    let mut variants = Vec::with_capacity(e.variants.len());
    for v in &e.variants {
        if !matches!(v.fields, Fields::Unit) {
            errors.spanned(
                &v.fields,
                "GraphQL enum values carry no data: `Enum` variants cannot have fields",
            );
        }
        let args = graphql_args(&v.attrs, &mut errors);
        errors.take(args.check("#[graphql] on an enum variant", &["name"], 0));
        let (name, span) = match errors.take(args.str_ref("name")).flatten() {
            Some(n) => (n.value(), n.span()),
            None => (rule.apply_owned(v.ident.to_string()), v.ident.span()),
        };
        // Two variants with one GraphQL name: the second could never be
        // parsed, and both would serialize the same.
        if let Some((other, _, _)) = variants.iter().find(|(_, n, _)| *n == name) {
            errors.at(
                span,
                format!("`{name}` is already the GraphQL name of variant `{other}`"),
            );
        }
        variants.push((&v.ident, name, span));
    }
    if variants.is_empty() {
        errors.spanned(&e.ident, "a GraphQL enum needs at least one value");
    }
    let loaded = schema(&c, &mut errors);
    if let Some(schema) = &loaded.schema
        && let Some(info) = sdl_type(schema, &c, Kind::Enum, "Enum", &mut errors)
    {
        for (_, name, span) in &variants {
            if !info.values.iter().any(|v| v == name) {
                errors.at(
                    *span,
                    format!(
                        "enum `{}` has no value `{name}`{}",
                        c.name,
                        did_you_mean(
                            name,
                            info.values.iter().map(artemis_parser::CompactStr::as_str)
                        )
                    ),
                );
            }
        }
        let missing: Vec<&str> = info
            .values
            .iter()
            .filter(|v| !variants.iter().any(|(_, n, _)| n == *v))
            .map(artemis_parser::CompactStr::as_str)
            .collect();
        if !missing.is_empty() {
            errors.spanned(
                &e.ident,
                format!(
                    "enum `{}` has values with no variant: {}; add them (clients can send any value of the schema)",
                    c.name,
                    missing.join(", ")
                ),
            );
        }
    }
    let krate = c.krate();
    let ident = &e.ident;
    let type_name = &c.name;
    if !errors.is_empty() {
        return finish_errors(
            &errors,
            fallback(
                krate,
                ident,
                &e.generics,
                &[Trait::FromValue, Trait::IntoValue],
            ),
        );
    }
    let from = lazy(|out| {
        let cs = Span::call_site();
        for (v, n, _) in &variants {
            emit::str_lit(out, n, cs);
            emit::punct(out, '=', Spacing::Joint, cs);
            emit::punct(out, '>', Spacing::Alone, cs);
            emit::path(out, &["core", "result", "Result", "Ok"], cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                emit::ident(a, "Self", cs);
                emit::colon2(a, cs);
                v.to_tokens(a);
            });
            emit::punct(out, ',', Spacing::Alone, cs);
        }
    });
    let into = lazy(|out| {
        let cs = Span::call_site();
        for (v, n, _) in &variants {
            emit::ident(out, "Self", cs);
            emit::colon2(out, cs);
            v.to_tokens(out);
            emit::punct(out, '=', Spacing::Joint, cs);
            emit::punct(out, '>', Spacing::Alone, cs);
            emit::str_lit(out, n, cs);
            emit::punct(out, ',', Spacing::Alone, cs);
        }
    });
    let tracking = lazy(|out| loaded.emit_tracking(out));
    quote! {
        #[automatically_derived]
        impl #krate::FromValue for #ident {
            fn from_value(__artemis_value: &#krate::Value) -> ::core::result::Result<Self, #krate::Error> {
                match #krate::enum_value(__artemis_value, #type_name)? {
                    #from
                    __artemis_other => ::core::result::Result::Err(#krate::unknown_enum_value(#type_name, __artemis_other)),
                }
            }
        }
        #[automatically_derived]
        impl #krate::IntoValue for #ident {
            fn into_value(self) -> #krate::Value {
                #krate::Value::Enum(::std::string::String::from(match self { #into }))
            }
        }
        #tracking
    }
}

/// `#[derive(Scalar)]`.
#[allow(clippy::too_many_lines)]
pub(crate) fn scalar(item: TokenStream) -> TokenStream {
    let mut errors = Errors::default();
    let s: ItemStruct = match syn::parse2::<Item>(item) {
        Ok(Item::Struct(s)) => s,
        Ok(other) => {
            return wrong_item(
                &other,
                "`Scalar` can only be derived for newtype structs: `struct Sku(String);`",
                &[Trait::FromValue, Trait::IntoValue],
            );
        }
        Err(e) => return e.to_compile_error(),
    };
    reject_generics(&s.generics, "Scalar", &mut errors);
    let c = container(
        "#[graphql] on a scalar",
        &s.ident,
        &s.attrs,
        &["name", "schema", "crate", "serialize", "parse"],
        &mut errors,
    );
    let (inner_ty, construct) = match &s.fields {
        Fields::Unnamed(f) if f.unnamed.len() == 1 => (&f.unnamed[0].ty, None),
        Fields::Named(f) if f.named.len() == 1 => {
            let id = f.named[0].ident.as_ref().expect("named");
            (&f.named[0].ty, Some(id))
        }
        other => {
            errors.spanned(
                if matches!(other, Fields::Unit) {
                    s.ident.to_token_stream()
                } else {
                    other.to_token_stream()
                },
                "`Scalar` wraps exactly one value: `struct Sku(String);` converts through `String`",
            );
            return finish_errors(&errors, scalar_fallback(&c, &s));
        }
    };
    let ser = c.args.expr("serialize");
    let par = c.args.expr("parse");
    match (ser, par) {
        (Some(_), None) => errors.at(
            c.args.get("serialize").expect("set").key.span(),
            "`serialize` needs `parse` too (both or neither)",
        ),
        (None, Some(_)) => errors.at(
            c.args.get("parse").expect("set").key.span(),
            "`parse` needs `serialize` too (both or neither)",
        ),
        _ => {}
    }
    let loaded = schema(&c, &mut errors);
    if let Some(schema) = &loaded.schema
        && let Some(_) = sdl_type(schema, &c, Kind::Scalar, "Scalar", &mut errors)
        && crate::sdl::SchemaIndex::is_builtin_scalar(&c.name)
        && ser.is_some()
    {
        errors.at(
            c.name_span,
            format!(
                "`{}` is a built-in scalar; its coercion cannot be replaced",
                c.name
            ),
        );
    }
    if !errors.is_empty() {
        return finish_errors(&errors, scalar_fallback(&c, &s));
    }
    let krate = c.krate();
    let ident = &s.ident;
    let access = lazy(|out| match construct {
        None => out.append(Literal::usize_unsuffixed(0)),
        Some(id) => id.to_tokens(out),
    });
    let wrap = lazy(|out| {
        let cs = Span::call_site();
        match construct {
            None => emit::ident(out, "Self", cs),
            Some(id) => {
                emit::punct(out, '|', Spacing::Alone, cs);
                emit::ident(out, "__artemis_inner", cs);
                emit::punct(out, '|', Spacing::Alone, cs);
                emit::ident(out, "Self", cs);
                emit::group(out, Delimiter::Brace, cs, |g| {
                    id.to_tokens(g);
                    emit::punct(g, ':', Spacing::Alone, cs);
                    emit::ident(g, "__artemis_inner", cs);
                });
            }
        }
    });
    let register = lazy(|out| {
        if let (Some(ser), Some(par)) = (ser, par) {
            let vis = &s.vis;
            let name = LitStr::new(&c.name, Span::call_site());
            let doc = format!(
                "Registers the `{}` scalar's coercion (`serialize` / `parse`) on a `ServerBuilder`: pass it to `ServerBuilder::register`.",
                c.name
            );
            out.extend(quote! {
                #[automatically_derived]
                impl #ident {
                    #[doc = #doc]
                    #vis fn register_scalar(__artemis_builder: #krate::ServerBuilder) -> #krate::ServerBuilder {
                        __artemis_builder.scalar_fn(#name, #ser, #par)
                    }
                }
            });
        }
    });
    let tracking = lazy(|out| loaded.emit_tracking(out));
    quote! {
        #[automatically_derived]
        impl #krate::FromValue for #ident {
            #[inline]
            fn from_value(__artemis_value: &#krate::Value) -> ::core::result::Result<Self, #krate::Error> {
                <#inner_ty as #krate::FromValue>::from_value(__artemis_value).map(#wrap)
            }

            #[inline]
            fn absent() -> ::core::option::Option<Self> {
                <#inner_ty as #krate::FromValue>::absent().map(#wrap)
            }
        }
        #[automatically_derived]
        impl #krate::IntoValue for #ident {
            #[inline]
            fn into_value(self) -> #krate::Value {
                <#inner_ty as #krate::IntoValue>::into_value(self.#access)
            }
        }
        #register
        #tracking
    }
}

/// The fallback of `#[derive(Scalar)]`: the two conversions, plus
/// `register_scalar` when `serialize` or `parse` was given.
fn scalar_fallback(c: &Container, s: &ItemStruct) -> TokenStream {
    let krate = c.krate();
    let ident = &s.ident;
    let impls = fallback(
        krate,
        ident,
        &s.generics,
        &[Trait::FromValue, Trait::IntoValue],
    );
    if c.args.get("serialize").is_none() && c.args.get("parse").is_none() {
        return impls;
    }
    let vis = &s.vis;
    let (impl_generics, ty_generics, where_clause) = s.generics.split_for_impl();
    quote! {
        #impls
        #[automatically_derived]
        impl #impl_generics #ident #ty_generics #where_clause {
            #[allow(missing_docs)]
            #vis fn register_scalar(__artemis_builder: #krate::ServerBuilder) -> #krate::ServerBuilder {
                __artemis_builder
            }
        }
    }
}
