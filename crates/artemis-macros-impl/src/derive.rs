//! `#[derive(SimpleObject)]`, `#[derive(InputObject)]`, `#[derive(Enum)]`
//! and `#[derive(Scalar)]`: value conversions written with `artemis-server`'s
//! public helpers, checked against the SDL when the schema is known.

use proc_macro2::{Delimiter, Literal, Spacing, Span, TokenStream};
use quote::{ToTokens, TokenStreamExt, quote};
use syn::{Expr, Fields, Item, ItemEnum, ItemStruct, LitStr};

use crate::args::{Args, Value as ArgValue};
use crate::check;
use crate::diag::Errors;
use crate::emit::{self, CratePath, lazy};
use crate::names::{RenameRule, did_you_mean, strip_raw_owned};
use crate::sdl::{Kind, Loaded, Schema, SchemaSource, TypeInfo};
use crate::types::Shape;

/// A visible field of a `SimpleObject` struct (`ident` and GraphQL name).
pub(crate) struct OutputFieldRef<'a> {
    pub(crate) ident: &'a syn::Ident,
    pub(crate) gql_name: &'a str,
}

/// Emit `TypedObject`, `IntoValue` (for `T` and `Box<T>`), and `AsFieldValue`
/// for a named-field output struct. Shared by both schema-first and code-first
/// `#[derive(SimpleObject)]`.
#[allow(clippy::too_many_lines)]
pub(crate) fn emit_typed_object_impls(
    ident: &syn::Ident,
    generics: &syn::Generics,
    gql_name: &str,
    server: CratePath<'_>,
    visible_fields: &[OutputFieldRef<'_>],
) -> TokenStream {
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    let visible_count = visible_fields.len();

    let field_body = if visible_fields.is_empty() {
        quote! {
            let _ = __artemis_name;
            ::core::option::Option::None
        }
    } else {
        let arms = lazy(|out| {
            let cs = Span::call_site();
            for f in visible_fields {
                let f_ident = f.ident;
                let f_name = f.gql_name;
                quote! {
                    #f_name => ::core::option::Option::Some(
                        #server::__private::Field1::new(&self.#f_ident).__artemis_field()
                    ),
                }
                .to_tokens(out);
                let _ = cs;
            }
        });
        quote! {
            use #server::__private::{FieldTier1 as _, FieldTier2 as _};
            match __artemis_name {
                #arms
                _ => ::core::option::Option::None,
            }
        }
    };

    let take_body = if visible_fields.is_empty() {
        quote! {
            let _ = __artemis_name;
            ::core::option::Option::None
        }
    } else {
        let arms = lazy(|out| {
            for f in visible_fields {
                let f_ident = f.ident;
                let f_name = f.gql_name;
                quote! {
                    #f_name => ::core::option::Option::Some(
                        #server::__private::Take1::new(&mut self.#f_ident).__artemis_take()
                    ),
                }
                .to_tokens(out);
            }
        });
        quote! {
            use #server::__private::{TakeTier1 as _, TakeTier2 as _, TakeTier3 as _};
            match __artemis_name {
                #arms
                _ => ::core::option::Option::None,
            }
        }
    };

    let to_value_body = if visible_fields.is_empty() {
        quote! { #server::OrderedMap::new() }
    } else {
        let inserts = lazy(|out| {
            for f in visible_fields {
                let f_ident = f.ident;
                let f_name = f.gql_name;
                quote! {
                    __artemis_map.insert(
                        ::std::string::String::from(#f_name),
                        #server::__private::Field1::new(&self.#f_ident).__artemis_field().into_value(),
                    );
                }
                .to_tokens(out);
            }
        });
        quote! {
            use #server::__private::{FieldTier1 as _, FieldTier2 as _};
            let mut __artemis_map = #server::OrderedMap::with_capacity(#visible_count);
            #inserts
            __artemis_map
        }
    };

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impl_generics #server::TypedObject for #ident #ty_generics #where_clause {
            #[inline]
            fn type_name(&self) -> &'static str {
                #gql_name
            }

            #[inline]
            fn field(&self, __artemis_name: &str) -> ::core::option::Option<#server::ObjectField<'_>> {
                #field_body
            }

            #[inline]
            fn take_field(&mut self, __artemis_name: &str) -> ::core::option::Option<#server::Value> {
                #take_body
            }

            fn to_value_object(&self) -> #server::OrderedMap<::std::string::String, #server::Value> {
                #to_value_body
            }

            #[inline]
            fn clone_arc(&self) -> ::core::option::Option<::std::sync::Arc<dyn #server::TypedObject>> {
                use #server::__private::{CloneTier1 as _, CloneTier2 as _};
                #server::__private::Clone1::new(self).__artemis_clone_arc()
            }

            #[inline]
            fn as_any(&self) -> &(dyn ::core::any::Any + ::core::marker::Send + ::core::marker::Sync) {
                self
            }

            #[inline]
            fn into_any_arc(
                self: ::std::sync::Arc<Self>,
            ) -> ::std::sync::Arc<dyn ::core::any::Any + ::core::marker::Send + ::core::marker::Sync> {
                self
            }
        }

        #[automatically_derived]
        impl #impl_generics #server::IntoValue for #ident #ty_generics #where_clause {
            #[inline]
            fn into_value(self) -> #server::Value {
                #server::Value::Typed(::std::sync::Arc::new(self))
            }
        }

        #[automatically_derived]
        impl #impl_generics #server::IntoValue for ::std::boxed::Box<#ident #ty_generics> #where_clause {
            #[inline]
            fn into_value(self) -> #server::Value {
                (*self).into_value()
            }
        }

        #[automatically_derived]
        impl #impl_generics #server::AsFieldValue for #ident #ty_generics #where_clause {
            #[inline]
            fn as_field_value(&self) -> #server::ObjectField<'_> {
                match <Self as #server::TypedObject>::clone_arc(self) {
                    ::core::option::Option::Some(__arc) => {
                        #server::ObjectField::Owned(#server::Value::Typed(__arc))
                    }
                    ::core::option::Option::None => #server::ObjectField::Owned(
                        #server::Value::Object(<Self as #server::TypedObject>::to_value_object(self)),
                    ),
                }
            }
        }
    }
}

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
        None => match errors.take(args.str_ref("rename_fields")).flatten() {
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
        },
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
    TypedObject,
    AsFieldValue,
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
            Trait::TypedObject if generics.params.is_empty() => quote! {
                #[automatically_derived]
                impl #impl_generics #krate::TypedObject for #ident #ty_generics #where_clause {
                    fn type_name(&self) -> &'static str { ::core::unreachable!() }
                    fn field(&self, _: &str) -> ::core::option::Option<#krate::ObjectField<'_>> { ::core::unreachable!() }
                    fn to_value_object(&self) -> #krate::OrderedMap<::std::string::String, #krate::Value> { ::core::unreachable!() }
                    fn as_any(&self) -> &(dyn ::core::any::Any + ::core::marker::Send + ::core::marker::Sync) { ::core::unreachable!() }
                    fn into_any_arc(self: ::std::sync::Arc<Self>) -> ::std::sync::Arc<dyn ::core::any::Any + ::core::marker::Send + ::core::marker::Sync> { ::core::unreachable!() }
                }
            },
            Trait::TypedObject => TokenStream::new(),
            Trait::AsFieldValue => quote! {
                #[automatically_derived]
                impl #impl_generics #krate::AsFieldValue for #ident #ty_generics #where_clause {
                    fn as_field_value(&self) -> #krate::ObjectField<'_> {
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

/// Parse `resolvers = "field"` or `resolvers = ["a", "b"]` on a schema-first `SimpleObject`.
fn parse_resolvers_list(args: &Args, errors: &mut Errors) -> Vec<(String, Span)> {
    let Some(named) = args.get("resolvers") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push = |lit: &LitStr, errors: &mut Errors| {
        let val = lit.value();
        if val.is_empty() {
            errors.at(lit.span(), "`resolvers` field name cannot be empty");
            return;
        }
        if out.iter().any(|(prev, _): &(String, Span)| *prev == val) {
            errors.at(
                lit.span(),
                format!("duplicate field `{val}` in `resolvers`"),
            );
            return;
        }
        out.push((val, lit.span()));
    };
    match &named.value {
        ArgValue::Str(s) => push(s, errors),
        ArgValue::StrList(items, span) => {
            if items.is_empty() {
                errors.at(
                    *span,
                    "`resolvers` must name at least one field, e.g. `resolvers = \"warehouse\"` or `resolvers = [\"warehouse\", \"reviews\"]`",
                );
            }
            for item in items {
                push(item, errors);
            }
        }
        other => errors.at(
            other.span(),
            "`resolvers` takes a field name (`resolvers = \"warehouse\"`) or a list of field names (`resolvers = [\"warehouse\", \"reviews\"]`)",
        ),
    }
    out
}

/// `#[derive(SimpleObject)]` (schema-first).
#[allow(clippy::too_many_lines, clippy::items_after_statements)]
pub(crate) fn simple_object(item: TokenStream) -> TokenStream {
    const FALLBACK_TRAITS: &[Trait] = &[Trait::TypedObject, Trait::IntoValue, Trait::AsFieldValue];
    let mut errors = Errors::default();
    let s: ItemStruct = match syn::parse2::<Item>(item) {
        Ok(Item::Struct(s)) => s,
        Ok(other) => {
            return wrong_item(
                &other,
                "`SimpleObject` can only be derived for structs with named fields",
                FALLBACK_TRAITS,
            );
        }
        Err(e) => return e.to_compile_error(),
    };
    reject_generics(&s.generics, "SimpleObject", &mut errors);
    let c = container(
        "#[graphql] on an output object",
        &s.ident,
        &s.attrs,
        &[
            "name",
            "schema",
            "rename_all",
            "rename_fields",
            "resolvers",
            "crate",
        ],
        &mut errors,
    );
    if c.args.get("rename_all").is_some()
        && let Some(rf) = c.args.get("rename_fields")
    {
        errors.at(
            rf.key.span(),
            "`rename_all` and `rename_fields` are synonyms; keep one",
        );
    }
    let resolved_fields = parse_resolvers_list(&c.args, &mut errors);
    let Fields::Named(named) = &s.fields else {
        errors.spanned(
            &s.fields,
            "`SimpleObject` needs named fields: each visible field is a GraphQL field of the same name (camelCased)",
        );
        return finish_errors(
            &errors,
            fallback(c.krate(), &s.ident, &s.generics, FALLBACK_TRAITS),
        );
    };
    let rule = c.rename_all.unwrap_or(RenameRule::CamelCase);
    let krate = c.krate();
    let type_name = &c.name;

    struct F<'a> {
        ident: &'a syn::Ident,
        ty: &'a syn::Type,
        name: String,
        span: Span,
        internal: bool,
        skip: bool,
    }
    let mut fields = Vec::with_capacity(named.named.len());
    for field in &named.named {
        let ident = field.ident.as_ref().expect("named field");
        let args = graphql_args(&field.attrs, &mut errors);
        errors.take(args.check("#[graphql] on an output field", &["name"], 2));
        for (i, p) in args.positional.iter().enumerate() {
            match p.as_ident() {
                Some(id) if id == "internal" || id == "skip" => {
                    if args.positional[..i]
                        .iter()
                        .any(|q| q.as_ident().is_some_and(|q| q == id))
                    {
                        errors.at(p.span(), format!("`{id}` is given twice"));
                    }
                }
                _ => errors.at(p.span(), "expected `internal`, `skip` or `name = \"...\"`"),
            }
        }
        let internal = args.flag("internal").is_some();
        let skip = args.flag("skip").is_some();
        if internal && skip {
            errors.at(
                args.flag("skip").expect("set"),
                "choose either `internal` or `skip`, not both",
            );
        }
        let (name, span) = match errors.take(args.str_ref("name")).flatten() {
            Some(n) => (n.value(), n.span()),
            None => (
                rule.apply_owned(strip_raw_owned(ident.to_string())),
                ident.span(),
            ),
        };
        if (internal || skip)
            && let Some(n) = args.get("name")
        {
            errors.at(
                n.key.span(),
                format!(
                    "`{}` fields are hidden from GraphQL; remove `name`",
                    if internal { "internal" } else { "skip" }
                ),
            );
        }
        if !internal
            && !skip
            && let Some(prev) = fields
                .iter()
                .find(|prev: &&F<'_>| !prev.internal && !prev.skip && prev.name == name)
        {
            errors.at(
                span,
                format!(
                    "`{name}` is already the GraphQL name of field `{}`",
                    prev.ident
                ),
            );
        }
        fields.push(F {
            ident,
            ty: &field.ty,
            name,
            span,
            internal,
            skip,
        });
    }

    // Check `resolvers` against visible struct fields (independent of SDL).
    for (rname, rspan) in &resolved_fields {
        if let Some(f) = fields
            .iter()
            .find(|f| !f.internal && !f.skip && f.name == *rname)
        {
            errors.at(
                *rspan,
                format!(
                    "field `{rname}` is both a visible field on the struct (`{}`) and listed in `resolvers`; mark the struct field `#[graphql(internal)]` or remove `{rname}` from `resolvers`",
                    f.ident
                ),
            );
        }
    }

    let loaded = schema(&c, &mut errors);
    if let Some(schema) = &loaded.schema
        && let Some(info) = sdl_type(schema, &c, Kind::Object, "SimpleObject", &mut errors)
    {
        for (rname, rspan) in &resolved_fields {
            if info.field(rname).is_none() {
                errors.at(
                    *rspan,
                    format!(
                        "object type `{type_name}` has no field `{rname}`{}",
                        did_you_mean(rname, info.fields.iter().map(|f| f.name.as_str()))
                    ),
                );
            }
        }
        for f in fields.iter().filter(|f| !f.internal && !f.skip) {
            match info.field(&f.name) {
                None => errors.at(
                    f.span,
                    format!(
                        "object type `{type_name}` has no field `{}`{}; mark Rust-only fields with `#[graphql(internal)]` or `#[graphql(skip)]`",
                        f.name,
                        did_you_mean(&f.name, info.fields.iter().map(|s| s.name.as_str()))
                    ),
                ),
                Some(sdl_field) => {
                    if !sdl_field.args.is_empty() {
                        errors.at(
                            f.span,
                            format!(
                                "field `{type_name}.{}` takes arguments in the schema, so a struct field cannot serve it; mark it `#[graphql(internal)]` and register a field resolver",
                                f.name
                            ),
                        );
                    } else if let Err(e) =
                        check::output(&schema.index, &sdl_field.ty, &Shape::of(f.ty))
                    {
                        errors.spanned(
                            f.ty,
                            format!("field `{type_name}.{}`: {e}", f.name),
                        );
                    }
                }
            }
        }
        for sdl_field in info
            .fields
            .iter()
            .filter(|f| f.args.is_empty() && !f.is_external)
        {
            let on_struct = fields
                .iter()
                .any(|f| !f.internal && !f.skip && f.name == sdl_field.name);
            let declared_resolved = resolved_fields.iter().any(|(n, _)| *n == sdl_field.name);
            if !on_struct && !declared_resolved {
                errors.at(
                    s.ident.span(),
                    format!(
                        "object type `{type_name}` has field `{}: {}` and the struct has no field for it; add the field, or declare it as resolved with `#[graphql(resolvers = \"{}\")]`",
                        sdl_field.name, sdl_field.ty, sdl_field.name
                    ),
                );
            }
        }
    }

    let ident = &s.ident;
    if !errors.is_empty() {
        return finish_errors(
            &errors,
            fallback(krate, ident, &s.generics, FALLBACK_TRAITS),
        );
    }

    let visible: Vec<OutputFieldRef<'_>> = fields
        .iter()
        .filter(|f| !f.internal && !f.skip)
        .map(|f| OutputFieldRef {
            ident: f.ident,
            gql_name: f.name.as_str(),
        })
        .collect();
    let impls = emit_typed_object_impls(ident, &s.generics, type_name, krate, &visible);
    let tracking = lazy(|out| loaded.emit_tracking(out));
    quote! {
        #impls
        #tracking
    }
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
        #[automatically_derived]
        impl #krate::AsFieldValue for #ident {
            #[inline]
            fn as_field_value(&self) -> #krate::ObjectField<'_> {
                #krate::ObjectField::Enum(match self { #into })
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
        #[automatically_derived]
        impl #krate::AsFieldValue for #ident {
            #[inline]
            fn as_field_value(&self) -> #krate::ObjectField<'_> {
                use #krate::__private::{FieldTier1 as _, FieldTier2 as _};
                #krate::__private::Field1::new(&self.#access).__artemis_field()
            }
        }
        #[automatically_derived]
        impl #krate::TakeFieldValue for #ident {
            #[inline]
            fn take_field_value(&mut self) -> #krate::Value {
                use #krate::__private::{TakeTier1 as _, TakeTier2 as _, TakeTier3 as _};
                #krate::__private::Take1::new(&mut self.#access).__artemis_take()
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
