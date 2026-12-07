//! `#[object]` on inherent `impl` blocks:
//!
//! - `#[object]` — standalone object type (`Query`, `Mutation`, or any object),
//!   implementing `GraphQLType` and `ObjectType`.
//! - `#[object(complex)]` — computed fields and/or federation entity resolvers
//!   for a `#[derive(SimpleObject)]` type, implementing `ComplexObject`.
//!   `&self` deserializes the parent object via `FromValue`.
//! - `#[object(extends)]` — `extend type Name { ... }` for hybrid subgraphs,
//!   implementing `ObjectExtension`.
//! - `#[object(subscription)]` — `Subscription` root object type, implementing
//!   `GraphQLType` and `SubscriptionType`.

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use syn::{Expr, FnArg, ImplItem, ImplItemFn, ItemImpl, LitStr, Type};

use crate::args::Args;
use crate::diag::Errors;
use crate::emit::{Callee, CratePath, lazy};
use crate::func::{self, Func, Gen, Output, Role, Site};
use crate::names::{RenameRule, strip_raw};
use crate::types::{last_path_segment, unwrap_first_arg, unwrap_named};

use super::{
    CfCrate, Directives, default_expr_to_ast, extract_doc_comment, opt_desc_call, parse_crate_type,
    parse_rename_rule, push_syn_err,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObjectMode {
    Object,
    Complex,
    Extends,
    Subscription,
}

#[derive(Default)]
struct ParamMeta {
    desc: Option<String>,
    default: Option<Expr>,
    default_sdl: Option<LitStr>,
    directives: Directives,
}

enum EntityMode {
    Single,
    Batch,
    Loader {
        loader: Box<Type>,
        name: Option<LitStr>,
    },
}

struct FieldEntry {
    gql_name: String,
    desc: Option<String>,
    directives: Directives,
    site: Site,
    func: Func,
    param_metas: Vec<ParamMeta>,
    ty_override: Option<Type>,
}

struct EntityEntry {
    mode: EntityMode,
    func: Func,
}

#[allow(clippy::too_many_lines)]
pub(super) fn expand(attr: TokenStream, input: TokenStream) -> TokenStream {
    let mut item: ItemImpl = match syn::parse2(input) {
        Ok(i) => i,
        Err(e) => return e.to_compile_error(),
    };
    let mut errors = Errors::default();

    if let Some((_, trait_path, _)) = &item.trait_ {
        errors.spanned(
            trait_path,
            "`#[object]` can only be placed on an inherent `impl` block, not a trait impl",
        );
        return errors.to_compile_errors();
    }

    let default_name = if let Some(seg) = last_path_segment(&item.self_ty) {
        strip_raw(&seg.ident.to_string()).to_owned()
    } else {
        errors.spanned(
            &item.self_ty,
            "`#[object]` requires a named type (or pass `name = \"...\"`)",
        );
        String::new()
    };

    let mut gql_name = default_name;
    let mut mode = ObjectMode::Object;
    let mut mode_count = 0usize;
    let mut rename_fields = RenameRule::CamelCase;
    let mut cf = CfCrate::default_path();
    let mut server_override: Option<Type> = None;
    let mut directives = Directives::default();
    let mut implements: Vec<LitStr> = Vec::new();
    let mut desc_override: Option<String> = None;

    if !attr.is_empty() {
        let parser = syn::meta::parser(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                gql_name = s.value();
                Ok(())
            } else if meta.path.is_ident("desc") {
                let s: LitStr = meta.value()?.parse()?;
                desc_override = Some(s.value());
                Ok(())
            } else if meta.path.is_ident("rename_fields") || meta.path.is_ident("rename_all") {
                let s: LitStr = meta.value()?.parse()?;
                if let Some(r) = parse_rename_rule(&s, &mut errors) {
                    rename_fields = r;
                }
                Ok(())
            } else if meta.path.is_ident("complex") {
                mode = ObjectMode::Complex;
                mode_count += 1;
                Ok(())
            } else if meta.path.is_ident("extends") {
                mode = ObjectMode::Extends;
                mode_count += 1;
                Ok(())
            } else if meta.path.is_ident("subscription") {
                mode = ObjectMode::Subscription;
                mode_count += 1;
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
                Err(meta.error("unknown attribute on `#[object]`"))
            }
        });
        if let Err(e) = syn::parse::Parser::parse2(parser, attr) {
            push_syn_err(&mut errors, e);
        }
    }

    if mode_count > 1 {
        errors.at(
            Span::call_site(),
            "`#[object]` accepts at most one of `complex`, `extends`, or `subscription`",
        );
    }

    let container_desc = desc_override.or_else(|| extract_doc_comment(&item.attrs));
    let mut fields = Vec::new();
    let mut entities = Vec::new();

    for impl_item in &mut item.items {
        let ImplItem::Fn(method) = impl_item else {
            continue;
        };

        // Check for `#[graphql(skip)]` before anything else.
        let mut skip_method = false;
        for a in method.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
            let _ = a.parse_nested_meta(|meta| {
                if meta.path.is_ident("skip") {
                    skip_method = true;
                } else if meta.input.peek(syn::Token![=]) {
                    let _: Expr = meta.value()?.parse()?;
                } else if meta.input.peek(syn::token::Paren) {
                    let _ = meta.parse_nested_meta(|_| Ok(()));
                }
                Ok(())
            });
        }
        if skip_method {
            method.attrs.retain(|a| !a.path().is_ident("graphql"));
            continue;
        }

        // Check for `#[entity]` / `#[entity(...)]`.
        if let Some(entity_idx) = method
            .attrs
            .iter()
            .position(|a| a.path().is_ident("entity"))
        {
            let entity_attr = method.attrs.remove(entity_idx);
            let parsed_entity = parse_entity_method(&entity_attr, method, &mut errors);
            if let Some(entry) = parsed_entity {
                entities.push(entry);
            }
            continue;
        }

        // Regular field, list stream, or subscription field.
        let entry = parse_field_method(method, mode, rename_fields, &cf, &mut errors);
        fields.push(entry);
    }

    if !errors.is_empty() {
        let errs = errors.to_compile_errors();
        return quote! {
            #item
            #errs
        };
    }

    let self_ty = &item.self_ty;
    let (impl_generics, _, where_clause) = item.generics.split_for_impl();
    let cf_tok = cf.tokens();
    let server_tok = cf.server_tokens(server_override.as_ref());
    let server_ty: Type =
        syn::parse2(server_tok.clone()).unwrap_or_else(|_| syn::parse_quote!(::artemis_server));
    let server_krate = CratePath::Custom(&server_ty);

    let needs_arc_this = mode != ObjectMode::Complex
        && (fields.iter().any(|f| f.func.receiver) || entities.iter().any(|e| e.func.receiver));

    // Type registration statements for all field argument & output types.
    let mut register_type_stmts = Vec::new();
    let mut field_meta_exprs = Vec::new();
    let mut builder_calls = Vec::new();

    for f in &fields {
        let mut arg_meta_calls = Vec::new();
        for (param_meta_idx, p) in f.func.params.iter().enumerate() {
            let p_meta = f.param_metas.get(param_meta_idx);
            let Role::Input { name: arg_name, .. } = &p.role else {
                continue;
            };
            let arg_ty = &p.ty;
            register_type_stmts.push(quote! {
                #cf_tok::register_input::<#arg_ty>(__registry);
            });
            let arg_desc_call = opt_desc_call(p_meta.and_then(|m| m.desc.as_deref()));
            let arg_default_call = if let Some(sdl) = p_meta.and_then(|m| m.default_sdl.as_ref()) {
                quote!(.default_value(#cf_tok::parse_const_value(#sdl)))
            } else if let Some(expr) = p_meta.and_then(|m| m.default.as_ref()) {
                let ast_expr = default_expr_to_ast(expr, &cf_tok, &server_tok);
                quote!(.default_value(#ast_expr))
            } else {
                TokenStream::new()
            };
            let arg_dir_calls = p_meta
                .map(|m| {
                    m.directives
                        .exprs
                        .iter()
                        .map(|d| quote!(.directive(#d)))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            arg_meta_calls.push(quote! {
                .arg(
                    #cf_tok::InputValueMeta::new(#arg_name, #cf_tok::input_type_ref::<#arg_ty>())
                        #arg_desc_call
                        #arg_default_call
                        #(#arg_dir_calls)*
                )
            });
        }

        // Output GraphQL type registration & type_ref expression.
        let (reg_out, out_type_ref) = field_output_type_tokens(f, &cf_tok, &server_tok);
        register_type_stmts.push(reg_out);

        let f_name = &f.gql_name;
        let desc_call = opt_desc_call(f.desc.as_deref());
        let dir_calls = f.directives.exprs.iter().map(|d| quote!(.directive(#d)));

        field_meta_exprs.push(quote! {
            #cf_tok::FieldMeta::new(#f_name, #out_type_ref)
                #desc_call
                #(#arg_meta_calls)*
                #(#dir_calls)*
        });

        // Resolver / subscription / list_stream registration call on ServerBuilder.
        let g = Gen {
            krate: server_krate,
            callee: Callee::Method(&f.func.ident),
            type_name: &gql_name,
            site: f.site,
        };
        let call = emit_field_registration(&g, &f.func, &gql_name, f_name);
        builder_calls.push(call);
    }

    // Entity resolver registrations.
    for ent in &entities {
        let site = match ent.mode {
            EntityMode::Single => Site::EntitySingle,
            EntityMode::Batch => Site::EntityBatch,
            EntityMode::Loader { .. } => Site::EntityLoader,
        };
        let g = Gen {
            krate: server_krate,
            callee: Callee::Method(&ent.func.ident),
            type_name: &gql_name,
            site,
        };
        let call = emit_entity_registration(&g, &ent.func, &gql_name, &ent.mode);
        builder_calls.push(call);
    }

    let container_desc_call = opt_desc_call(container_desc.as_deref());
    let container_dir_exprs = &directives.exprs;
    let implements_lits = &implements;

    let arc_binding = if needs_arc_this {
        quote!(let __artemis_this = ::std::sync::Arc::new(self);)
    } else {
        TokenStream::new()
    };

    let reg_step = if builder_calls.is_empty() {
        TokenStream::new()
    } else {
        quote! {
            #arc_binding
            __registry.add_registration(move |mut __builder: #server_tok::ServerBuilder| {
                #(
                    __builder = #builder_calls;
                )*
                __builder
            });
        }
    };

    let trait_impls = match mode {
        ObjectMode::Object => {
            quote! {
                impl #impl_generics #cf_tok::GraphQLType for #self_ty #where_clause {
                    fn type_name() -> ::std::borrow::Cow<'static, str> {
                        ::std::borrow::Cow::Borrowed(#gql_name)
                    }

                    fn register(__registry: &mut #cf_tok::TypeRegistry) {
                        if !__registry.begin_type(#gql_name) {
                            return;
                        }
                        #(#register_type_stmts)*
                        __registry.register_object(
                            #cf_tok::ObjectMeta::new(#gql_name)
                                #container_desc_call
                                #(.implements(#implements_lits))*
                                #(.directive(#container_dir_exprs))*
                                #(.field(#field_meta_exprs))*
                        );
                    }
                }

                impl #impl_generics #cf_tok::ObjectType for #self_ty #where_clause {
                    #[allow(unused_variables, deprecated)]
                    fn register_object(self, __registry: &mut #cf_tok::TypeRegistry) {
                        <Self as #cf_tok::GraphQLType>::register(__registry);
                        #reg_step
                    }
                }
            }
        }
        ObjectMode::Complex => {
            quote! {
                impl #impl_generics #cf_tok::ComplexObject for #self_ty #where_clause {
                    #[allow(deprecated)]
                    fn register_complex(__registry: &mut #cf_tok::TypeRegistry) {
                        #(#register_type_stmts)*
                        __registry.augment_object(
                            #gql_name,
                            ::std::vec![#(#field_meta_exprs),*],
                            ::std::vec![#(#container_dir_exprs),*],
                            ::std::vec![#(::std::string::String::from(#implements_lits)),*],
                        );
                        #reg_step
                    }
                }
            }
        }
        ObjectMode::Extends => {
            quote! {
                impl #impl_generics #cf_tok::ObjectExtension for #self_ty #where_clause {
                    fn target_type_name() -> ::std::borrow::Cow<'static, str> {
                        ::std::borrow::Cow::Borrowed(#gql_name)
                    }

                    #[allow(unused_variables, deprecated)]
                    fn register_extension(self, __registry: &mut #cf_tok::TypeRegistry) {
                        #(#register_type_stmts)*
                        __registry.register_object_extension(
                            #cf_tok::ObjectExtensionMeta::new(#gql_name)
                                #(.implements(#implements_lits))*
                                #(.directive(#container_dir_exprs))*
                                #(.field(#field_meta_exprs))*
                        );
                        #reg_step
                    }
                }
            }
        }
        ObjectMode::Subscription => {
            quote! {
                impl #impl_generics #cf_tok::GraphQLType for #self_ty #where_clause {
                    fn type_name() -> ::std::borrow::Cow<'static, str> {
                        ::std::borrow::Cow::Borrowed(#gql_name)
                    }

                    fn register(__registry: &mut #cf_tok::TypeRegistry) {
                        if !__registry.begin_type(#gql_name) {
                            return;
                        }
                        #(#register_type_stmts)*
                        __registry.register_object(
                            #cf_tok::ObjectMeta::new(#gql_name)
                                #container_desc_call
                                #(.implements(#implements_lits))*
                                #(.directive(#container_dir_exprs))*
                                #(.field(#field_meta_exprs))*
                        );
                    }
                }

                impl #impl_generics #cf_tok::SubscriptionType for #self_ty #where_clause {
                    #[allow(unused_variables, deprecated)]
                    fn register_subscription(self, __registry: &mut #cf_tok::TypeRegistry) {
                        <Self as #cf_tok::GraphQLType>::register(__registry);
                        #reg_step
                    }
                }
            }
        }
    };

    quote! {
        #item
        #trait_impls
    }
}

fn parse_entity_method(
    entity_attr: &syn::Attribute,
    method: &mut ImplItemFn,
    errors: &mut Errors,
) -> Option<EntityEntry> {
    let args = match Args::from_attr(entity_attr) {
        Ok(a) => a,
        Err(e) => {
            push_syn_err(errors, e);
            return None;
        }
    };
    let is_batch = args.flag("batch").is_some();
    let loader_ty = args.ty("loader").cloned();
    let loader_name = match args.str("loader_name") {
        Ok(s) => s,
        Err(e) => {
            push_syn_err(errors, e);
            None
        }
    };

    if is_batch && loader_ty.is_some() {
        errors.spanned(
            entity_attr,
            "`#[entity]` cannot combine `batch` and `loader = ...`",
        );
        return None;
    }

    let mode = if is_batch {
        EntityMode::Batch
    } else if let Some(loader) = loader_ty {
        EntityMode::Loader {
            loader: Box::new(loader),
            name: loader_name,
        }
    } else {
        EntityMode::Single
    };

    let site = match mode {
        EntityMode::Single => Site::EntitySingle,
        EntityMode::Batch => Site::EntityBatch,
        EntityMode::Loader { .. } => Site::EntityLoader,
    };

    // Strip any stray `#[graphql(...)]` attrs on entity methods.
    method.attrs.retain(|a| !a.path().is_ident("graphql"));
    method
        .attrs
        .push(syn::parse_quote!(#[allow(clippy::needless_pass_by_value)]));

    let parsed = func::parse(&mut method.sig, site, errors);
    Some(EntityEntry { mode, func: parsed })
}

#[allow(clippy::too_many_lines)]
fn parse_field_method(
    method: &mut ImplItemFn,
    mode: ObjectMode,
    rename_fields: RenameRule,
    cf: &CfCrate,
    errors: &mut Errors,
) -> FieldEntry {
    let raw_name = strip_raw(&method.sig.ident.to_string()).to_owned();
    let mut gql_name = rename_fields.apply(&raw_name);
    let mut is_stream = false;
    let mut is_subscription = mode == ObjectMode::Subscription;
    let mut desc_override: Option<String> = None;
    let mut ty_override: Option<Type> = None;
    let mut directives = Directives::default();
    let mut has_explicit_deprecation = false;

    for attr in &method.attrs {
        if attr.path().is_ident("subscription") {
            is_subscription = true;
            continue;
        }
        if !attr.path().is_ident("graphql") {
            continue;
        }
        if let Err(e) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                gql_name = s.value();
                Ok(())
            } else if meta.path.is_ident("desc") {
                let s: LitStr = meta.value()?.parse()?;
                desc_override = Some(s.value());
                Ok(())
            } else if meta.path.is_ident("stream") {
                is_stream = true;
                Ok(())
            } else if meta.path.is_ident("ty") {
                let s: LitStr = meta.value()?.parse()?;
                ty_override = Some(s.parse()?);
                Ok(())
            } else {
                if meta.path.is_ident("deprecation") {
                    has_explicit_deprecation = true;
                }
                if directives.try_parse_meta(&meta, cf)? {
                    Ok(())
                } else {
                    Err(meta.error("unknown attribute on `#[object]` method"))
                }
            }
        }) {
            push_syn_err(errors, e);
        }
    }

    if !has_explicit_deprecation {
        directives.add_rust_deprecated(&method.attrs, cf);
    }

    let desc = desc_override.or_else(|| extract_doc_comment(&method.attrs));

    // Strip our helper attributes from the method before rustc sees them.
    method
        .attrs
        .retain(|a| !a.path().is_ident("graphql") && !a.path().is_ident("subscription"));
    method
        .attrs
        .push(syn::parse_quote!(#[allow(clippy::needless_pass_by_value)]));

    // Extract and strip `#[graphql(...)]` from method parameters before `func::parse`.
    let mut param_metas = Vec::new();
    for input in &mut method.sig.inputs {
        let FnArg::Typed(pt) = input else {
            continue;
        };
        let mut pm = ParamMeta::default();
        let mut rename_arg: Option<LitStr> = None;
        let has_arg_attr = pt.attrs.iter().any(|a| a.path().is_ident("arg"));
        let mut has_param_dep = false;

        for attr in pt.attrs.iter().filter(|a| a.path().is_ident("graphql")) {
            if let Err(e) = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("name") {
                    rename_arg = Some(meta.value()?.parse()?);
                    Ok(())
                } else if meta.path.is_ident("desc") {
                    let s: LitStr = meta.value()?.parse()?;
                    pm.desc = Some(s.value());
                    Ok(())
                } else if meta.path.is_ident("default") {
                    pm.default = Some(meta.value()?.parse()?);
                    Ok(())
                } else if meta.path.is_ident("default_sdl") {
                    pm.default_sdl = Some(meta.value()?.parse()?);
                    Ok(())
                } else {
                    if meta.path.is_ident("deprecation") {
                        has_param_dep = true;
                    }
                    if pm.directives.try_parse_meta(&meta, cf)? {
                        Ok(())
                    } else {
                        Err(meta.error("unknown attribute on parameter `#[graphql(...)]`"))
                    }
                }
            }) {
                push_syn_err(errors, e);
            }
        }
        if !has_param_dep {
            pm.directives.add_rust_deprecated(&pt.attrs, cf);
        }
        pt.attrs.retain(|a| !a.path().is_ident("graphql"));
        if let Some(name_lit) = rename_arg
            && !has_arg_attr
        {
            pt.attrs.push(syn::parse_quote!(#[arg(#name_lit)]));
        }
        param_metas.push(pm);
    }

    let site = if is_subscription {
        Site::Subscription
    } else if is_stream {
        Site::ListStream
    } else {
        Site::Resolver
    };

    let mut parsed = func::parse(&mut method.sig, site, errors);
    if mode == ObjectMode::Complex && parsed.receiver {
        parsed.receiver = false;
        parsed.parent_receiver = true;
    }

    FieldEntry {
        gql_name,
        desc,
        directives,
        site,
        func: parsed,
        param_metas,
        ty_override,
    }
}

fn field_output_type_tokens(
    f: &FieldEntry,
    cf: &TokenStream,
    server: &TokenStream,
) -> (TokenStream, TokenStream) {
    if let Some(ov) = &f.ty_override {
        return (
            quote!(#cf::register_output::<#ov>(__registry);),
            quote!(#cf::output_type_ref::<#ov>()),
        );
    }

    let ret_ty = match &f.func.output {
        Output::Plain(ty) | Output::Result(ty) => ty,
        Output::Unit => {
            return (TokenStream::new(), quote!(#cf::TypeRef::named("Boolean")));
        }
    };

    match f.site {
        Site::Resolver => (
            quote!(#cf::register_resolver_output::<#ret_ty>(__registry);),
            quote!(#cf::resolver_output_type_ref::<#ret_ty>()),
        ),
        Site::Subscription => {
            if let Some(item_ty) = func::stream_item(ret_ty) {
                let inner = unwrap_first_arg(item_ty, "Result").unwrap_or(item_ty);
                (
                    quote!(#cf::register_resolver_output::<#inner>(__registry);),
                    quote!(#cf::resolver_output_type_ref::<#inner>()),
                )
            } else {
                (
                    quote!(<<#ret_ty as #server::stream::Stream>::Item as #cf::StreamItemOutput>::register_item(__registry);),
                    quote!(<<#ret_ty as #server::stream::Stream>::Item as #cf::StreamItemOutput>::item_type_ref()),
                )
            }
        }
        Site::ListStream => {
            let (reg_item, item_ref) = if let Some(item_ty) = func::stream_item(ret_ty) {
                let inner = unwrap_first_arg(item_ty, "Result").unwrap_or(item_ty);
                (
                    quote!(#cf::register_resolver_output::<#inner>(__registry);),
                    quote!(#cf::resolver_output_type_ref::<#inner>()),
                )
            } else {
                (
                    quote!(<<#ret_ty as #server::stream::Stream>::Item as #cf::StreamItemOutput>::register_item(__registry);),
                    quote!(<<#ret_ty as #server::stream::Stream>::Item as #cf::StreamItemOutput>::item_type_ref()),
                )
            };
            (
                reg_item,
                quote!(#cf::TypeRef::non_null(#cf::TypeRef::list(#item_ref))),
            )
        }
        Site::EntitySingle | Site::EntityBatch | Site::EntityLoader => {
            unreachable!("entities are not field entries")
        }
    }
}

fn emit_field_registration(
    g: &Gen<'_>,
    f: &Func,
    type_name: &str,
    field_name: &str,
) -> TokenStream {
    let clone_this = if f.receiver {
        quote!(let __artemis_this = ::std::sync::Arc::clone(&__artemis_this);)
    } else {
        TokenStream::new()
    };

    match g.site {
        Site::Subscription => {
            let closure = lazy(|out| func::emit_resolver_closure(g, f, out));
            let method = if f.is_async {
                quote!(try_subscription_async)
            } else {
                quote!(subscription)
            };
            quote! {{
                #clone_this
                __builder.#method(#field_name, #closure)
            }}
        }
        Site::ListStream => {
            if f.is_async {
                let closure = lazy(|out| func::emit_list_stream_async_closure(g, f, out));
                quote! {{
                    #clone_this
                    __builder.list_stream_async(#type_name, #field_name, #closure)
                }}
            } else {
                let closure = lazy(|out| func::emit_resolver_closure(g, f, out));
                quote! {{
                    #clone_this
                    __builder.list_stream(#type_name, #field_name, #closure)
                }}
            }
        }
        Site::Resolver => {
            let closure = lazy(|out| func::emit_resolver_closure(g, f, out));
            let method = if f.is_async {
                quote!(try_resolver_async)
            } else {
                quote!(resolver)
            };
            quote! {{
                #clone_this
                __builder.#method(#type_name, #field_name, #closure)
            }}
        }
        Site::EntitySingle | Site::EntityBatch | Site::EntityLoader => {
            unreachable!("entities handled separately")
        }
    }
}

fn emit_entity_registration(
    g: &Gen<'_>,
    f: &Func,
    type_name: &str,
    mode: &EntityMode,
) -> TokenStream {
    let clone_this = if f.receiver {
        quote!(let __artemis_this = ::std::sync::Arc::clone(&__artemis_this);)
    } else {
        TokenStream::new()
    };

    match mode {
        EntityMode::Single => {
            let closure = lazy(|out| func::emit_entity_single_closure(g, f, out));
            let method = if f.is_async {
                quote!(try_entity_fn_async)
            } else {
                quote!(entity_fn)
            };
            quote! {{
                #clone_this
                __builder.#method(#type_name, #closure)
            }}
        }
        EntityMode::Batch => {
            let shape = func::batch_output(f).unwrap_or(func::BatchOutput {
                outer_result: false,
                item_result: false,
            });
            let closure = lazy(|out| func::emit_entity_batch_closure(g, f, shape, out));
            quote! {{
                #clone_this
                __builder.entity_batch(#type_name, #closure)
            }}
        }
        EntityMode::Loader { loader, name } => {
            let returns_option = f
                .output
                .value_type()
                .is_some_and(|t| unwrap_named(t, "Option").is_some());
            let closure = lazy(|out| func::emit_entity_loader_closure(g, f, returns_option, out));
            let loader_tok = loader.to_token_stream();
            if let Some(loader_name) = name {
                quote! {{
                    #clone_this
                    __builder.entity_loader_named::<_, #loader_tok>(#type_name, #loader_name, #closure)
                }}
            } else {
                quote! {{
                    #clone_this
                    __builder.entity_loader::<_, #loader_tok>(#type_name, #closure)
                }}
            }
        }
    }
}
