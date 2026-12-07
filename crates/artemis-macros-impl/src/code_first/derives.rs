//! Code-first derives: `SimpleObject`, `InputObject`, `Enum`, `Union`,
//! `Interface`, and `Scalar`.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Expr, Fields, ItemEnum, ItemStruct, LitStr, Type};

use crate::diag::Errors;
use crate::names::{RenameRule, strip_raw};

use super::{
    CfCrate, Directives, default_expr_to_ast, extract_doc_comment, ident_name_span, opt_desc_call,
    parse_crate_type, parse_rename_rule, push_syn_err,
};

// ---------------------------------------------------------------------------
// SimpleObject
// ---------------------------------------------------------------------------

struct SimpleField {
    ident: syn::Ident,
    ty: Type,
    gql_name: String,
    desc: Option<String>,
    skip: bool,
    internal: bool,
    directives: Directives,
}

#[allow(clippy::too_many_lines)]
pub(super) fn simple_object(input: TokenStream) -> TokenStream {
    let item: ItemStruct = match syn::parse2(input) {
        Ok(s) => s,
        Err(e) => return e.to_compile_error(),
    };
    let mut errors = Errors::default();

    let Fields::Named(named) = &item.fields else {
        errors.spanned(
            &item.ident,
            "`SimpleObject` requires a struct with named fields",
        );
        return errors.to_compile_errors();
    };

    let (default_name, _) = ident_name_span(&item.ident);
    let mut gql_name = default_name;
    let mut rename_fields = RenameRule::CamelCase;
    let mut complex = false;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();
    let mut implements: Vec<LitStr> = Vec::new();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                gql_name = s.value();
                Ok(())
            } else if meta.path.is_ident("rename_fields") || meta.path.is_ident("rename_all") {
                let s: LitStr = meta.value()?.parse()?;
                if let Some(r) = parse_rename_rule(&s, &mut errors) {
                    rename_fields = r;
                }
                Ok(())
            } else if meta.path.is_ident("complex") {
                complex = true;
                Ok(())
            } else if meta.path.is_ident("implements") {
                let s: LitStr = meta.value()?.parse()?;
                implements.push(s);
                Ok(())
            } else if meta.path.is_ident("crate") {
                cf.set(parse_crate_type(&meta)?);
                Ok(())
            } else if meta.path.is_ident("server_crate") {
                server_override = Some(parse_crate_type(&meta)?);
                Ok(())
            } else if directives.try_parse_meta(&meta, &cf)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `SimpleObject`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let container_desc = extract_doc_comment(&item.attrs);

    let mut fields = Vec::with_capacity(named.named.len());
    for f in &named.named {
        let Some(f_ident) = f.ident.clone() else {
            continue;
        };
        let raw_name = strip_raw(&f_ident.to_string()).to_owned();
        let mut f_gql_name = rename_fields.apply(&raw_name);
        let mut skip = false;
        let mut internal = false;
        let mut f_dirs = Directives::default();
        let mut has_explicit_deprecation = false;

        for attr in f.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
            if let Err(e) = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("name") {
                    let s: LitStr = meta.value()?.parse()?;
                    f_gql_name = s.value();
                    Ok(())
                } else if meta.path.is_ident("skip") {
                    skip = true;
                    Ok(())
                } else if meta.path.is_ident("internal") {
                    internal = true;
                    Ok(())
                } else {
                    if meta.path.is_ident("deprecation") {
                        has_explicit_deprecation = true;
                    }
                    if f_dirs.try_parse_meta(&meta, &cf)? {
                        Ok(())
                    } else {
                        Err(meta.error("unknown attribute on `SimpleObject` field"))
                    }
                }
            }) {
                push_syn_err(&mut errors, e);
            }
        }
        if !has_explicit_deprecation {
            f_dirs.add_rust_deprecated(&f.attrs, &cf);
        }

        fields.push(SimpleField {
            ident: f_ident,
            ty: f.ty.clone(),
            gql_name: f_gql_name,
            desc: extract_doc_comment(&f.attrs),
            skip,
            internal,
            directives: f_dirs,
        });
    }

    if !errors.is_empty() {
        return errors.to_compile_errors();
    }

    let ident = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let cf_tok = cf.tokens();
    let server_tok = cf.server_tokens(server_override.as_ref());

    // IntoValue: include all non-skip fields (visible + internal).
    let serialized_fields: Vec<&SimpleField> = fields.iter().filter(|f| !f.skip).collect();
    let cap = serialized_fields.len();
    let insert_stmts = serialized_fields.iter().map(|f| {
        let f_ident = &f.ident;
        let key = &f.gql_name;
        quote! {
            __map.insert(
                ::std::string::String::from(#key),
                #server_tok::IntoValue::into_value(self.#f_ident),
            );
        }
    });

    // FromValue: generate when there are no `skip` fields so `#[object(complex)]`
    // `&self` and `#[parent]` work out of the box without requiring `Default`.
    let has_skip = fields.iter().any(|f| f.skip);
    let from_value_impl = if has_skip {
        TokenStream::new()
    } else {
        let read_fields = fields.iter().map(|f| {
            let f_ident = &f.ident;
            let key = &f.gql_name;
            quote! {
                #f_ident: #server_tok::input_field(__object, #gql_name, #key)?,
            }
        });
        quote! {
            #[automatically_derived]
            #[allow(deprecated)]
            impl #impl_generics #server_tok::FromValue for #ident #ty_generics #where_clause {
                fn from_value(__value: &#server_tok::Value) -> #server_tok::Result<Self> {
                    let __object = #server_tok::input_object(__value, #gql_name)?;
                    ::core::result::Result::Ok(Self {
                        #(#read_fields)*
                    })
                }
            }

            #[automatically_derived]
            impl #impl_generics #server_tok::FromValue for ::std::boxed::Box<#ident #ty_generics> #where_clause {
                fn from_value(__value: &#server_tok::Value) -> #server_tok::Result<Self> {
                    <#ident #ty_generics as #server_tok::FromValue>::from_value(__value)
                        .map(::std::boxed::Box::new)
                }
            }
        }
    };

    // GraphQLType: register visible fields only (not `skip` or `internal`).
    let visible_fields: Vec<&SimpleField> =
        fields.iter().filter(|f| !f.skip && !f.internal).collect();

    let register_field_types = visible_fields.iter().map(|f| {
        let f_ty = &f.ty;
        quote! {
            #cf_tok::register_output::<#f_ty>(__registry);
        }
    });

    let field_meta_exprs = visible_fields.iter().map(|f| {
        let f_ty = &f.ty;
        let key = &f.gql_name;
        let desc_call = opt_desc_call(f.desc.as_deref());
        let dir_calls = f.directives.exprs.iter().map(|d| quote!(.directive(#d)));
        quote! {
            .field(
                #cf_tok::FieldMeta::new(#key, #cf_tok::output_type_ref::<#f_ty>())
                    #desc_call
                    #(#dir_calls)*
            )
        }
    });

    let container_desc_call = opt_desc_call(container_desc.as_deref());
    let container_dir_calls = directives.exprs.iter().map(|d| quote!(.directive(#d)));
    let implements_calls = implements.iter().map(|i| quote!(.implements(#i)));

    let complex_call = if complex {
        quote! {
            <Self as #cf_tok::ComplexObject>::register_complex(__registry);
        }
    } else {
        TokenStream::new()
    };

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impl_generics #server_tok::IntoValue for #ident #ty_generics #where_clause {
            fn into_value(self) -> #server_tok::Value {
                let mut __map = #server_tok::OrderedMap::with_capacity(#cap);
                #(#insert_stmts)*
                #server_tok::Value::Object(__map)
            }
        }

        #[automatically_derived]
        impl #impl_generics #server_tok::IntoValue for ::std::boxed::Box<#ident #ty_generics> #where_clause {
            fn into_value(self) -> #server_tok::Value {
                (*self).into_value()
            }
        }

        #from_value_impl

        impl #impl_generics #cf_tok::GraphQLType for #ident #ty_generics #where_clause {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf_tok::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                #(#register_field_types)*
                __registry.register_object(
                    #cf_tok::ObjectMeta::new(#gql_name)
                        #container_desc_call
                        #(#implements_calls)*
                        #(#container_dir_calls)*
                        #(#field_meta_exprs)*
                );
                #complex_call
            }
        }

        impl #impl_generics #cf_tok::OutputType for #ident #ty_generics #where_clause {}
    }
}

// ---------------------------------------------------------------------------
// InputObject
// ---------------------------------------------------------------------------

enum DefaultMode {
    None,
    TraitDefault,
    Expr(Expr),
}

struct InputField {
    ident: syn::Ident,
    ty: Type,
    gql_name: String,
    desc: Option<String>,
    default: DefaultMode,
    default_sdl: Option<LitStr>,
    directives: Directives,
}

#[allow(clippy::too_many_lines)]
pub(super) fn input_object(input: TokenStream) -> TokenStream {
    let item: ItemStruct = match syn::parse2(input) {
        Ok(s) => s,
        Err(e) => return e.to_compile_error(),
    };
    let mut errors = Errors::default();

    let Fields::Named(named) = &item.fields else {
        errors.spanned(
            &item.ident,
            "`InputObject` requires a struct with named fields",
        );
        return errors.to_compile_errors();
    };

    let (default_name, _) = ident_name_span(&item.ident);
    let mut gql_name = default_name;
    let mut rename_fields = RenameRule::CamelCase;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                gql_name = s.value();
                Ok(())
            } else if meta.path.is_ident("rename_fields") || meta.path.is_ident("rename_all") {
                let s: LitStr = meta.value()?.parse()?;
                if let Some(r) = parse_rename_rule(&s, &mut errors) {
                    rename_fields = r;
                }
                Ok(())
            } else if meta.path.is_ident("crate") {
                cf.set(parse_crate_type(&meta)?);
                Ok(())
            } else if meta.path.is_ident("server_crate") {
                server_override = Some(parse_crate_type(&meta)?);
                Ok(())
            } else if directives.try_parse_meta(&meta, &cf)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `InputObject`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let container_desc = extract_doc_comment(&item.attrs);

    let mut fields = Vec::with_capacity(named.named.len());
    for f in &named.named {
        let Some(f_ident) = f.ident.clone() else {
            continue;
        };
        let raw_name = strip_raw(&f_ident.to_string()).to_owned();
        let mut f_gql_name = rename_fields.apply(&raw_name);
        let mut default = DefaultMode::None;
        let mut default_sdl = None;
        let mut f_dirs = Directives::default();
        let mut has_explicit_deprecation = false;

        for attr in f.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
            if let Err(e) = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("name") {
                    let s: LitStr = meta.value()?.parse()?;
                    f_gql_name = s.value();
                    Ok(())
                } else if meta.path.is_ident("default") {
                    if meta.input.peek(syn::Token![=]) {
                        let expr: Expr = meta.value()?.parse()?;
                        default = DefaultMode::Expr(expr);
                    } else {
                        default = DefaultMode::TraitDefault;
                    }
                    Ok(())
                } else if meta.path.is_ident("default_sdl") {
                    let s: LitStr = meta.value()?.parse()?;
                    default_sdl = Some(s);
                    Ok(())
                } else {
                    if meta.path.is_ident("deprecation") {
                        has_explicit_deprecation = true;
                    }
                    if f_dirs.try_parse_meta(&meta, &cf)? {
                        Ok(())
                    } else {
                        Err(meta.error("unknown attribute on `InputObject` field"))
                    }
                }
            }) {
                push_syn_err(&mut errors, e);
            }
        }
        if !has_explicit_deprecation {
            f_dirs.add_rust_deprecated(&f.attrs, &cf);
        }

        fields.push(InputField {
            ident: f_ident,
            ty: f.ty.clone(),
            gql_name: f_gql_name,
            desc: extract_doc_comment(&f.attrs),
            default,
            default_sdl,
            directives: f_dirs,
        });
    }

    if !errors.is_empty() {
        return errors.to_compile_errors();
    }

    let ident = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let cf_tok = cf.tokens();
    let server_tok = cf.server_tokens(server_override.as_ref());

    let read_fields = fields.iter().map(|f| {
        let f_ident = &f.ident;
        let key = &f.gql_name;
        match &f.default {
            DefaultMode::None => quote! {
                #f_ident: #server_tok::input_field(__object, #gql_name, #key)?,
            },
            DefaultMode::TraitDefault => quote! {
                #f_ident: #server_tok::input_field_or_else(
                    __object,
                    #gql_name,
                    #key,
                    ::core::default::Default::default,
                )?,
            },
            DefaultMode::Expr(expr) => quote! {
                #f_ident: #server_tok::input_field_or_else(
                    __object,
                    #gql_name,
                    #key,
                    || #expr,
                )?,
            },
        }
    });

    let register_field_types = fields.iter().map(|f| {
        let f_ty = &f.ty;
        quote! {
            #cf_tok::register_input::<#f_ty>(__registry);
        }
    });

    let field_meta_exprs = fields.iter().map(|f| {
        let f_ty = &f.ty;
        let key = &f.gql_name;
        let desc_call = opt_desc_call(f.desc.as_deref());
        let dir_calls = f.directives.exprs.iter().map(|d| quote!(.directive(#d)));
        let default_call = if let Some(sdl) = &f.default_sdl {
            quote!(.default_value(#cf_tok::parse_const_value(#sdl)))
        } else {
            match &f.default {
                DefaultMode::None | DefaultMode::TraitDefault => TokenStream::new(),
                DefaultMode::Expr(expr) => {
                    let ast_expr = default_expr_to_ast(expr, &cf_tok, &server_tok);
                    quote!(.default_value(#ast_expr))
                }
            }
        };
        quote! {
            .field(
                #cf_tok::InputValueMeta::new(#key, #cf_tok::input_type_ref::<#f_ty>())
                    #desc_call
                    #default_call
                    #(#dir_calls)*
            )
        }
    });

    let container_desc_call = opt_desc_call(container_desc.as_deref());
    let container_dir_calls = directives.exprs.iter().map(|d| quote!(.directive(#d)));

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impl_generics #server_tok::FromValue for #ident #ty_generics #where_clause {
            fn from_value(__value: &#server_tok::Value) -> #server_tok::Result<Self> {
                let __object = #server_tok::input_object(__value, #gql_name)?;
                ::core::result::Result::Ok(Self {
                    #(#read_fields)*
                })
            }
        }

        #[automatically_derived]
        impl #impl_generics #server_tok::FromValue for ::std::boxed::Box<#ident #ty_generics> #where_clause {
            fn from_value(__value: &#server_tok::Value) -> #server_tok::Result<Self> {
                <#ident #ty_generics as #server_tok::FromValue>::from_value(__value)
                    .map(::std::boxed::Box::new)
            }
        }

        impl #impl_generics #cf_tok::GraphQLType for #ident #ty_generics #where_clause {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf_tok::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                #(#register_field_types)*
                __registry.register_input_object(
                    #cf_tok::InputObjectMeta::new(#gql_name)
                        #container_desc_call
                        #(#container_dir_calls)*
                        #(#field_meta_exprs)*
                );
            }
        }

        impl #impl_generics #cf_tok::InputType for #ident #ty_generics #where_clause {}
    }
}

// ---------------------------------------------------------------------------
// Enum
// ---------------------------------------------------------------------------

struct EnumVariant {
    ident: syn::Ident,
    gql_name: String,
    desc: Option<String>,
    directives: Directives,
}

#[allow(clippy::too_many_lines)]
pub(super) fn enumeration(input: TokenStream) -> TokenStream {
    let item: ItemEnum = match syn::parse2(input) {
        Ok(e) => e,
        Err(e) => return e.to_compile_error(),
    };
    let mut errors = Errors::default();

    let (default_name, _) = ident_name_span(&item.ident);
    let mut gql_name = default_name;
    let mut rename_items = RenameRule::ScreamingSnakeCase;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                gql_name = s.value();
                Ok(())
            } else if meta.path.is_ident("rename_items") || meta.path.is_ident("rename_all") {
                let s: LitStr = meta.value()?.parse()?;
                if let Some(r) = parse_rename_rule(&s, &mut errors) {
                    rename_items = r;
                }
                Ok(())
            } else if meta.path.is_ident("crate") {
                cf.set(parse_crate_type(&meta)?);
                Ok(())
            } else if meta.path.is_ident("server_crate") {
                server_override = Some(parse_crate_type(&meta)?);
                Ok(())
            } else if directives.try_parse_meta(&meta, &cf)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `Enum`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let container_desc = extract_doc_comment(&item.attrs);

    let mut variants = Vec::with_capacity(item.variants.len());
    for v in &item.variants {
        if !matches!(v.fields, Fields::Unit) {
            errors.spanned(
                v,
                "`Enum` variants must be unit variants (use `Union` or `Interface` for data variants)",
            );
            continue;
        }
        let raw_name = strip_raw(&v.ident.to_string()).to_owned();
        let mut v_gql_name = rename_items.apply(&raw_name);
        let mut v_dirs = Directives::default();
        let mut has_explicit_deprecation = false;

        for attr in v.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
            if let Err(e) = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("name") {
                    let s: LitStr = meta.value()?.parse()?;
                    v_gql_name = s.value();
                    Ok(())
                } else {
                    if meta.path.is_ident("deprecation") {
                        has_explicit_deprecation = true;
                    }
                    if v_dirs.try_parse_meta(&meta, &cf)? {
                        Ok(())
                    } else {
                        Err(meta.error("unknown attribute on `Enum` variant"))
                    }
                }
            }) {
                push_syn_err(&mut errors, e);
            }
        }
        if !has_explicit_deprecation {
            v_dirs.add_rust_deprecated(&v.attrs, &cf);
        }

        variants.push(EnumVariant {
            ident: v.ident.clone(),
            gql_name: v_gql_name,
            desc: extract_doc_comment(&v.attrs),
            directives: v_dirs,
        });
    }

    if !errors.is_empty() {
        return errors.to_compile_errors();
    }

    let ident = &item.ident;
    let cf_tok = cf.tokens();
    let server_tok = cf.server_tokens(server_override.as_ref());

    let from_arms = variants.iter().map(|v| {
        let v_ident = &v.ident;
        let name = &v.gql_name;
        quote!(#name => ::core::result::Result::Ok(Self::#v_ident),)
    });
    let into_arms = variants.iter().map(|v| {
        let v_ident = &v.ident;
        let name = &v.gql_name;
        quote!(Self::#v_ident => #server_tok::Value::Enum(::std::string::String::from(#name)),)
    });
    let value_meta_exprs = variants.iter().map(|v| {
        let name = &v.gql_name;
        let desc_call = opt_desc_call(v.desc.as_deref());
        let dir_calls = v.directives.exprs.iter().map(|d| quote!(.directive(#d)));
        quote! {
            .value(
                #cf_tok::EnumValueMeta::new(#name)
                    #desc_call
                    #(#dir_calls)*
            )
        }
    });

    let container_desc_call = opt_desc_call(container_desc.as_deref());
    let container_dir_calls = directives.exprs.iter().map(|d| quote!(.directive(#d)));

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #server_tok::FromValue for #ident {
            fn from_value(__value: &#server_tok::Value) -> #server_tok::Result<Self> {
                match #server_tok::enum_value(__value, #gql_name)? {
                    #(#from_arms)*
                    __other => ::core::result::Result::Err(
                        #server_tok::unknown_enum_value(#gql_name, __other),
                    ),
                }
            }
        }

        #[automatically_derived]
        #[allow(deprecated)]
        impl #server_tok::IntoValue for #ident {
            fn into_value(self) -> #server_tok::Value {
                match self {
                    #(#into_arms)*
                }
            }
        }

        impl #cf_tok::GraphQLType for #ident {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf_tok::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                __registry.register_enum(
                    #cf_tok::EnumMeta::new(#gql_name)
                        #container_desc_call
                        #(#container_dir_calls)*
                        #(#value_meta_exprs)*
                );
            }
        }

        impl #cf_tok::InputType for #ident {}
        impl #cf_tok::OutputType for #ident {}
    }
}

