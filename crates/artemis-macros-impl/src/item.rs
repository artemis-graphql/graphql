//! `#[resolvers]` on impl blocks and `#[query]` / `#[mutation]` /
//! `#[resolver]` / `#[entity]` on functions: targets, SDL checks and the
//! generated registration code.

use std::collections::HashMap;

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, format_ident, quote};
use syn::spanned::Spanned;
use syn::{Ident, ImplItem, ItemFn, ItemImpl, LitStr, Type};

use crate::args::{Args, Positional};
use crate::check;
use crate::diag::Errors;
use crate::forms::{
    EntityError, EntityKind, EntitySym, EntityType, NameRule, Naming, NamingError, Pos1,
    decide_entity, decide_naming,
};
use crate::func::{self, Func, Gen, Role, Site};
use crate::names::{did_you_mean, to_camel_case};
use crate::sdl::{FieldInfo, Kind, Loaded, Root, Schema, SchemaSource};
use crate::types::{Shape, unwrap_named};

/// Which attribute a function carries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Marker {
    /// `#[query]`.
    Query,
    /// `#[mutation]`.
    Mutation,
    /// `#[resolver]`.
    Resolver,
    /// `#[entity]`.
    Entity,
}

impl Marker {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "query" => Some(Self::Query),
            "mutation" => Some(Self::Mutation),
            "resolver" => Some(Self::Resolver),
            "entity" => Some(Self::Entity),
            _ => None,
        }
    }

    /// The site parameters are checked for when the target is unknown
    /// (its arguments are wrong): the most permissive one of the marker.
    const fn fallback_site(self) -> Site {
        match self {
            Self::Entity => Site::EntitySingle,
            Self::Query | Self::Mutation | Self::Resolver => Site::Resolver,
        }
    }

    const fn attr(self) -> &'static str {
        match self {
            Self::Query => "#[query]",
            Self::Mutation => "#[mutation]",
            Self::Resolver => "#[resolver]",
            Self::Entity => "#[entity]",
        }
    }
}

/// What a function is registered as.
enum Target {
    Root {
        root: Root,
        field: String,
        span: Span,
    },
    Field {
        ty: String,
        ty_span: Span,
        field: String,
        field_span: Span,
    },
    Entity {
        ty: String,
        ty_span: Span,
        mode: EntityMode,
    },
}

enum EntityMode {
    Single,
    Batch,
    Loader {
        loader: Box<Type>,
        name: Option<LitStr>,
    },
}

impl Target {
    fn site(&self) -> Site {
        match self {
            Self::Root { .. } | Self::Field { .. } => Site::Resolver,
            Self::Entity { mode, .. } => match mode {
                EntityMode::Single => Site::EntitySingle,
                EntityMode::Batch => Site::EntityBatch,
                EntityMode::Loader { .. } => Site::EntityLoader,
            },
        }
    }

    /// `Query.product` style coordinate (root fields use the schema's
    /// root type name when known).
    fn coordinate(&self, schema: Option<&Schema>) -> String {
        match self {
            Self::Root { root, field, .. } => {
                let ty = schema
                    .and_then(|s| s.index.root(*root).map(str::to_owned))
                    .unwrap_or_else(|| match root {
                        Root::Query => "Query".to_owned(),
                        Root::Mutation => "Mutation".to_owned(),
                    });
                format!("{ty}.{field}")
            }
            Self::Field { ty, field, .. } => format!("{ty}.{field}"),
            Self::Entity { ty, .. } => format!("entity {ty}"),
        }
    }
}

/// Settings shared by every function of an expansion.
struct Context {
    krate: TokenStream,
    schema: Option<Schema>,
    /// `#[resolvers(Type)]`.
    default_type: Option<Ident>,
}

fn krate(args: &Args) -> TokenStream {
    args.ty("crate")
        .map_or_else(|| quote!(::artemis_server), ToTokens::to_token_stream)
}

fn load_schema(args: &Args, span: Span, errors: &mut Errors) -> Loaded {
    errors
        .take(SchemaSource::from_args(args, span).and_then(|s| s.load()))
        .unwrap_or_default()
}

