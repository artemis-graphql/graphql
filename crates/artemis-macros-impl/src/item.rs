//! `#[resolvers]` on impl blocks and `#[query]` / `#[mutation]` /
//! `#[subscription]` / `#[resolver]` / `#[entity]` on functions: targets, SDL checks and the
//! generated registration code.

use std::collections::HashMap;

use proc_macro2::{Delimiter, Group, Spacing, Span, TokenStream, TokenTree};
use quote::{ToTokens, TokenStreamExt, format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{Attribute, Generics, Ident, ImplItem, LitStr, Path, Signature, Token, Type, Visibility};

use crate::args::{Args, Positional};
use crate::check;
use crate::diag::Errors;
use crate::emit::{self, Callee, CratePath, lazy};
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
    /// `#[subscription]`: a subscribe resolver.
    Subscription,
    /// `#[resolver]`.
    Resolver,
    /// `#[entity]`.
    Entity,
}

impl Marker {
    fn from_ident(ident: &Ident) -> Option<Self> {
        if ident == "query" {
            Some(Self::Query)
        } else if ident == "mutation" {
            Some(Self::Mutation)
        } else if ident == "subscription" {
            Some(Self::Subscription)
        } else if ident == "resolver" {
            Some(Self::Resolver)
        } else if ident == "entity" {
            Some(Self::Entity)
        } else {
            None
        }
    }

    /// The site parameters are checked for when the target is unknown
    /// (its arguments are wrong): the most permissive one of the marker.
    const fn fallback_site(self) -> Site {
        match self {
            Self::Entity => Site::EntitySingle,
            Self::Subscription => Site::Subscription,
            Self::Query | Self::Mutation | Self::Resolver => Site::Resolver,
        }
    }

    const fn attr(self) -> &'static str {
        match self {
            Self::Query => "#[query]",
            Self::Mutation => "#[mutation]",
            Self::Subscription => "#[subscription]",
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
            Self::Root {
                root: Root::Subscription,
                ..
            } => Site::Subscription,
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
                        Root::Subscription => "Subscription".to_owned(),
                    });
                format!("{ty}.{field}")
            }
            Self::Field { ty, field, .. } => format!("{ty}.{field}"),
            Self::Entity { ty, .. } => format!("entity {ty}"),
        }
    }
}

