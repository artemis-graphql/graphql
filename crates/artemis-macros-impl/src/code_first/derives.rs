//! Code-first derives: `SimpleObject`, `InputObject`, `Enum`, `Union`,
//! `Interface`, and `Scalar`.

use proc_macro2::{Delimiter, Spacing, Span, TokenStream};
use quote::{ToTokens, quote};
use syn::{Expr, Fields, ItemEnum, ItemStruct, LitStr, Type};

use crate::diag::Errors;
use crate::emit::{self, CratePath, lazy};
use crate::names::{RenameRule, strip_raw_owned};

use super::{
    CfCrate, Directives, emit_default_expr_to_ast, emit_opt_desc, extract_doc_comment, ident_name,
    parse_crate_type, parse_rename_rule, push_syn_err,
};

fn emit_cf_type_fn(
    cf: &CfCrate,
    fn_name: &str,
    ty: &Type,
    arg: Option<&str>,
    semi: bool,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    cf.emit(out, cs);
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

fn emit_implements_calls(implements: &[LitStr], out: &mut TokenStream) {
    let cs = Span::call_site();
    for i in implements {
        emit::punct(out, '.', Spacing::Alone, cs);
        emit::ident(out, "implements", cs);
        emit::group(out, Delimiter::Parenthesis, cs, |a| i.to_tokens(a));
    }
}

// ---------------------------------------------------------------------------
// SimpleObject
// ---------------------------------------------------------------------------

struct SimpleField<'a> {
    ident: &'a syn::Ident,
    ty: &'a Type,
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

    let mut name_override: Option<String> = None;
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
                name_override = Some(s.value());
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
            } else if directives.try_parse_meta(&meta)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `SimpleObject`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let gql_name = name_override.unwrap_or_else(|| ident_name(&item.ident));
    let container_desc = extract_doc_comment(&item.attrs);

    let mut fields = Vec::with_capacity(named.named.len());
    for f in &named.named {
        let Some(f_ident) = f.ident.as_ref() else {
            continue;
        };
        let mut f_name_override: Option<String> = None;
        let mut skip = false;
        let mut internal = false;
        let mut f_dirs = Directives::default();
        let mut has_explicit_deprecation = false;

        for attr in f.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
            if let Err(e) = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("name") {
                    let s: LitStr = meta.value()?.parse()?;
                    f_name_override = Some(s.value());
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
                    if f_dirs.try_parse_meta(&meta)? {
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
            f_dirs.add_rust_deprecated(&f.attrs);
        }
        let f_gql_name = f_name_override
            .unwrap_or_else(|| rename_fields.apply_owned(strip_raw_owned(f_ident.to_string())));

        fields.push(SimpleField {
            ident: f_ident,
            ty: &f.ty,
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
    let server = cf.server(server_override.as_ref());

    // IntoValue: include all non-skip fields (visible + internal).
    let serialized_fields: Vec<&SimpleField<'_>> = fields.iter().filter(|f| !f.skip).collect();
    let all_unique = serialized_fields.iter().enumerate().all(|(i, f)| {
        !serialized_fields[..i]
            .iter()
            .any(|prev| prev.gql_name == f.gql_name)
    });
    let into_value_body = lazy(|out| {
        let cs = Span::call_site();
        if serialized_fields.is_empty() {
            server.emit(out, cs);
            emit::colon2(out, cs);
            emit::ident(out, "Value", cs);
            emit::colon2(out, cs);
            emit::ident(out, "empty_object", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |_| {});
        } else if all_unique {
            server.emit(out, cs);
            emit::colon2(out, cs);
            emit::ident(out, "Value", cs);
            emit::colon2(out, cs);
            emit::ident(out, "object_unique", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                emit::group(a, Delimiter::Bracket, cs, |arr| {
                    for (i, f) in serialized_fields.iter().enumerate() {
                        if i > 0 {
                            emit::punct(arr, ',', Spacing::Alone, cs);
                        }
                        emit::group(arr, Delimiter::Parenthesis, cs, |pair| {
                            emit::str_lit(pair, &f.gql_name, cs);
                            emit::punct(pair, ',', Spacing::Alone, cs);
                            server.emit(pair, cs);
                            emit::colon2(pair, cs);
                            emit::ident(pair, "IntoValue", cs);
                            emit::colon2(pair, cs);
                            emit::ident(pair, "into_value", cs);
                            emit::group(pair, Delimiter::Parenthesis, cs, |v| {
                                emit::ident(v, "self", cs);
                                emit::punct(v, '.', Spacing::Alone, cs);
                                f.ident.to_tokens(v);
                            });
                        });
                    }
                });
            });
        } else {
            let cap = serialized_fields.len();
            quote! {
                let mut __map = #server::OrderedMap::with_capacity(#cap);
            }
            .to_tokens(out);
            for f in &serialized_fields {
                emit::ident(out, "__map", cs);
                emit::punct(out, '.', Spacing::Alone, cs);
                emit::ident(out, "insert", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    emit::path(a, &["std", "string", "String", "from"], cs);
                    emit::group(a, Delimiter::Parenthesis, cs, |s| {
                        emit::str_lit(s, &f.gql_name, cs);
                    });
                    emit::punct(a, ',', Spacing::Alone, cs);
                    server.emit(a, cs);
                    emit::colon2(a, cs);
                    emit::ident(a, "IntoValue", cs);
                    emit::colon2(a, cs);
                    emit::ident(a, "into_value", cs);
                    emit::group(a, Delimiter::Parenthesis, cs, |v| {
                        emit::ident(v, "self", cs);
                        emit::punct(v, '.', Spacing::Alone, cs);
                        f.ident.to_tokens(v);
                    });
                });
                emit::punct(out, ';', Spacing::Alone, cs);
            }
            server.emit(out, cs);
            emit::colon2(out, cs);
            emit::ident(out, "Value", cs);
            emit::colon2(out, cs);
            emit::ident(out, "Object", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                emit::ident(a, "__map", cs);
            });
        }
    });

    // FromValue: generate when there are no `skip` fields so `#[object(complex)]`
    // `&self` and `#[parent]` work out of the box without requiring `Default`.
    let has_skip = fields.iter().any(|f| f.skip);
    let from_value_impl = if has_skip {
        TokenStream::new()
    } else {
        let read_fields = lazy(|out| {
            let cs = Span::call_site();
            for f in &fields {
                f.ident.to_tokens(out);
                emit::punct(out, ':', Spacing::Alone, cs);
                server.emit(out, cs);
                emit::colon2(out, cs);
                emit::ident(out, "input_field", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    emit::ident(a, "__object", cs);
                    emit::punct(a, ',', Spacing::Alone, cs);
                    emit::str_lit(a, &gql_name, cs);
                    emit::punct(a, ',', Spacing::Alone, cs);
                    emit::str_lit(a, &f.gql_name, cs);
                });
                emit::punct(out, '?', Spacing::Alone, cs);
                emit::punct(out, ',', Spacing::Alone, cs);
            }
        });
        quote! {
            #[automatically_derived]
            #[allow(deprecated)]
            impl #impl_generics #server::FromValue for #ident #ty_generics #where_clause {
                fn from_value(__value: &#server::Value) -> #server::Result<Self> {
                    let __object = #server::input_object(__value, #gql_name)?;
                    ::core::result::Result::Ok(Self {
                        #read_fields
                    })
                }
            }

            #[automatically_derived]
            impl #impl_generics #server::FromValue for ::std::boxed::Box<#ident #ty_generics> #where_clause {
                #[inline]
                fn from_value(__value: &#server::Value) -> #server::Result<Self> {
                    <#ident #ty_generics as #server::FromValue>::from_value(__value)
                        .map(::std::boxed::Box::new)
                }
            }
        }
    };

    // GraphQLType: register visible fields only (not `skip` or `internal`).
    let register_field_types = lazy(|out| {
        for f in fields.iter().filter(|f| !f.skip && !f.internal) {
            emit_cf_type_fn(&cf, "register_output", f.ty, Some("__registry"), true, out);
        }
    });

    let field_meta_exprs = lazy(|out| {
        let cs = Span::call_site();
        for f in fields.iter().filter(|f| !f.skip && !f.internal) {
            emit::punct(out, '.', Spacing::Alone, cs);
            emit::ident(out, "field", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                cf.emit(a, cs);
                emit::colon2(a, cs);
                emit::ident(a, "FieldMeta", cs);
                emit::colon2(a, cs);
                emit::ident(a, "new", cs);
                emit::group(a, Delimiter::Parenthesis, cs, |n| {
                    emit::str_lit(n, &f.gql_name, cs);
                    emit::punct(n, ',', Spacing::Alone, cs);
                    emit_cf_type_fn(&cf, "output_type_ref", f.ty, None, false, n);
                });
                emit_opt_desc(f.desc.as_deref(), a);
                f.directives.emit_calls(&cf, a);
            });
        }
    });

    let container_desc_call = lazy(|out| emit_opt_desc(container_desc.as_deref(), out));
    let container_dir_calls = lazy(|out| directives.emit_calls(&cf, out));
    let implements_calls = lazy(|out| emit_implements_calls(&implements, out));

    let complex_call = lazy(|out| {
        if complex {
            let cs = Span::call_site();
            emit::punct(out, '<', Spacing::Alone, cs);
            emit::ident(out, "Self", cs);
            emit::ident(out, "as", cs);
            cf.emit(out, cs);
            emit::colon2(out, cs);
            emit::ident(out, "ComplexObject", cs);
            emit::punct(out, '>', Spacing::Alone, cs);
            emit::colon2(out, cs);
            emit::ident(out, "register_complex", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                emit::ident(a, "__registry", cs);
            });
            emit::punct(out, ';', Spacing::Alone, cs);
        }
    });

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impl_generics #server::IntoValue for #ident #ty_generics #where_clause {
            fn into_value(self) -> #server::Value {
                #into_value_body
            }
        }

        #[automatically_derived]
        impl #impl_generics #server::IntoValue for ::std::boxed::Box<#ident #ty_generics> #where_clause {
            #[inline]
            fn into_value(self) -> #server::Value {
                (*self).into_value()
            }
        }

        #from_value_impl

        impl #impl_generics #cf::GraphQLType for #ident #ty_generics #where_clause {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                #register_field_types
                __registry.register_object(
                    #cf::ObjectMeta::new(#gql_name)
                        #container_desc_call
                        #implements_calls
                        #container_dir_calls
                        #field_meta_exprs
                );
                #complex_call
            }
        }

        impl #impl_generics #cf::OutputType for #ident #ty_generics #where_clause {}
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