// ---------------------------------------------------------------------------
// Union
// ---------------------------------------------------------------------------

struct MemberVariant {
    ident: syn::Ident,
    inner_ty: Type,
}

fn parse_member_variants(
    item: &ItemEnum,
    derive_name: &str,
    errors: &mut Errors,
) -> Vec<MemberVariant> {
    let mut members = Vec::with_capacity(item.variants.len());
    for v in &item.variants {
        match &v.fields {
            Fields::Unnamed(u) if u.unnamed.len() == 1 => {
                members.push(MemberVariant {
                    ident: v.ident.clone(),
                    inner_ty: u.unnamed[0].ty.clone(),
                });
            }
            _ => {
                errors.spanned(
                    v,
                    format!("`{derive_name}` variants must be single-field tuple variants like `Variant(Type)`"),
                );
            }
        }
    }
    members
}

#[allow(clippy::too_many_lines)]
pub(super) fn union(input: TokenStream) -> TokenStream {
    let item: ItemEnum = match syn::parse2(input) {
        Ok(e) => e,
        Err(e) => return e.to_compile_error(),
    };
    let mut errors = Errors::default();

    let (default_name, _) = ident_name_span(&item.ident);
    let mut gql_name = default_name;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                gql_name = s.value();
                Ok(())
            } else if meta.path.is_ident("crate") {
                cf.set(parse_crate_type(&meta)?);
                Ok(())
            } else if meta.path.is_ident("server_crate") {
                server_override = Some(parse_crate_type(&meta)?);
                Ok(())
            } else if directives.try_parse_meta(&meta, &cf)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `Union`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let container_desc = extract_doc_comment(&item.attrs);
    let members = parse_member_variants(&item, "Union", &mut errors);

    if !errors.is_empty() {
        return errors.to_compile_errors();
    }

    let ident = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let cf_tok = cf.tokens();
    let server_tok = cf.server_tokens(server_override.as_ref());

    let into_arms = members.iter().map(|m| {
        let v_ident = &m.ident;
        let inner_ty = &m.inner_ty;
        quote! {
            Self::#v_ident(__inner) => {
                let mut __val = #server_tok::IntoValue::into_value(__inner);
                if let #server_tok::Value::Object(ref mut __map) = __val {
                    __map.insert(
                        ::std::string::String::from("__typename"),
                        #server_tok::Value::String(
                            <#inner_ty as #cf_tok::GraphQLType>::type_name().into_owned(),
                        ),
                    );
                }
                __val
            }
        }
    });

    let register_members = members.iter().map(|m| {
        let inner_ty = &m.inner_ty;
        quote! {
            #cf_tok::register_output::<#inner_ty>(__registry);
        }
    });

    let member_calls = members.iter().map(|m| {
        let inner_ty = &m.inner_ty;
        quote! {
            .member(<#inner_ty as #cf_tok::GraphQLType>::type_name())
        }
    });

    let container_desc_call = opt_desc_call(container_desc.as_deref());
    let container_dir_calls = directives.exprs.iter().map(|d| quote!(.directive(#d)));

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impl_generics #server_tok::IntoValue for #ident #ty_generics #where_clause {
            fn into_value(self) -> #server_tok::Value {
                match self {
                    #(#into_arms)*
                }
            }
        }

        impl #impl_generics #cf_tok::GraphQLType for #ident #ty_generics #where_clause {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf_tok::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                #(#register_members)*
                __registry.register_union(
                    #cf_tok::UnionMeta::new(#gql_name)
                        #container_desc_call
                        #(#container_dir_calls)*
                        #(#member_calls)*
                );
            }
        }

        impl #impl_generics #cf_tok::OutputType for #ident #ty_generics #where_clause {}
    }
}