/// Parse a marker's arguments into a target.
#[allow(clippy::too_many_lines)]
fn target(
    marker: Marker,
    args: &Args,
    func_ident: &Ident,
    cx: &Context,
    free: bool,
) -> syn::Result<Target> {
    let what = marker.attr();
    let common: &[&str] = if free { &["schema", "crate"] } else { &[] };
    let allowed = |extra: &[&'static str]| -> Vec<&str> {
        extra
            .iter()
            .copied()
            .chain(common.iter().copied())
            .collect()
    };
    if !free
        && let Some(n) = args
            .named
            .iter()
            .find(|n| n.key == "schema" || n.key == "crate")
    {
        return Err(syn::Error::new(
            n.key.span(),
            format!("set `{}` on #[resolvers], not on a method", n.key),
        ));
    }
    let default_name = || (to_camel_case(&func_ident.to_string()), func_ident.span());
    let first = args.positional.first();
    let key_span = |key: &str| args.get(key).map_or_else(Span::call_site, |n| n.key.span());
    match marker {
        Marker::Query | Marker::Mutation => {
            args.check(what, &allowed(&["name"]), 1)?;
            let name = args.str("name")?;
            let (field, span) = match decide_naming(
                NameRule::RootField,
                Pos1::of(first),
                name.is_some(),
            ) {
                Naming::Positional => match first {
                    Some(Positional::Str(s)) => (s.value(), s.span()),
                    _ => unreachable!("decided from a positional string"),
                },
                Naming::Key => {
                    let n = name.expect("decided from `name`");
                    (n.value(), n.span())
                }
                Naming::Default => default_name(),
                Naming::Error(NamingError::Twice) => {
                    return Err(syn::Error::new(
                        key_span("name"),
                        "the field is named twice: keep either the string or `name = \"...\"`",
                    ));
                }
                Naming::Error(_) => {
                    return Err(syn::Error::new(
                        first.map_or_else(Span::call_site, Positional::span),
                        format!(
                            "{what} takes the field name as a string: {what}(\"productBySku\") or {what}(name = \"productBySku\")"
                        ),
                    ));
                }
            };
            let root = if marker == Marker::Query {
                Root::Query
            } else {
                Root::Mutation
            };
            Ok(Target::Root { root, field, span })
        }
        Marker::Resolver => {
            args.check(what, &allowed(&["name"]), 1)?;
            let name = args.str("name")?;
            let rule = NameRule::Resolver {
                default_type: cx.default_type.is_some(),
            };
            let naming = decide_naming(rule, Pos1::of(first), name.is_some());
            let ty = match (first, &cx.default_type) {
                (Some(Positional::Path(p)), _) => p[0].clone(),
                (None, Some(t)) => t.clone(),
                _ => func_ident.clone(),
            };
            let (field, field_span) = match naming {
                Naming::Positional => match first {
                    Some(Positional::Path(p)) => (p[1].to_string(), p[1].span()),
                    _ => unreachable!("decided from `Type.field`"),
                },
                Naming::Key => {
                    let n = name.expect("decided from `name`");
                    (n.value(), n.span())
                }
                Naming::Default => default_name(),
                Naming::Error(NamingError::FieldTwice) => {
                    return Err(syn::Error::new(
                        key_span("name"),
                        "the field is already named by `Type.field`",
                    ));
                }
                Naming::Error(NamingError::ExpectedType) => {
                    return Err(syn::Error::new(
                        first.map_or_else(Span::call_site, Positional::span),
                        "name the type without quotes: #[resolver(Product)] or #[resolver(Product.warehouse)]",
                    ));
                }
                Naming::Error(_) => {
                    return Err(syn::Error::new(
                        func_ident.span(),
                        if free {
                            "name the field's type: #[resolver(Product)] or #[resolver(Product.warehouse)]"
                        } else {
                            "name the field's type: #[resolver(Product)], or give the impl a default with #[resolvers(Product)]"
                        },
                    ));
                }
            };
            Ok(Target::Field {
                ty_span: ty.span(),
                ty: ty.to_string(),
                field,
                field_span,
            })
        }
        Marker::Entity => {
            args.check(what, &allowed(&["loader", "loader_name"]), 2)?;
            let loader = args.ty("loader").cloned().map(Box::new);
            let loader_name = args.str("loader_name")?;
            let syms: Vec<EntitySym> = args.positional.iter().map(EntitySym::of).collect();
            let decided = decide_entity(
                &syms,
                loader.is_some(),
                loader_name.is_some(),
                cx.default_type.is_some(),
            );
            let (ty_from, kind) = match decided {
                Ok(d) => d,
                Err(EntityError::Form) => {
                    let bad = args
                        .positional
                        .iter()
                        .enumerate()
                        .find(|(i, p)| match (i, EntitySym::of(p)) {
                            (0, EntitySym::Ident) | (1, EntitySym::Batch) => false,
                            (0, EntitySym::Batch) => syms.len() > 1,
                            _ => true,
                        })
                        .map_or_else(Span::call_site, |(_, p)| p.span());
                    return Err(syn::Error::new(
                        bad,
                        "expected #[entity(Type)], #[entity(Type, batch)] or #[entity(Type, loader = L)]",
                    ));
                }
                Err(EntityError::NoType) => {
                    return Err(syn::Error::new(
                        func_ident.span(),
                        if syms.is_empty() {
                            "name the entity type: #[entity(Product)]"
                        } else {
                            "name the entity type: #[entity(Product, batch)] (`batch` is a keyword, not a type)"
                        },
                    ));
                }
                Err(EntityError::BatchAndLoader) => {
                    return Err(syn::Error::new(
                        args.flag("batch").unwrap_or_else(Span::call_site),
                        "`batch` and `loader` are exclusive: a dataloader batches already",
                    ));
                }
                Err(EntityError::LoaderNameWithoutLoader) => {
                    return Err(syn::Error::new(
                        key_span("loader_name"),
                        "`loader_name` needs `loader = L`",
                    ));
                }
            };
            let ty = match ty_from {
                EntityType::Positional => match first.and_then(Positional::as_ident) {
                    Some(i) => i.clone(),
                    None => unreachable!("decided from a type name"),
                },
                EntityType::Default => cx.default_type.clone().expect("decided from the default"),
            };
            let mode = match kind {
                EntityKind::Single => EntityMode::Single,
                EntityKind::Batch => EntityMode::Batch,
                EntityKind::Loader => EntityMode::Loader {
                    loader: loader.expect("decided from `loader`"),
                    name: loader_name,
                },
            };
            Ok(Target::Entity {
                ty_span: ty.span(),
                ty: ty.to_string(),
                mode,
            })
        }
    }
}