struct InputField<'a> {
    ident: &'a syn::Ident,
    ty: &'a Type,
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

    let mut name_override: Option<String> = None;
    let mut rename_fields = RenameRule::CamelCase;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                name_override = Some(s.value());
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
            } else if directives.try_parse_meta(&meta)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `InputObject`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let gql_name = name_override.unwrap_or_else(|| ident_name(&item.ident));
    let container_desc = extract_doc_comment(&item.attrs);

    let mut fields = Vec::with_capacity(named.named.len());
    for f in &named.named {
        let Some(f_ident) = f.ident.as_ref() else {
            continue;
        };
        let mut f_name_override: Option<String> = None;
        let mut default = DefaultMode::None;
        let mut default_sdl = None;
        let mut f_dirs = Directives::default();
        let mut has_explicit_deprecation = false;

        for attr in f.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
            if let Err(e) = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("name") {
                    let s: LitStr = meta.value()?.parse()?;
                    f_name_override = Some(s.value());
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
                    if f_dirs.try_parse_meta(&meta)? {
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
            f_dirs.add_rust_deprecated(&f.attrs);
        }
        let f_gql_name = f_name_override
            .unwrap_or_else(|| rename_fields.apply_owned(strip_raw_owned(f_ident.to_string())));

        fields.push(InputField {
            ident: f_ident,
            ty: &f.ty,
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
    let server = cf.server(server_override.as_ref());

    let read_fields = lazy(|out| {
        let cs = Span::call_site();
        for f in &fields {
            f.ident.to_tokens(out);
            emit::punct(out, ':', Spacing::Alone, cs);
            server.emit(out, cs);
            emit::colon2(out, cs);
            match &f.default {
                DefaultMode::None => {
                    emit::ident(out, "input_field", cs);
                    emit::group(out, Delimiter::Parenthesis, cs, |a| {
                        emit::ident(a, "__object", cs);
                        emit::punct(a, ',', Spacing::Alone, cs);
                        emit::str_lit(a, &gql_name, cs);
                        emit::punct(a, ',', Spacing::Alone, cs);
                        emit::str_lit(a, &f.gql_name, cs);
                    });
                }
                DefaultMode::TraitDefault => {
                    emit::ident(out, "input_field_or_else", cs);
                    emit::group(out, Delimiter::Parenthesis, cs, |a| {
                        emit::ident(a, "__object", cs);
                        emit::punct(a, ',', Spacing::Alone, cs);
                        emit::str_lit(a, &gql_name, cs);
                        emit::punct(a, ',', Spacing::Alone, cs);
                        emit::str_lit(a, &f.gql_name, cs);
                        emit::punct(a, ',', Spacing::Alone, cs);
                        emit::path(a, &["core", "default", "Default", "default"], cs);
                    });
                }
                DefaultMode::Expr(expr) => {
                    emit::ident(out, "input_field_or_else", cs);
                    emit::group(out, Delimiter::Parenthesis, cs, |a| {
                        emit::ident(a, "__object", cs);
                        emit::punct(a, ',', Spacing::Alone, cs);
                        emit::str_lit(a, &gql_name, cs);
                        emit::punct(a, ',', Spacing::Alone, cs);
                        emit::str_lit(a, &f.gql_name, cs);
                        emit::punct(a, ',', Spacing::Alone, cs);
                        emit::punct(a, '|', Spacing::Joint, cs);
                        emit::punct(a, '|', Spacing::Alone, cs);
                        expr.to_tokens(a);
                    });
                }
            }
            emit::punct(out, '?', Spacing::Alone, cs);
            emit::punct(out, ',', Spacing::Alone, cs);
        }
    });

    let register_field_types = lazy(|out| {
        for f in &fields {
            emit_cf_type_fn(&cf, "register_input", f.ty, Some("__registry"), true, out);
        }
    });

    let field_meta_exprs = lazy(|out| {
        let cs = Span::call_site();
        for f in &fields {
            emit::punct(out, '.', Spacing::Alone, cs);
            emit::ident(out, "field", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                cf.emit(a, cs);
                emit::colon2(a, cs);
                emit::ident(a, "InputValueMeta", cs);
                emit::colon2(a, cs);
                emit::ident(a, "new", cs);
                emit::group(a, Delimiter::Parenthesis, cs, |n| {
                    emit::str_lit(n, &f.gql_name, cs);
                    emit::punct(n, ',', Spacing::Alone, cs);
                    emit_cf_type_fn(&cf, "input_type_ref", f.ty, None, false, n);
                });
                emit_opt_desc(f.desc.as_deref(), a);
                if let Some(sdl) = &f.default_sdl {
                    emit::punct(a, '.', Spacing::Alone, cs);
                    emit::ident(a, "default_value", cs);
                    emit::group(a, Delimiter::Parenthesis, cs, |d| {
                        cf.emit(d, cs);
                        emit::colon2(d, cs);
                        emit::ident(d, "parse_const_value", cs);
                        emit::group(d, Delimiter::Parenthesis, cs, |s| sdl.to_tokens(s));
                    });
                } else if let DefaultMode::Expr(expr) = &f.default {
                    emit::punct(a, '.', Spacing::Alone, cs);
                    emit::ident(a, "default_value", cs);
                    emit::group(a, Delimiter::Parenthesis, cs, |d| {
                        emit_default_expr_to_ast(expr, &cf, server, d);
                    });
                }
                f.directives.emit_calls(&cf, a);
            });
        }
    });

    let container_desc_call = lazy(|out| emit_opt_desc(container_desc.as_deref(), out));
    let container_dir_calls = lazy(|out| directives.emit_calls(&cf, out));

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impl_generics #server::FromValue for #ident #ty_generics #where_clause {
            fn from_value(__value: &#server::Value) -> #server::Result<Self> {
                let __object = #server::input_object(__value, #gql_name)?;
                ::core::result::Result::Ok(Self {
                    #read_fields
                })
            }
        }

        #[automatically_derived]
        impl #impl_generics #server::FromValue for ::std::boxed::Box<#ident #ty_generics> #where_clause {
            #[inline]
            fn from_value(__value: &#server::Value) -> #server::Result<Self> {
                <#ident #ty_generics as #server::FromValue>::from_value(__value)
                    .map(::std::boxed::Box::new)
            }
        }

        impl #impl_generics #cf::GraphQLType for #ident #ty_generics #where_clause {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                #register_field_types
                __registry.register_input_object(
                    #cf::InputObjectMeta::new(#gql_name)
                        #container_desc_call
                        #container_dir_calls
                        #field_meta_exprs
                );
            }
        }

        impl #impl_generics #cf::InputType for #ident #ty_generics #where_clause {}
    }
}