// ---------------------------------------------------------------------------
// Interface
// ---------------------------------------------------------------------------

struct InterfaceArg {
    name: String,
    ty: Type,
    desc: Option<String>,
    default: Option<Expr>,
    default_sdl: Option<LitStr>,
    directives: Directives,
}

struct InterfaceField {
    name: String,
    ty: Type,
    desc: Option<String>,
    args: Vec<InterfaceArg>,
    directives: Directives,
}

#[allow(clippy::too_many_lines)]
pub(super) fn interface(input: TokenStream) -> TokenStream {
    let item: ItemEnum = match syn::parse2(input) {
        Ok(e) => e,
        Err(e) => return e.to_compile_error(),
    };
    let mut errors = Errors::default();

    let (default_name, _) = ident_name_span(&item.ident);
    let mut gql_name = default_name;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();
    let mut implements: Vec<LitStr> = Vec::new();
    let mut iface_fields: Vec<InterfaceField> = Vec::new();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                gql_name = s.value();
                Ok(())
            } else if meta.path.is_ident("implements") {
                let s: LitStr = meta.value()?.parse()?;
                implements.push(s);
                Ok(())
            } else if meta.path.is_ident("crate") {
                cf.set(parse_crate_type(&meta)?);
                Ok(())
            } else if meta.path.is_ident("server_crate") {
                server_override = Some(parse_crate_type(&meta)?);
                Ok(())
            } else if meta.path.is_ident("field") {
                let mut f_name: Option<LitStr> = None;
                let mut f_ty: Option<Type> = None;
                let mut f_desc: Option<String> = None;
                let mut f_args: Vec<InterfaceArg> = Vec::new();
                let mut f_dirs = Directives::default();

                meta.parse_nested_meta(|nested| {
                    if nested.path.is_ident("name") {
                        f_name = Some(nested.value()?.parse()?);
                        Ok(())
                    } else if nested.path.is_ident("ty") {
                        let s: LitStr = nested.value()?.parse()?;
                        f_ty = Some(s.parse()?);
                        Ok(())
                    } else if nested.path.is_ident("desc") {
                        let s: LitStr = nested.value()?.parse()?;
                        f_desc = Some(s.value());
                        Ok(())
                    } else if nested.path.is_ident("arg") {
                        let mut a_name: Option<LitStr> = None;
                        let mut a_ty: Option<Type> = None;
                        let mut a_desc: Option<String> = None;
                        let mut a_default: Option<Expr> = None;
                        let mut a_default_sdl: Option<LitStr> = None;
                        let mut a_dirs = Directives::default();

                        nested.parse_nested_meta(|am| {
                            if am.path.is_ident("name") {
                                a_name = Some(am.value()?.parse()?);
                                Ok(())
                            } else if am.path.is_ident("ty") {
                                let s: LitStr = am.value()?.parse()?;
                                a_ty = Some(s.parse()?);
                                Ok(())
                            } else if am.path.is_ident("desc") {
                                let s: LitStr = am.value()?.parse()?;
                                a_desc = Some(s.value());
                                Ok(())
                            } else if am.path.is_ident("default") {
                                a_default = Some(am.value()?.parse()?);
                                Ok(())
                            } else if am.path.is_ident("default_sdl") {
                                a_default_sdl = Some(am.value()?.parse()?);
                                Ok(())
                            } else if a_dirs.try_parse_meta(&am, &cf)? {
                                Ok(())
                            } else {
                                Err(am.error("unknown attribute inside `arg(...)`"))
                            }
                        })?;

                        let a_name = a_name
                            .ok_or_else(|| nested.error("`arg(...)` requires `name = \"...\"`"))?;
                        let a_ty =
                            a_ty.ok_or_else(|| nested.error("`arg(...)` requires `ty = \"...\"`"))?;
                        f_args.push(InterfaceArg {
                            name: a_name.value(),
                            ty: a_ty,
                            desc: a_desc,
                            default: a_default,
                            default_sdl: a_default_sdl,
                            directives: a_dirs,
                        });
                        Ok(())
                    } else if f_dirs.try_parse_meta(&nested, &cf)? {
                        Ok(())
                    } else {
                        Err(nested.error("unknown attribute inside `field(...)`"))
                    }
                })?;

                let f_name =
                    f_name.ok_or_else(|| meta.error("`field(...)` requires `name = \"...\"`"))?;
                let f_ty =
                    f_ty.ok_or_else(|| meta.error("`field(...)` requires `ty = \"...\"`"))?;
                iface_fields.push(InterfaceField {
                    name: f_name.value(),
                    ty: f_ty,
                    desc: f_desc,
                    args: f_args,
                    directives: f_dirs,
                });
                Ok(())
            } else if directives.try_parse_meta(&meta, &cf)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `Interface`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let container_desc = extract_doc_comment(&item.attrs);
    let members = parse_member_variants(&item, "Interface", &mut errors);

    if !errors.is_empty() {
        return errors.to_compile_errors();
    }

    let ident = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let cf_tok = cf.tokens();
    let server_tok = cf.server_tokens(server_override.as_ref());

    let into_arms = members.iter().map(|m| {
        let v_ident = &m.ident;
        let inner_ty = &m.inner_ty;
        quote! {
            Self::#v_ident(__inner) => {
                let mut __val = #server_tok::IntoValue::into_value(__inner);
                if let #server_tok::Value::Object(ref mut __map) = __val {
                    __map.insert(
                        ::std::string::String::from("__typename"),
                        #server_tok::Value::String(
                            <#inner_ty as #cf_tok::GraphQLType>::type_name().into_owned(),
                        ),
                    );
                }
                __val
            }
        }
    });

    let register_members = members.iter().map(|m| {
        let inner_ty = &m.inner_ty;
        quote! {
            #cf_tok::register_output::<#inner_ty>(__registry);
            __registry.add_interface_impl(
                <#inner_ty as #cf_tok::GraphQLType>::type_name(),
                #gql_name,
            );
        }
    });

    let register_field_types = iface_fields.iter().map(|f| {
        let f_ty = &f.ty;
        let reg_args = f.args.iter().map(|a| {
            let a_ty = &a.ty;
            quote!(#cf_tok::register_input::<#a_ty>(__registry);)
        });
        quote! {
            #cf_tok::register_output::<#f_ty>(__registry);
            #(#reg_args)*
        }
    });

    let field_meta_exprs = iface_fields.iter().map(|f| {
        let f_name = &f.name;
        let f_ty = &f.ty;
        let desc_call = opt_desc_call(f.desc.as_deref());
        let dir_calls = f.directives.exprs.iter().map(|d| quote!(.directive(#d)));
        let arg_calls = f.args.iter().map(|a| {
            let a_name = &a.name;
            let a_ty = &a.ty;
            let a_desc = opt_desc_call(a.desc.as_deref());
            let a_dirs = a.directives.exprs.iter().map(|d| quote!(.directive(#d)));
            let a_default = if let Some(sdl) = &a.default_sdl {
                quote!(.default_value(#cf_tok::parse_const_value(#sdl)))
            } else if let Some(expr) = &a.default {
                let ast_expr = default_expr_to_ast(expr, &cf_tok, &server_tok);
                quote!(.default_value(#ast_expr))
            } else {
                TokenStream::new()
            };
            quote! {
                .arg(
                    #cf_tok::InputValueMeta::new(#a_name, #cf_tok::input_type_ref::<#a_ty>())
                        #a_desc
                        #a_default
                        #(#a_dirs)*
                )
            }
        });
        quote! {
            .field(
                #cf_tok::FieldMeta::new(#f_name, #cf_tok::output_type_ref::<#f_ty>())
                    #desc_call
                    #(#arg_calls)*
                    #(#dir_calls)*
            )
        }
    });

    let container_desc_call = opt_desc_call(container_desc.as_deref());
    let container_dir_calls = directives.exprs.iter().map(|d| quote!(.directive(#d)));
    let implements_calls = implements.iter().map(|i| quote!(.implements(#i)));

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impl_generics #server_tok::IntoValue for #ident #ty_generics #where_clause {
            fn into_value(self) -> #server_tok::Value {
                match self {
                    #(#into_arms)*
                }
            }
        }

        impl #impl_generics #cf_tok::GraphQLType for #ident #ty_generics #where_clause {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf_tok::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                #(#register_field_types)*
                __registry.register_interface(
                    #cf_tok::InterfaceMeta::new(#gql_name)
                        #container_desc_call
                        #(#implements_calls)*
                        #(#container_dir_calls)*
                        #(#field_meta_exprs)*
                );
                #(#register_members)*
            }
        }

        impl #impl_generics #cf_tok::OutputType for #ident #ty_generics #where_clause {}
    }
}

// ---------------------------------------------------------------------------
// Scalar
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
pub(super) fn scalar(input: TokenStream) -> TokenStream {
    let item: ItemStruct = match syn::parse2(input) {
        Ok(s) => s,
        Err(e) => return e.to_compile_error(),
    };
    let mut errors = Errors::default();

    let is_newtype = matches!(&item.fields, Fields::Unnamed(u) if u.unnamed.len() == 1);
    if !is_newtype {
        errors.spanned(
            &item.ident,
            "`Scalar` requires a newtype tuple struct like `struct DateTime(pub i64);`",
        );
        return errors.to_compile_errors();
    }

    let (default_name, _) = ident_name_span(&item.ident);
    let mut gql_name = default_name;
    let mut serialize: Option<Expr> = None;
    let mut parse: Option<Expr> = None;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                gql_name = s.value();
                Ok(())
            } else if meta.path.is_ident("serialize") {
                serialize = Some(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("parse") {
                parse = Some(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("crate") {
                cf.set(parse_crate_type(&meta)?);
                Ok(())
            } else if meta.path.is_ident("server_crate") {
                server_override = Some(parse_crate_type(&meta)?);
                Ok(())
            } else if directives.try_parse_meta(&meta, &cf)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `Scalar`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let container_desc = extract_doc_comment(&item.attrs);

    if serialize.is_some() != parse.is_some() {
        errors.spanned(
            &item.ident,
            "`Scalar` requires both `serialize = ...` and `parse = ...` when either is given",
        );
    }

    if !errors.is_empty() {
        return errors.to_compile_errors();
    }

    let ident = &item.ident;
    let cf_tok = cf.tokens();
    let server_tok = cf.server_tokens(server_override.as_ref());

    let register_coercer = if let (Some(ser), Some(par)) = (&serialize, &parse) {
        quote! {
            __registry.add_registration(|__builder: #server_tok::ServerBuilder| {
                __builder.scalar_fn(#gql_name, #ser, #par)
            });
        }
    } else {
        quote! {
            __registry.add_registration(|__builder: #server_tok::ServerBuilder| {
                __builder.scalar_fn(
                    #gql_name,
                    |__v: &#server_tok::Value| ::core::result::Result::<_, #server_tok::Error>::Ok(__v.clone()),
                    |__v: &#server_tok::Value| ::core::result::Result::<_, #server_tok::Error>::Ok(__v.clone()),
                )
            });
        }
    };

    let container_desc_call = opt_desc_call(container_desc.as_deref());
    let container_dir_calls = directives.exprs.iter().map(|d| quote!(.directive(#d)));

    quote! {
        impl #server_tok::FromValue for #ident {
            fn from_value(__value: &#server_tok::Value) -> #server_tok::Result<Self> {
                #server_tok::FromValue::from_value(__value).map(Self)
            }
        }

        impl #server_tok::IntoValue for #ident {
            fn into_value(self) -> #server_tok::Value {
                #server_tok::IntoValue::into_value(self.0)
            }
        }

        impl #cf_tok::GraphQLType for #ident {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf_tok::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                __registry.register_scalar(
                    #cf_tok::ScalarMeta::new(#gql_name)
                        #container_desc_call
                        #(#container_dir_calls)*
                );
                #register_coercer
            }
        }

        impl #cf_tok::InputType for #ident {}
        impl #cf_tok::OutputType for #ident {}
    }
}