/// Check a target and its function against the SDL.
#[allow(clippy::too_many_lines)]
fn check_sdl(target: &Target, f: &Func, schema: &Schema, sig_ident: &Ident, errors: &mut Errors) {
    let index = &schema.index;
    let coord = target.coordinate(Some(schema));
    let field: Option<&FieldInfo> = match target {
        Target::Root { root, field, span } => {
            let Some(root_name) = index.root(*root) else {
                errors.at(*span, format!("the schema has no {} type", root.keyword()));
                return;
            };
            let info = index.get(root_name).expect("root type is indexed");
            let found = info.field(field);
            if found.is_none() {
                errors.at(
                    *span,
                    format!(
                        "`{root_name}` has no field `{field}`{}",
                        did_you_mean(field, info.fields.iter().map(|f| f.name.as_str()))
                    ),
                );
            }
            found
        }
        Target::Field {
            ty,
            ty_span,
            field,
            field_span,
        } => {
            let Some(info) = index.get(ty) else {
                errors.at(
                    *ty_span,
                    format!(
                        "the schema has no type `{ty}`{}",
                        did_you_mean(ty, index.type_names())
                    ),
                );
                return;
            };
            if info.kind != Kind::Object {
                let hint = if info.kind == Kind::Interface {
                    "; register the resolver on each object type implementing it"
                } else {
                    ""
                };
                errors.at(
                    *ty_span,
                    format!(
                        "`{ty}` is {}, and resolvers are registered on object types{hint}",
                        info.kind.describe()
                    ),
                );
                return;
            }
            let found = info.field(field);
            if found.is_none() {
                errors.at(
                    *field_span,
                    format!(
                        "`{ty}` has no field `{field}`{}",
                        did_you_mean(field, info.fields.iter().map(|f| f.name.as_str()))
                    ),
                );
            }
            found
        }
        Target::Entity { ty, ty_span, mode } => {
            check_entity(ty, *ty_span, mode, f, schema, errors);
            return;
        }
    };
    let Some(field) = field else { return };
    // Arguments.
    let mut seen = Vec::new();
    for (p, name, span) in f.inputs() {
        seen.push(name);
        let Some(arg) = field.args.iter().find(|a| a.name == name) else {
            let known = field.args.iter().map(|a| a.name.as_str());
            let list = if field.args.is_empty() {
                " (it takes no arguments)".to_owned()
            } else {
                did_you_mean(name, known)
            };
            errors.at(span, format!("`{coord}` has no argument `{name}`{list}"));
            continue;
        };
        if let Err(e) = check::input(index, &arg.ty, &Shape::of(&p.ty), arg.has_default) {
            errors.spanned(&p.ty, format!("argument `{name}` of `{coord}`: {e}"));
        }
    }
    if !f.takes_ctx() {
        for arg in field
            .args
            .iter()
            .filter(|a| a.is_required() && !seen.contains(&a.name.as_str()))
        {
            errors.at(
                sig_ident.span(),
                format!(
                    "`{coord}` has a required argument `{}: {}` and the function takes no \
                     parameter for it; add `{}: <type>` (or `#[arg(\"{}\")] name: <type>`)",
                    arg.name, arg.ty, arg.name, arg.name
                ),
            );
        }
    }
    // Return type.
    if let Some(ty) = f.output.value_type()
        && let Err(e) = check::output(index, &field.ty, &Shape::of(ty))
    {
        errors.spanned(ty, format!("`{coord}` returns `{}`: {e}", field.ty));
    }
}