// ---------------------------------------------------------------------------
// Enum
// ---------------------------------------------------------------------------

struct EnumVariant<'a> {
    ident: &'a syn::Ident,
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

    let mut name_override: Option<String> = None;
    let mut rename_items = RenameRule::ScreamingSnakeCase;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                name_override = Some(s.value());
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
            } else if directives.try_parse_meta(&meta)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `Enum`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let gql_name = name_override.unwrap_or_else(|| ident_name(&item.ident));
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
        let mut v_name_override: Option<String> = None;
        let mut v_dirs = Directives::default();
        let mut has_explicit_deprecation = false;

        for attr in v.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
            if let Err(e) = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("name") {
                    let s: LitStr = meta.value()?.parse()?;
                    v_name_override = Some(s.value());
                    Ok(())
                } else {
                    if meta.path.is_ident("deprecation") {
                        has_explicit_deprecation = true;
                    }
                    if v_dirs.try_parse_meta(&meta)? {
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
            v_dirs.add_rust_deprecated(&v.attrs);
        }
        let v_gql_name = v_name_override
            .unwrap_or_else(|| rename_items.apply_owned(strip_raw_owned(v.ident.to_string())));

        variants.push(EnumVariant {
            ident: &v.ident,
            gql_name: v_gql_name,
            desc: extract_doc_comment(&v.attrs),
            directives: v_dirs,
        });
    }

    if !errors.is_empty() {
        return errors.to_compile_errors();
    }

    let ident = &item.ident;
    let server = cf.server(server_override.as_ref());

    let from_arms = lazy(|out| {
        let cs = Span::call_site();
        for v in &variants {
            emit::str_lit(out, &v.gql_name, cs);
            emit::punct(out, '=', Spacing::Joint, cs);
            emit::punct(out, '>', Spacing::Alone, cs);
            emit::path(out, &["core", "result", "Result", "Ok"], cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                emit::ident(a, "Self", cs);
                emit::colon2(a, cs);
                v.ident.to_tokens(a);
            });
            emit::punct(out, ',', Spacing::Alone, cs);
        }
    });
    let into_arms = lazy(|out| {
        let cs = Span::call_site();
        for v in &variants {
            emit::ident(out, "Self", cs);
            emit::colon2(out, cs);
            v.ident.to_tokens(out);
            emit::punct(out, '=', Spacing::Joint, cs);
            emit::punct(out, '>', Spacing::Alone, cs);
            emit::str_lit(out, &v.gql_name, cs);
            emit::punct(out, ',', Spacing::Alone, cs);
        }
    });
    let value_meta_exprs = lazy(|out| {
        let cs = Span::call_site();
        for v in &variants {
            emit::punct(out, '.', Spacing::Alone, cs);
            emit::ident(out, "value", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                cf.emit(a, cs);
                emit::colon2(a, cs);
                emit::ident(a, "EnumValueMeta", cs);
                emit::colon2(a, cs);
                emit::ident(a, "new", cs);
                emit::group(a, Delimiter::Parenthesis, cs, |n| {
                    emit::str_lit(n, &v.gql_name, cs);
                });
                emit_opt_desc(v.desc.as_deref(), a);
                v.directives.emit_calls(&cf, a);
            });
        }
    });

    let container_desc_call = lazy(|out| emit_opt_desc(container_desc.as_deref(), out));
    let container_dir_calls = lazy(|out| directives.emit_calls(&cf, out));

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #server::FromValue for #ident {
            fn from_value(__value: &#server::Value) -> #server::Result<Self> {
                match #server::enum_value(__value, #gql_name)? {
                    #from_arms
                    __other => ::core::result::Result::Err(
                        #server::unknown_enum_value(#gql_name, __other),
                    ),
                }
            }
        }

        #[automatically_derived]
        #[allow(deprecated)]
        impl #server::IntoValue for #ident {
            #[inline]
            fn into_value(self) -> #server::Value {
                #server::Value::Enum(::std::string::String::from(match self {
                    #into_arms
                }))
            }
        }

        impl #cf::GraphQLType for #ident {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                __registry.register_enum(
                    #cf::EnumMeta::new(#gql_name)
                        #container_desc_call
                        #container_dir_calls
                        #value_meta_exprs
                );
            }
        }

        impl #cf::InputType for #ident {}
        impl #cf::OutputType for #ident {}
    }
}