/// Settings shared by every function of an expansion.
struct Context<'a> {
    krate: CratePath<'a>,
    schema: Option<Schema>,
    /// `#[resolvers(Type)]`.
    default_type: Option<Ident>,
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
    cx: &Context<'_>,
    free: bool,
) -> syn::Result<Target> {
    let what = marker.attr();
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
        Marker::Query | Marker::Mutation | Marker::Subscription => {
            let allowed: &[&str] = if free {
                &["name", "schema", "crate"]
            } else {
                &["name"]
            };
            args.check(what, allowed, 1)?;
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
            let root = match marker {
                Marker::Query => Root::Query,
                Marker::Mutation => Root::Mutation,
                _ => Root::Subscription,
            };
            Ok(Target::Root { root, field, span })
        }
        Marker::Resolver => {
            let allowed: &[&str] = if free {
                &["name", "schema", "crate"]
            } else {
                &["name"]
            };
            args.check(what, allowed, 1)?;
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
            let allowed: &[&str] = if free {
                &["loader", "loader_name", "schema", "crate"]
            } else {
                &["loader", "loader_name"]
            };
            args.check(what, allowed, 2)?;
            let loader = args.ty("loader").cloned().map(Box::new);
            let loader_name = args.str("loader_name")?;
            let mut sym_buf = [EntitySym::Other; 2];
            let sym_len = args.positional.len().min(2);
            for (slot, p) in sym_buf[..sym_len].iter_mut().zip(&args.positional) {
                *slot = EntitySym::of(p);
            }
            let syms = &sym_buf[..sym_len];
            let decided = decide_entity(
                syms,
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
            if index.subscription_root() == Some(ty.as_str()) {
                errors.at(
                    *ty_span,
                    format!(
                        "`{ty}` is the subscription root: its fields take a subscribe resolver \
                         returning a stream of events, not a field resolver; use \
                         `#[subscription]` (or `#[subscription(\"{field}\")]`) on a function \
                         returning the stream"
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
    for (p, name, span) in f.inputs() {
        let Some(arg) = field.args.iter().find(|a| a.name == name) else {
            let coord = target.coordinate(Some(schema));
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
            let coord = target.coordinate(Some(schema));
            errors.spanned(&p.ty, format!("argument `{name}` of `{coord}`: {e}"));
        }
    }
    if !f.takes_ctx() {
        for arg in field
            .args
            .iter()
            .filter(|a| a.is_required() && !f.inputs().any(|(_, n, _)| n == a.name))
        {
            let coord = target.coordinate(Some(schema));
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
    // Return type: a subscription's is its stream's events, when visible.
    let subscription = matches!(
        target,
        Target::Root {
            root: Root::Subscription,
            ..
        }
    );
    if subscription {
        check_events(target, f, field, schema, errors);
    } else if let Some(ty) = f.output.value_type()
        && let Err(e) = check::output(index, &field.ty, &Shape::of(ty))
    {
        let coord = target.coordinate(Some(schema));
        errors.spanned(ty, format!("`{coord}` returns `{}`: {e}", field.ty));
    }
}

/// A subscription's events against its field's type: the stream's item
/// (`impl Stream<Item = T>`, or `Result<T, E>` items) when the macro can see
/// it. A named stream type is left to rustc and the server.
fn check_events(
    target: &Target,
    f: &Func,
    field: &FieldInfo,
    schema: &Schema,
    errors: &mut Errors,
) {
    let Some(stream) = f.output.value_type() else {
        return;
    };
    let Some(item) = func::stream_item(stream) else {
        return;
    };
    let event = crate::types::unwrap_first_arg(item, "Result").unwrap_or(item);
    if let Err(e) = check::output(&schema.index, &field.ty, &Shape::of(event)) {
        let coord = target.coordinate(Some(schema));
        errors.spanned(
            event,
            format!("the events of `{coord}` are `{}`: {e}", field.ty),
        );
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

/// Extra validated metadata needed to emit a registration without
/// re-validating or building intermediate `TokenStream`s.
enum RegistrationPlan {
    Standard,
    Batch(func::BatchOutput),
    Loader {
        key: Box<Type>,
        returns_option: bool,
    },
}

/// Validate registration-specific constraints for `target` and `f` before
/// emitting tokens.
fn plan_registration(
    target: &Target,
    f: &Func,
    errors: &mut Errors,
    ret_span: Span,
) -> Option<RegistrationPlan> {
    match target {
        Target::Root {
            root: Root::Subscription,
            ..
        } if matches!(f.output, func::Output::Unit) => {
            errors.at(
                ret_span,
                "a #[subscription] function returns the subscription's source stream: \
                 `impl Stream<Item = T>` (or `Result<impl Stream<Item = T>, E>`), whose items \
                 are the events (`T`, or `Result<T, E>` to end with an error)",
            );
            None
        }
        Target::Root { .. } | Target::Field { .. } => Some(RegistrationPlan::Standard),
        Target::Entity { mode, .. } => match mode {
            EntityMode::Single => Some(RegistrationPlan::Standard),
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
                    return None;
                }
                let Some(out) = func::batch_output(f) else {
                    errors.at(ret_span, "a batch #[entity] function returns one value per key, in order: `Vec<T>` or `Result<Vec<T>, E>`");
                    return None;
                };
                Some(RegistrationPlan::Batch(out))
            }
            EntityMode::Loader { .. } => {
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
                        return None;
                    }
                };
                if f.is_async {
                    errors.at(f.ident.span(), "a dataloader-backed #[entity] function maps key fields to a loader key; it cannot be async");
                    return None;
                }
                Some(RegistrationPlan::Loader {
                    key: Box::new(key),
                    returns_option,
                })
            }
        },
    }
}

/// Emit `.method(...)` chained onto the builder expression directly into `out`.
/// When `f.receiver` is true, the closure argument is wrapped in
/// `{ let __artemis_this = Arc::clone(&__artemis_this); <closure> }` so every
/// registration chains cleanly without per-method `let __artemis_builder` bindings.
#[allow(clippy::too_many_lines)]
fn emit_registration_chain(
    target: &Target,
    f: &Func,
    plan: &RegistrationPlan,
    cx: &Context<'_>,
    callee: Callee<'_>,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    let type_name: &str = match target {
        Target::Root { .. } => "",
        Target::Field { ty, .. } | Target::Entity { ty, .. } => ty.as_str(),
    };
    let g = Gen {
        krate: cx.krate,
        callee,
        type_name,
        site: target.site(),
    };
    let emit_closure = |args: &mut TokenStream, emit_inner: &dyn Fn(&mut TokenStream)| {
        if f.receiver {
            emit::group(args, Delimiter::Brace, cs, |blk| {
                emit::ident(blk, "let", cs);
                emit::ident(blk, "__artemis_this", cs);
                emit::punct(blk, '=', Spacing::Alone, cs);
                emit::path(blk, &["std", "sync", "Arc", "clone"], cs);
                emit::group(blk, Delimiter::Parenthesis, cs, |a| {
                    emit::punct(a, '&', Spacing::Alone, cs);
                    emit::ident(a, "__artemis_this", cs);
                });
                emit::punct(blk, ';', Spacing::Alone, cs);
                emit_inner(blk);
            });
        } else {
            emit_inner(args);
        }
    };
    emit::punct(out, '.', Spacing::Alone, cs);
    match target {
        Target::Root { root, field, .. } => {
            let method = match (root, f.is_async) {
                (Root::Query, false) => "query",
                (Root::Query, true) => "try_query_async",
                (Root::Mutation, false) => "mutation",
                (Root::Mutation, true) => "try_mutation_async",
                (Root::Subscription, false) => "subscription",
                (Root::Subscription, true) => "try_subscription_async",
            };
            emit::ident(out, method, cs);
            emit::group(out, Delimiter::Parenthesis, cs, |args| {
                emit::str_lit(args, field, cs);
                emit::punct(args, ',', Spacing::Alone, cs);
                emit_closure(args, &|a| func::emit_resolver_closure(&g, f, a));
            });
        }
        Target::Field { ty, field, .. } => {
            emit::ident(
                out,
                if f.is_async {
                    "try_resolver_async"
                } else {
                    "resolver"
                },
                cs,
            );
            emit::group(out, Delimiter::Parenthesis, cs, |args| {
                emit::str_lit(args, ty, cs);
                emit::punct(args, ',', Spacing::Alone, cs);
                emit::str_lit(args, field, cs);
                emit::punct(args, ',', Spacing::Alone, cs);
                emit_closure(args, &|a| func::emit_resolver_closure(&g, f, a));
            });
        }
        Target::Entity { ty, mode, .. } => match (mode, plan) {
            (EntityMode::Single, _) => {
                emit::ident(
                    out,
                    if f.is_async {
                        "try_entity_fn_async"
                    } else {
                        "entity_fn"
                    },
                    cs,
                );
                emit::group(out, Delimiter::Parenthesis, cs, |args| {
                    emit::str_lit(args, ty, cs);
                    emit::punct(args, ',', Spacing::Alone, cs);
                    emit_closure(args, &|a| func::emit_entity_single_closure(&g, f, a));
                });
            }
            (EntityMode::Batch, RegistrationPlan::Batch(batch_out)) => {
                emit::ident(out, "entity_batch", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |args| {
                    emit::str_lit(args, ty, cs);
                    emit::punct(args, ',', Spacing::Alone, cs);
                    emit_closure(args, &|a| {
                        func::emit_entity_batch_closure(&g, f, *batch_out, a);
                    });
                });
            }
            (
                EntityMode::Loader { loader, name },
                RegistrationPlan::Loader {
                    key,
                    returns_option,
                },
            ) => {
                emit::ident(
                    out,
                    if name.is_some() {
                        "entity_loader_named"
                    } else {
                        "entity_loader"
                    },
                    cs,
                );
                emit::colon2(out, cs);
                emit::punct(out, '<', Spacing::Alone, cs);
                key.to_tokens(out);
                emit::punct(out, ',', Spacing::Alone, cs);
                loader.to_tokens(out);
                emit::punct(out, '>', Spacing::Alone, cs);
                emit::group(out, Delimiter::Parenthesis, cs, |args| {
                    emit::str_lit(args, ty, cs);
                    emit::punct(args, ',', Spacing::Alone, cs);
                    if let Some(n) = name {
                        n.to_tokens(args);
                        emit::punct(args, ',', Spacing::Alone, cs);
                    }
                    func::emit_entity_loader_closure(&g, f, *returns_option, args);
                });
            }
            _ => unreachable!("mismatched entity plan"),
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
        .and_then(|s| Marker::from_ident(&s.ident))
}

fn ret_span(sig: &syn::Signature) -> Span {
    match &sig.output {
        syn::ReturnType::Default => sig.ident.span(),
        syn::ReturnType::Type(_, t) => t.span(),
    }
}

/// Grab a `{ ... }` block as an unparsed `proc_macro2::Group` so the macro
/// never parses or re-tokenizes function bodies it only emits verbatim.
fn parse_braced_group(input: ParseStream<'_>) -> syn::Result<Group> {
    if !input.peek(syn::token::Brace) {
        return Err(input.error("expected `{`"));
    }
    input.step(|cursor| match cursor.token_tree() {
        Some((TokenTree::Group(g), rest)) if g.delimiter() == Delimiter::Brace => Ok((g, rest)),
        _ => Err(cursor.error("expected `{`")),
    })
}

/// Lightweight `ItemFn` that keeps the function body as a raw `{ ... }` group.
struct RawItemFn {
    attrs: Vec<Attribute>,
    vis: Visibility,
    sig: Signature,
    body: Group,
    add_allow_lint: bool,
}

impl Parse for RawItemFn {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let attrs = input.call(Attribute::parse_outer)?;
        let vis: Visibility = input.parse()?;
        let sig: Signature = input.parse()?;
        let body = parse_braced_group(input)?;
        Ok(Self {
            attrs,
            vis,
            sig,
            body,
            add_allow_lint: false,
        })
    }
}

impl ToTokens for RawItemFn {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        for attr in &self.attrs {
            attr.to_tokens(tokens);
        }
        if self.add_allow_lint {
            emit::allow_needless_pass_by_value(tokens);
        }
        self.vis.to_tokens(tokens);
        self.sig.to_tokens(tokens);
        tokens.append(TokenTree::Group(self.body.clone()));
    }
}

/// A method inside a `#[resolvers]` impl block whose body is kept unparsed.
struct RawImplFn {
    attrs: Vec<Attribute>,
    vis: Visibility,
    defaultness: Option<Token![default]>,
    sig: Signature,
    body: Group,
    add_allow_lint: bool,
}

impl ToTokens for RawImplFn {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        for attr in &self.attrs {
            attr.to_tokens(tokens);
        }
        if self.add_allow_lint {
            emit::allow_needless_pass_by_value(tokens);
        }
        self.vis.to_tokens(tokens);
        self.defaultness.to_tokens(tokens);
        self.sig.to_tokens(tokens);
        tokens.append(TokenTree::Group(self.body.clone()));
    }
}

// Nearly every item in a `#[resolvers]` block is a method; keeping `Fn` inline
// avoids a Box allocation per method while still boxing the rare `Other` case.
#[allow(clippy::large_enum_variant)]
enum RawImplItem {
    Fn(RawImplFn),
    Other(Box<ImplItem>),
}

impl ToTokens for RawImplItem {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        match self {
            Self::Fn(f) => f.to_tokens(tokens),
            Self::Other(item) => item.to_tokens(tokens),
        }
    }
}

/// Peek without allocating whether the next item in an `impl` block is a
/// method (`[attrs] [vis] [default] [const] [async] [unsafe] [extern ...] fn`).
fn peek_impl_fn(input: ParseStream<'_>) -> bool {
    let fork = input.fork();
    while fork.peek(Token![#]) {
        if fork.parse::<Token![#]>().is_err() || fork.parse::<TokenTree>().is_err() {
            return false;
        }
    }
    if fork.peek(Token![pub]) {
        let _ = fork.parse::<Token![pub]>();
        if fork.peek(syn::token::Paren) {
            let _ = fork.parse::<TokenTree>();
        }
    }
    let _ = fork.parse::<Option<Token![default]>>();
    let _ = fork.parse::<Option<Token![const]>>();
    let _ = fork.parse::<Option<Token![async]>>();
    let _ = fork.parse::<Option<Token![unsafe]>>();
    if fork.peek(Token![extern]) {
        let _ = fork.parse::<Token![extern]>();
        let _ = fork.parse::<Option<LitStr>>();
    }
    fork.peek(Token![fn])
}

/// Lightweight `ItemImpl` that keeps every method body as a raw `{ ... }` group.
struct RawItemImpl {
    attrs: Vec<Attribute>,
    defaultness: Option<Token![default]>,
    unsafety: Option<Token![unsafe]>,
    impl_token: Token![impl],
    generics: Generics,
    trait_: Option<(Option<Token![!]>, Path, Token![for])>,
    self_ty: Box<Type>,
    brace_token: syn::token::Brace,
    inner_attrs: Vec<Attribute>,
    items: Vec<RawImplItem>,
}

impl Parse for RawItemImpl {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let attrs = input.call(Attribute::parse_outer)?;
        let defaultness: Option<Token![default]> = input.parse()?;
        let unsafety: Option<Token![unsafe]> = input.parse()?;
        let impl_token: Token![impl] = input.parse()?;
        let mut generics: Generics = input.parse()?;
        let polarity = if input.peek(Token![!]) && !input.peek2(syn::token::Brace) {
            Some(input.parse::<Token![!]>()?)
        } else {
            None
        };
        let mut first_ty: Type = input.parse()?;
        let trait_ = if input.peek(Token![for]) {
            let for_token: Token![for] = input.parse()?;
            let Type::Path(tp) = first_ty else {
                return Err(syn::Error::new_spanned(first_ty, "expected trait path"));
            };
            if tp.qself.is_some() {
                return Err(syn::Error::new_spanned(tp, "expected trait path"));
            }
            first_ty = input.parse()?;
            Some((polarity, tp.path, for_token))
        } else {
            if let Some(bang) = polarity {
                return Err(syn::Error::new_spanned(bang, "expected `for` after `!`"));
            }
            None
        };
        generics.where_clause = input.parse()?;
        let content;
        let brace_token = syn::braced!(content in input);
        let inner_attrs = content.call(Attribute::parse_inner)?;
        let mut items = Vec::new();
        while !content.is_empty() {
            if peek_impl_fn(&content) {
                let fn_attrs = content.call(Attribute::parse_outer)?;
                let vis: Visibility = content.parse()?;
                let fn_default: Option<Token![default]> = content.parse()?;
                let sig: Signature = content.parse()?;
                let body = parse_braced_group(&content)?;
                items.push(RawImplItem::Fn(RawImplFn {
                    attrs: fn_attrs,
                    vis,
                    defaultness: fn_default,
                    sig,
                    body,
                    add_allow_lint: false,
                }));
            } else {
                items.push(RawImplItem::Other(Box::new(content.parse()?)));
            }
        }
        Ok(Self {
            attrs,
            defaultness,
            unsafety,
            impl_token,
            generics,
            trait_,
            self_ty: Box::new(first_ty),
            brace_token,
            inner_attrs,
            items,
        })
    }
}

impl ToTokens for RawItemImpl {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        for attr in &self.attrs {
            attr.to_tokens(tokens);
        }
        self.defaultness.to_tokens(tokens);
        self.unsafety.to_tokens(tokens);
        self.impl_token.to_tokens(tokens);
        self.generics.to_tokens(tokens);
        if let Some((polarity, path, for_token)) = &self.trait_ {
            polarity.to_tokens(tokens);
            path.to_tokens(tokens);
            for_token.to_tokens(tokens);
        }
        self.self_ty.to_tokens(tokens);
        self.generics.where_clause.to_tokens(tokens);
        self.brace_token.surround(tokens, |tokens| {
            for attr in &self.inner_attrs {
                attr.to_tokens(tokens);
            }
            for item in &self.items {
                item.to_tokens(tokens);
            }
        });
    }
}

/// `#[resolvers]` on an inherent impl block.
#[allow(clippy::too_many_lines)]
pub(crate) fn resolvers(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut errors = Errors::default();
    let Ok(mut imp) = syn::parse2::<RawItemImpl>(item.clone()) else {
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
    let cx = Context {
        krate: CratePath::from_args(&args),
        schema: loaded.schema.clone(),
        default_type,
    };
    let mut registered: Vec<(Target, Func, RegistrationPlan)> = Vec::with_capacity(imp.items.len());
    let mut uses_self = false;
    let mut seen: HashMap<String, Ident> = HashMap::with_capacity(imp.items.len());
    for item in &mut imp.items {
        let RawImplItem::Fn(method) = item else {
            continue;
        };
        let mut found = None;
        if !method.attrs.is_empty() {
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
        }
        let Some((marker, attr)) = found else {
            continue;
        };
        // Arguments and data arrive as owned values by design.
        method.add_allow_lint = true;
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
        let plan = plan_registration(&target, &f, &mut local, ret_span(&method.sig));
        let ok = local.is_empty();
        if let Err(e) = local.finish() {
            errors.push(e);
        }
        if ok
            && before
            && let Some(plan) = plan
        {
            registered.push((target, f, plan));
        }
    }
    let self_ty = &imp.self_ty;
    let krate = cx.krate;
    let body = lazy(|out| {
        let cs = Span::call_site();
        if errors.is_empty() {
            if uses_self {
                emit::ident(out, "let", cs);
                emit::ident(out, "__artemis_this", cs);
                emit::punct(out, '=', Spacing::Alone, cs);
                emit::path(out, &["std", "sync", "Arc", "new"], cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    emit::ident(a, "self", cs);
                });
                emit::punct(out, ';', Spacing::Alone, cs);
            } else {
                emit::ident(out, "let", cs);
                emit::ident(out, "_", cs);
                emit::punct(out, '=', Spacing::Alone, cs);
                emit::ident(out, "self", cs);
                emit::punct(out, ';', Spacing::Alone, cs);
            }
            emit::ident(out, "__artemis_builder", cs);
            for (target, f, plan) in &registered {
                emit_registration_chain(target, f, plan, &cx, Callee::Method(&f.ident), out);
            }
        } else {
            // Keep `register` callable so the only errors are ours.
            emit::ident(out, "let", cs);
            emit::ident(out, "_", cs);
            emit::punct(out, '=', Spacing::Alone, cs);
            emit::ident(out, "self", cs);
            emit::punct(out, ';', Spacing::Alone, cs);
            emit::ident(out, "__artemis_builder", cs);
        }
    });
    let tracking = lazy(|out| loaded.emit_tracking(out));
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
    let Ok(mut item_fn) = syn::parse2::<RawItemFn>(item.clone()) else {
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
    item_fn.add_allow_lint = true;
    let loaded = load_schema(&args, item_fn.sig.ident.span(), &mut errors);
    let cx = Context {
        krate: CratePath::from_args(&args),
        schema: loaded.schema.clone(),
        default_type: None,
    };
    let target = if args_ok {
        errors.take(target(marker, &args, &item_fn.sig.ident, &cx, true))
    } else {
        None
    };
    let ret = ret_span(&item_fn.sig);
    let mut registered: Option<(Target, Func, RegistrationPlan)> = None;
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
        if let Some(plan) = plan_registration(&target, &f, &mut errors, ret) {
            registered = Some((target, f, plan));
        }
    } else {
        // Still check (and strip) the parameters, so every problem is
        // reported at once and the function itself compiles.
        func::parse(&mut item_fn.sig, marker.fallback_site(), &mut errors);
    }
    let krate = cx.krate;
    let vis = &item_fn.vis;
    let ident = &item_fn.sig.ident;
    let register = format_ident!("register_{}", ident.to_string().trim_start_matches("r#"));
    let doc = format!(
        "Registers [`{ident}`] on a `ServerBuilder` (generated by `{}`): pass it to `ServerBuilder::register`.",
        marker.attr()
    );
    let body = lazy(|out| {
        let cs = Span::call_site();
        emit::ident(out, "__artemis_builder", cs);
        if errors.is_empty()
            && let Some((target, f, plan)) = &registered
        {
            emit_registration_chain(target, f, plan, &cx, Callee::Free(&f.ident), out);
        }
    });
    let tracking = lazy(|out| loaded.emit_tracking(out));
    let errs = errors.to_compile_errors();
    quote! {
        #item_fn
        #[doc = #doc]
        #vis fn #register(__artemis_builder: #krate::ServerBuilder) -> #krate::ServerBuilder {
            #body
        }
        #tracking
        #errs
    }
}