fn check_entity(
    ty: &str,
    ty_span: Span,
    mode: &EntityMode,
    f: &Func,
    schema: &Schema,
    errors: &mut Errors,
) {
    let index = &schema.index;
    let Some(info) = index.get(ty) else {
        errors.at(
            ty_span,
            format!(
                "the schema has no type `{ty}`{}",
                did_you_mean(ty, index.type_names())
            ),
        );
        return;
    };
    if !matches!(info.kind, Kind::Object | Kind::Interface) {
        errors.at(
            ty_span,
            format!(
                "`{ty}` is {}, and only object types and interfaces can be entities",
                info.kind.describe()
            ),
        );
        return;
    }
    if !info.has_key {
        errors.at(
            ty_span,
            format!("`{ty}` is not an entity: it has no `@key` directive in the schema"),
        );
        return;
    }
    for (p, name, span) in f.inputs() {
        let Some(field) = info.field(name) else {
            errors.at(
                span,
                format!(
                    "`{ty}` has no field `{name}` to read from the representation{}",
                    did_you_mean(name, info.fields.iter().map(|f| f.name.as_str()))
                ),
            );
            continue;
        };
        let rust = match mode {
            EntityMode::Batch => match (&p.role, unwrap_named(&p.ty, "Vec")) {
                (Role::Input { explicit: true, .. }, Some(k)) => k,
                _ => continue,
            },
            _ => &p.ty,
        };
        if let Err(e) = check::input(index, &field.ty, &Shape::of(rust), false) {
            errors.spanned(rust, format!("representation field `{ty}.{name}`: {e}"));
        }
    }
}

/// One function to register: its generated builder call.
fn registration(
    target: &Target,
    f: &Func,
    cx: &Context,
    callee: TokenStream,
    errors: &mut Errors,
    ret_span: Span,
) -> TokenStream {
    let call = registration_call(target, f, cx, callee, errors, ret_span);
    if f.receiver {
        // Each closure owns its handle on the shared `self`.
        quote! {
            let __artemis_builder = {
                let __artemis_this = ::std::sync::Arc::clone(&__artemis_this);
                #call
                __artemis_builder
            };
        }
    } else {
        call
    }
}