// ---------------------------------------------------------------------------
// Union
// ---------------------------------------------------------------------------

struct MemberVariant<'a> {
    ident: &'a syn::Ident,
    inner_ty: &'a Type,
}

fn parse_member_variants<'a>(
    item: &'a ItemEnum,
    derive_name: &str,
    errors: &mut Errors,
) -> Vec<MemberVariant<'a>> {
    let mut members = Vec::with_capacity(item.variants.len());
    for v in &item.variants {
        match &v.fields {
            Fields::Unnamed(u) if u.unnamed.len() == 1 => {
                members.push(MemberVariant {
                    ident: &v.ident,
                    inner_ty: &u.unnamed[0].ty,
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

fn emit_member_into_arms(
    members: &[MemberVariant<'_>],
    cf: &CfCrate,
    server: CratePath<'_>,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    for m in members {
        emit::ident(out, "Self", cs);
        emit::colon2(out, cs);
        m.ident.to_tokens(out);
        emit::group(out, Delimiter::Parenthesis, cs, |p| {
            emit::ident(p, "__inner", cs);
        });
        emit::punct(out, '=', Spacing::Joint, cs);
        emit::punct(out, '>', Spacing::Alone, cs);
        emit::group(out, Delimiter::Parenthesis, cs, |tup| {
            server.emit(tup, cs);
            emit::colon2(tup, cs);
            emit::ident(tup, "IntoValue", cs);
            emit::colon2(tup, cs);
            emit::ident(tup, "into_value", cs);
            emit::group(tup, Delimiter::Parenthesis, cs, |a| {
                emit::ident(a, "__inner", cs);
            });
            emit::punct(tup, ',', Spacing::Alone, cs);
            emit::punct(tup, '<', Spacing::Alone, cs);
            m.inner_ty.to_tokens(tup);
            emit::ident(tup, "as", cs);
            cf.emit(tup, cs);
            emit::colon2(tup, cs);
            emit::ident(tup, "GraphQLType", cs);
            emit::punct(tup, '>', Spacing::Alone, cs);
            emit::colon2(tup, cs);
            emit::ident(tup, "type_name", cs);
            emit::group(tup, Delimiter::Parenthesis, cs, |_| {});
        });
        emit::punct(out, ',', Spacing::Alone, cs);
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn union(input: TokenStream) -> TokenStream {
    let item: ItemEnum = match syn::parse2(input) {
        Ok(e) => e,
        Err(e) => return e.to_compile_error(),
    };
    let mut errors = Errors::default();

    let mut name_override: Option<String> = None;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                name_override = Some(s.value());
                Ok(())
            } else if meta.path.is_ident("crate") {
                cf.set(parse_crate_type(&meta)?);
                Ok(())
            } else if meta.path.is_ident("server_crate") {
                server_override = Some(parse_crate_type(&meta)?);
                Ok(())
            } else if directives.try_parse_meta(&meta)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `Union`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let gql_name = name_override.unwrap_or_else(|| ident_name(&item.ident));
    let container_desc = extract_doc_comment(&item.attrs);
    let members = parse_member_variants(&item, "Union", &mut errors);

    if !errors.is_empty() {
        return errors.to_compile_errors();
    }

    let ident = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let server = cf.server(server_override.as_ref());

    let into_value_body = if members.is_empty() {
        quote!(match self {})
    } else {
        let into_arms = lazy(|out| emit_member_into_arms(&members, &cf, server, out));
        quote! {
            let (mut __val, __typename) = match self {
                #into_arms
            };
            if let #server::Value::Object(ref mut __map) = __val {
                __map.insert(
                    ::std::string::String::from("__typename"),
                    #server::Value::String(__typename.into_owned()),
                );
            }
            __val
        }
    };

    let register_members = lazy(|out| {
        for m in &members {
            emit_cf_type_fn(
                &cf,
                "register_output",
                m.inner_ty,
                Some("__registry"),
                true,
                out,
            );
        }
    });

    let member_calls = lazy(|out| {
        let cs = Span::call_site();
        for m in &members {
            emit::punct(out, '.', Spacing::Alone, cs);
            emit::ident(out, "member", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                emit::punct(a, '<', Spacing::Alone, cs);
                m.inner_ty.to_tokens(a);
                emit::ident(a, "as", cs);
                cf.emit(a, cs);
                emit::colon2(a, cs);
                emit::ident(a, "GraphQLType", cs);
                emit::punct(a, '>', Spacing::Alone, cs);
                emit::colon2(a, cs);
                emit::ident(a, "type_name", cs);
                emit::group(a, Delimiter::Parenthesis, cs, |_| {});
            });
        }
    });

    let container_desc_call = lazy(|out| emit_opt_desc(container_desc.as_deref(), out));
    let container_dir_calls = lazy(|out| directives.emit_calls(&cf, out));

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impl_generics #server::IntoValue for #ident #ty_generics #where_clause {
            fn into_value(self) -> #server::Value {
                #into_value_body
            }
        }

        impl #impl_generics #cf::GraphQLType for #ident #ty_generics #where_clause {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                #register_members
                __registry.register_union(
                    #cf::UnionMeta::new(#gql_name)
                        #container_desc_call
                        #container_dir_calls
                        #member_calls
                );
            }
        }

        impl #impl_generics #cf::OutputType for #ident #ty_generics #where_clause {}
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

    let mut name_override: Option<String> = None;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();
    let mut implements: Vec<LitStr> = Vec::new();
    let mut iface_fields: Vec<InterfaceField> = Vec::new();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                name_override = Some(s.value());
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
                            } else if a_dirs.try_parse_meta(&am)? {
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
                    } else if f_dirs.try_parse_meta(&nested)? {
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
            } else if directives.try_parse_meta(&meta)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `Interface`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let gql_name = name_override.unwrap_or_else(|| ident_name(&item.ident));
    let container_desc = extract_doc_comment(&item.attrs);
    let members = parse_member_variants(&item, "Interface", &mut errors);

    if !errors.is_empty() {
        return errors.to_compile_errors();
    }

    let ident = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let server = cf.server(server_override.as_ref());

    let into_value_body = if members.is_empty() {
        quote!(match self {})
    } else {
        let into_arms = lazy(|out| emit_member_into_arms(&members, &cf, server, out));
        quote! {
            let (mut __val, __typename) = match self {
                #into_arms
            };
            if let #server::Value::Object(ref mut __map) = __val {
                __map.insert(
                    ::std::string::String::from("__typename"),
                    #server::Value::String(__typename.into_owned()),
                );
            }
            __val
        }
    };

    let register_members = lazy(|out| {
        let cs = Span::call_site();
        for m in &members {
            emit_cf_type_fn(
                &cf,
                "register_output",
                m.inner_ty,
                Some("__registry"),
                true,
                out,
            );
            emit::ident(out, "__registry", cs);
            emit::punct(out, '.', Spacing::Alone, cs);
            emit::ident(out, "add_interface_impl", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                emit::punct(a, '<', Spacing::Alone, cs);
                m.inner_ty.to_tokens(a);
                emit::ident(a, "as", cs);
                cf.emit(a, cs);
                emit::colon2(a, cs);
                emit::ident(a, "GraphQLType", cs);
                emit::punct(a, '>', Spacing::Alone, cs);
                emit::colon2(a, cs);
                emit::ident(a, "type_name", cs);
                emit::group(a, Delimiter::Parenthesis, cs, |_| {});
                emit::punct(a, ',', Spacing::Alone, cs);
                emit::str_lit(a, &gql_name, cs);
            });
            emit::punct(out, ';', Spacing::Alone, cs);
        }
    });

    let register_field_types = lazy(|out| {
        for f in &iface_fields {
            emit_cf_type_fn(&cf, "register_output", &f.ty, Some("__registry"), true, out);
            for a in &f.args {
                emit_cf_type_fn(&cf, "register_input", &a.ty, Some("__registry"), true, out);
            }
        }
    });

    let field_meta_exprs = lazy(|out| {
        let cs = Span::call_site();
        for f in &iface_fields {
            emit::punct(out, '.', Spacing::Alone, cs);
            emit::ident(out, "field", cs);
            emit::group(out, Delimiter::Parenthesis, cs, |a| {
                cf.emit(a, cs);
                emit::colon2(a, cs);
                emit::ident(a, "FieldMeta", cs);
                emit::colon2(a, cs);
                emit::ident(a, "new", cs);
                emit::group(a, Delimiter::Parenthesis, cs, |n| {
                    emit::str_lit(n, &f.name, cs);
                    emit::punct(n, ',', Spacing::Alone, cs);
                    emit_cf_type_fn(&cf, "output_type_ref", &f.ty, None, false, n);
                });
                emit_opt_desc(f.desc.as_deref(), a);
                for arg in &f.args {
                    emit::punct(a, '.', Spacing::Alone, cs);
                    emit::ident(a, "arg", cs);
                    emit::group(a, Delimiter::Parenthesis, cs, |aa| {
                        cf.emit(aa, cs);
                        emit::colon2(aa, cs);
                        emit::ident(aa, "InputValueMeta", cs);
                        emit::colon2(aa, cs);
                        emit::ident(aa, "new", cs);
                        emit::group(aa, Delimiter::Parenthesis, cs, |an| {
                            emit::str_lit(an, &arg.name, cs);
                            emit::punct(an, ',', Spacing::Alone, cs);
                            emit_cf_type_fn(&cf, "input_type_ref", &arg.ty, None, false, an);
                        });
                        emit_opt_desc(arg.desc.as_deref(), aa);
                        if let Some(sdl) = &arg.default_sdl {
                            emit::punct(aa, '.', Spacing::Alone, cs);
                            emit::ident(aa, "default_value", cs);
                            emit::group(aa, Delimiter::Parenthesis, cs, |d| {
                                cf.emit(d, cs);
                                emit::colon2(d, cs);
                                emit::ident(d, "parse_const_value", cs);
                                emit::group(d, Delimiter::Parenthesis, cs, |s| sdl.to_tokens(s));
                            });
                        } else if let Some(expr) = &arg.default {
                            emit::punct(aa, '.', Spacing::Alone, cs);
                            emit::ident(aa, "default_value", cs);
                            emit::group(aa, Delimiter::Parenthesis, cs, |d| {
                                emit_default_expr_to_ast(expr, &cf, server, d);
                            });
                        }
                        arg.directives.emit_calls(&cf, aa);
                    });
                }
                f.directives.emit_calls(&cf, a);
            });
        }
    });

    let container_desc_call = lazy(|out| emit_opt_desc(container_desc.as_deref(), out));
    let container_dir_calls = lazy(|out| directives.emit_calls(&cf, out));
    let implements_calls = lazy(|out| emit_implements_calls(&implements, out));

    quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impl_generics #server::IntoValue for #ident #ty_generics #where_clause {
            fn into_value(self) -> #server::Value {
                #into_value_body
            }
        }

        impl #impl_generics #cf::GraphQLType for #ident #ty_generics #where_clause {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                #register_field_types
                __registry.register_interface(
                    #cf::InterfaceMeta::new(#gql_name)
                        #container_desc_call
                        #implements_calls
                        #container_dir_calls
                        #field_meta_exprs
                );
                #register_members
            }
        }

        impl #impl_generics #cf::OutputType for #ident #ty_generics #where_clause {}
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

    let mut name_override: Option<String> = None;
    let mut serialize: Option<Expr> = None;
    let mut parse: Option<Expr> = None;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();

    for attr in item.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                name_override = Some(s.value());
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
            } else if directives.try_parse_meta(&meta)? {
                Ok(())
            } else {
                Err(meta.error("unknown attribute on `Scalar`"))
            }
        }) {
            push_syn_err(&mut errors, e);
        }
    }

    let gql_name = name_override.unwrap_or_else(|| ident_name(&item.ident));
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
    let server = cf.server(server_override.as_ref());

    let register_coercer = if let (Some(ser), Some(par)) = (&serialize, &parse) {
        quote! {
            __registry.add_registration(|__builder: #server::ServerBuilder| {
                __builder.scalar_fn(#gql_name, #ser, #par)
            });
        }
    } else {
        quote! {
            __registry.add_registration(|__builder: #server::ServerBuilder| {
                __builder.scalar_fn(
                    #gql_name,
                    |__v: &#server::Value| ::core::result::Result::<_, #server::Error>::Ok(__v.clone()),
                    |__v: &#server::Value| ::core::result::Result::<_, #server::Error>::Ok(__v.clone()),
                )
            });
        }
    };

    let container_desc_call = lazy(|out| emit_opt_desc(container_desc.as_deref(), out));
    let container_dir_calls = lazy(|out| directives.emit_calls(&cf, out));

    quote! {
        impl #server::FromValue for #ident {
            #[inline]
            fn from_value(__value: &#server::Value) -> #server::Result<Self> {
                #server::FromValue::from_value(__value).map(Self)
            }
        }

        impl #server::IntoValue for #ident {
            #[inline]
            fn into_value(self) -> #server::Value {
                #server::IntoValue::into_value(self.0)
            }
        }

        impl #cf::GraphQLType for #ident {
            fn type_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#gql_name)
            }

            fn register(__registry: &mut #cf::TypeRegistry) {
                if !__registry.begin_type(#gql_name) {
                    return;
                }
                __registry.register_scalar(
                    #cf::ScalarMeta::new(#gql_name)
                        #container_desc_call
                        #container_dir_calls
                );
                #register_coercer
            }
        }

        impl #cf::InputType for #ident {}
        impl #cf::OutputType for #ident {}
    }
}