fn registration_call(
    target: &Target,
    f: &Func,
    cx: &Context,
    callee: TokenStream,
    errors: &mut Errors,
    ret_span: Span,
) -> TokenStream {
    let krate = &cx.krate;
    let type_name = match target {
        Target::Root { .. } => String::new(),
        Target::Field { ty, .. } | Target::Entity { ty, .. } => ty.clone(),
    };
    let g = Gen {
        krate,
        callee,
        type_name: &type_name,
        site: target.site(),
    };
    match target {
        Target::Root { root, field, .. } => {
            let method = match (root, f.is_async) {
                (Root::Query, false) => format_ident!("query"),
                (Root::Query, true) => format_ident!("query_async"),
                (Root::Mutation, false) => format_ident!("mutation"),
                (Root::Mutation, true) => format_ident!("mutation_async"),
            };
            let closure = func::resolver_closure(&g, f);
            quote!(let __artemis_builder = __artemis_builder.#method(#field, #closure);)
        }
        Target::Field { ty, field, .. } => {
            let method = if f.is_async {
                format_ident!("resolver_async")
            } else {
                format_ident!("resolver")
            };
            let closure = func::resolver_closure(&g, f);
            quote!(let __artemis_builder = __artemis_builder.#method(#ty, #field, #closure);)
        }
        Target::Entity { ty, mode, .. } => match mode {
            EntityMode::Single => {
                let method = if f.is_async {
                    format_ident!("entity_fn_async")
                } else {
                    format_ident!("entity_fn")
                };
                let closure = func::entity_single_closure(&g, f);
                quote!(let __artemis_builder = __artemis_builder.#method(#ty, #closure);)
            }
            EntityMode::Batch => {
                let inputs = f
                    .params
                    .iter()
                    .filter(|p| matches!(p.role, Role::Input { .. } | Role::Representations))
                    .count();
                if inputs != 1 {
                    errors.at(
                        f.ident.span(),
                        "a batch #[entity] function takes exactly one keys parameter (`Vec<K>` or `Vec<Representation>`)",
                    );
                    return TokenStream::new();
                }
                let Some(out) = func::batch_output(f) else {
                    errors.at(ret_span, "a batch #[entity] function returns one value per key, in order: `Vec<T>` or `Result<Vec<T>, E>`");
                    return TokenStream::new();
                };
                let closure = func::entity_batch_closure(&g, f, out);
                quote!(let __artemis_builder = __artemis_builder.entity_batch(#ty, #closure);)
            }
            EntityMode::Loader { loader, name } => {
                let (key, returns_option) = match &f.output {
                    func::Output::Plain(t) => match unwrap_named(t, "Option") {
                        Some(inner) => (inner.clone(), true),
                        None => (t.clone(), false),
                    },
                    func::Output::Result(_) | func::Output::Unit => {
                        errors.at(
                            ret_span,
                            "a dataloader-backed #[entity] function returns the loader key built from the key fields (or `Option<K>`)",
                        );
                        return TokenStream::new();
                    }
                };
                if f.is_async {
                    errors.at(f.ident.span(), "a dataloader-backed #[entity] function maps key fields to a loader key; it cannot be async");
                    return TokenStream::new();
                }
                let closure = func::entity_loader_closure(&g, f, returns_option);
                match name {
                    None => {
                        quote!(let __artemis_builder = __artemis_builder.entity_loader::<#key, #loader>(#ty, #closure);)
                    }
                    Some(n) => {
                        quote!(let __artemis_builder = __artemis_builder.entity_loader_named::<#key, #loader>(#ty, #n, #closure);)
                    }
                }
            }
        },
    }
}

/// The span of an item's first token (its keyword, visibility or first
/// attribute), for "wrong kind of item" errors.
fn first_span(item: &TokenStream) -> Span {
    item.clone()
        .into_iter()
        .next()
        .map_or_else(Span::call_site, |t| t.span())
}

fn marker_of(attr: &syn::Attribute) -> Option<Marker> {
    attr.path()
        .segments
        .last()
        .and_then(|s| Marker::from_name(&s.ident.to_string()))
}

fn ret_span(sig: &syn::Signature) -> Span {
    match &sig.output {
        syn::ReturnType::Default => sig.ident.span(),
        syn::ReturnType::Type(_, t) => t.span(),
    }
}

/// `#[resolvers]` on an inherent impl block.
#[allow(clippy::too_many_lines)]
pub(crate) fn resolvers(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut errors = Errors::default();
    let Ok(mut imp) = syn::parse2::<ItemImpl>(item.clone()) else {
        let e = syn::Error::new(
            first_span(&item),
            "#[resolvers] goes on an inherent `impl` block: `#[resolvers] impl MyResolvers { ... }`",
        );
        let mut out = item;
        out.extend(e.to_compile_error());
        return out;
    };
    // Unparsable arguments are reported once; nothing is derived from
    // them (`spec/Expansion.tla`, `NoSpuriousTargetError`).
    let (args, args_ok) = match Args::parse_tokens(attr) {
        Ok(a) => (a, true),
        Err(e) => {
            errors.push(e);
            (Args::default(), false)
        }
    };
    errors.take(args.check("#[resolvers]", &["schema", "crate"], 1));
    let default_type = match args.positional.first() {
        Some(Positional::Path(p)) if p.len() == 1 => Some(p[0].clone()),
        Some(other) => {
            errors.at(
                other.span(),
                "#[resolvers] takes the default type of #[resolver] methods: #[resolvers(Product)]",
            );
            None
        }
        None => None,
    };
    if let Some((_, path, _)) = &imp.trait_ {
        errors.spanned(
            path,
            "#[resolvers] goes on an inherent `impl` block, not a trait impl",
        );
    }
    if !imp.generics.params.is_empty() {
        errors.spanned(&imp.generics, "#[resolvers] impl blocks cannot be generic");
    }
    let loaded = load_schema(&args, imp.self_ty.span(), &mut errors);
    let tracking = loaded.tracking();
    let cx = Context {
        krate: krate(&args),
        schema: loaded.schema,
        default_type,
    };
    let mut stmts = Vec::new();
    let mut uses_self = false;
    let mut seen: HashMap<String, Ident> = HashMap::new();
    for item in &mut imp.items {
        let ImplItem::Fn(method) = item else { continue };
        let mut found = None;
        let mut keep = Vec::with_capacity(method.attrs.len());
        for attr in method.attrs.drain(..) {
            match marker_of(&attr) {
                Some(m) if found.is_some() => {
                    errors.spanned(
                        &attr,
                        format!("{}: a method takes one registration attribute", m.attr()),
                    );
                }
                Some(m) => found = Some((m, attr)),
                None => keep.push(attr),
            }
        }
        method.attrs = keep;
        let Some((marker, attr)) = found else {
            continue;
        };
        // Arguments and data arrive as owned values by design.
        method
            .attrs
            .push(syn::parse_quote!(#[allow(clippy::needless_pass_by_value)]));
        let margs = errors.take(match &attr.meta {
            syn::Meta::Path(_) => Ok(Args::default()),
            _ => Args::from_attr(&attr),
        });
        let target = match margs {
            Some(margs) if args_ok => {
                errors.take(target(marker, &margs, &method.sig.ident, &cx, false))
            }
            _ => None,
        };
        let Some(target) = target else {
            // Still check (and strip) the parameters: every problem is
            // reported at once, and the method compiles without the
            // helper attributes (`spec/Expansion.tla`, `HelpersStripped`).
            func::parse(&mut method.sig, marker.fallback_site(), &mut errors);
            continue;
        };
        let before = errors.is_empty();
        let mut local = Errors::default();
        let f = func::parse(&mut method.sig, target.site(), &mut local);
        if let Some(schema) = &cx.schema {
            check_sdl(&target, &f, schema, &method.sig.ident, &mut local);
        }
        let coord = target.coordinate(cx.schema.as_ref());
        if let Some(prev) = seen.get(&coord) {
            local.at(
                method.sig.ident.span(),
                format!("`{coord}` is already registered by `{prev}`"),
            );
        } else {
            seen.insert(coord, method.sig.ident.clone());
        }
        uses_self |= f.receiver;
        let ident = &f.ident;
        let stmt = registration(
            &target,
            &f,
            &cx,
            quote!(Self::#ident),
            &mut local,
            ret_span(&method.sig),
        );
        let ok = local.is_empty();
        if let Err(e) = local.finish() {
            errors.push(e);
        }
        if ok && before {
            stmts.push(stmt);
        }
    }
    let self_ty = &imp.self_ty;
    let krate = &cx.krate;
    let body = if errors.is_empty() {
        let this = if uses_self {
            quote!(let __artemis_this = ::std::sync::Arc::new(self);)
        } else {
            quote!(let _ = self;)
        };
        quote! {
            #this
            #(#stmts)*
            __artemis_builder
        }
    } else {
        // Keep `register` callable so the only errors are ours.
        quote!(let _ = self; __artemis_builder)
    };
    let errs = errors.to_compile_errors();
    quote! {
        #imp
        #[automatically_derived]
        impl #krate::Registration for #self_ty {
            fn register(self, __artemis_builder: #krate::ServerBuilder) -> #krate::ServerBuilder {
                #body
            }
        }
        #tracking
        #errs
    }
}

/// `#[query]` / `#[mutation]` / `#[resolver]` / `#[entity]` on a free
/// function: the function plus `register_<name>(builder) -> builder`.
pub(crate) fn function(marker: Marker, attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut errors = Errors::default();
    let Ok(mut item_fn) = syn::parse2::<ItemFn>(item.clone()) else {
        let e = syn::Error::new(
            first_span(&item),
            format!(
                "{} goes on a function (or on a method inside a #[resolvers] impl block)",
                marker.attr()
            ),
        );
        let mut out = item;
        out.extend(e.to_compile_error());
        return out;
    };
    let (args, args_ok) = match Args::parse_tokens(attr) {
        Ok(a) => (a, true),
        Err(e) => {
            errors.push(e);
            (Args::default(), false)
        }
    };
    // Arguments and data arrive as owned values by design.
    item_fn
        .attrs
        .push(syn::parse_quote!(#[allow(clippy::needless_pass_by_value)]));
    let loaded = load_schema(&args, item_fn.sig.ident.span(), &mut errors);
    let tracking = loaded.tracking();
    let cx = Context {
        krate: krate(&args),
        schema: loaded.schema,
        default_type: None,
    };
    let target = if args_ok {
        errors.take(target(marker, &args, &item_fn.sig.ident, &cx, true))
    } else {
        None
    };
    let ret = ret_span(&item_fn.sig);
    let mut stmt = TokenStream::new();
    if let Some(target) = target {
        let f = func::parse(&mut item_fn.sig, target.site(), &mut errors);
        if f.receiver {
            errors.at(
                item_fn.sig.ident.span(),
                "functions taking `self` must be in a #[resolvers] impl block",
            );
        }
        if let Some(schema) = &cx.schema {
            check_sdl(&target, &f, schema, &item_fn.sig.ident, &mut errors);
        }
        let ident = &f.ident;
        stmt = registration(&target, &f, &cx, quote!(#ident), &mut errors, ret);
    } else {
        // Still check (and strip) the parameters, so every problem is
        // reported at once and the function itself compiles.
        func::parse(&mut item_fn.sig, marker.fallback_site(), &mut errors);
    }
    let krate = &cx.krate;
    let vis = &item_fn.vis;
    let ident = &item_fn.sig.ident;
    let register = format_ident!("register_{}", ident.to_string().trim_start_matches("r#"));
    let doc = format!(
        "Registers [`{ident}`] on a `ServerBuilder` (generated by `{}`): pass it to `ServerBuilder::register`.",
        marker.attr()
    );
    let body = if errors.is_empty() {
        stmt
    } else {
        TokenStream::new()
    };
    let errs = errors.to_compile_errors();
    quote! {
        #item_fn
        #[doc = #doc]
        #vis fn #register(__artemis_builder: #krate::ServerBuilder) -> #krate::ServerBuilder {
            #body
            __artemis_builder
        }
        #tracking
        #errs
    }
}
