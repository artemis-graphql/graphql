//! The model of an annotated function — its parameters' roles and its
//! return type — shared by resolvers, subscribe resolvers and entity
//! resolvers.
//!
//! Every parameter has one role, given by a helper attribute or inferred
//! from its type:
//!
//! | Parameter | Role | Extracted with |
//! |---|---|---|
//! | `name: T` (no attribute), `#[arg("gqlName")]` | GraphQL argument | `ctx.arg::<T>("name")` |
//! | `name: T` in `#[entity]`, `#[key("field")]` | representation field | `input_field::<T>(rep.fields(), ..)` |
//! | `#[data] x: &T` / `Option<&T>` / `Arc<T>` / `Option<Arc<T>>` / `T` / `Option<T>` | app or request data | `ctx.try_data` / `data` / `data_arc` / `.cloned()` |
//! | `#[local] x: &T` / `Option<&T>` / `Arc<T>` / `Option<Arc<T>>` / `T` / `Option<T>` | subtree local context | `ctx.try_local` / `local` / `local_arc` / `.cloned()` |
//! | `local: &LocalContext` / `LocalContext` (with or without `#[local]`) | the local context map | `ctx.local_context()` / `.clone()` |
//! | `x: DataLoader<K, L>`, `#[loader("name")]` | this request's dataloader | `ctx.loader::<K, L>()` |
//! | `#[parent] p: T`, `#[parent("field")] f: T` | the parent value / one of its fields | `T::from_value(ctx.parent())` / `ctx.parent_as` |
//! | `ctx: &Ctx<'_>` / `Ctx<'_>`, `ctx: EntityCtx<'_>` | the context itself | — |
//! | `rep: Representation`, `reps: Vec<Representation>` | the raw representation(s) | — |

use proc_macro2::{Delimiter, Spacing, Span, TokenStream};
use quote::{ToTokens, TokenStreamExt, format_ident, quote};
use syn::spanned::Spanned;
use syn::{FnArg, Ident, LitStr, Pat, ReturnType, Signature, Type};

use crate::args::Args;
use crate::diag::Errors;
use crate::emit::{self, Callee, CratePath, lazy};
use crate::names::to_camel_case;
use crate::types::{
    is_named, named_or_ref, unwrap_first_arg, unwrap_named, unwrap_pair, unwrap_ref,
};

/// Where a function is registered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Site {
    /// A field resolver (`#[query]`, `#[mutation]`, `#[resolver]`).
    Resolver,
    /// A subscribe resolver (`#[subscription]`): like a resolver, but there
    /// is no parent value.
    Subscription,
    /// An async-list resolver (`stream` on `#[query]`, `#[mutation]`,
    /// `#[resolver]`): like a resolver (with a parent value), returning a
    /// stream of the list's items.
    ListStream,
    /// `#[entity]`, one representation per call.
    EntitySingle,
    /// `#[entity(batch)]`.
    EntityBatch,
    /// `#[entity(loader = L)]`: maps key fields to a dataloader key.
    EntityLoader,
}

impl Site {
    const fn is_entity(self) -> bool {
        !matches!(self, Self::Resolver | Self::Subscription | Self::ListStream)
    }

    /// Whether the function returns a stream (of events or of items).
    const fn streams(self) -> bool {
        matches!(self, Self::Subscription | Self::ListStream)
    }

    const fn what(self) -> &'static str {
        match self {
            Self::Resolver => "a resolver",
            Self::Subscription => "a #[subscription] function",
            Self::ListStream => "an async-list resolver",
            Self::EntitySingle | Self::EntityBatch => "an #[entity] function",
            Self::EntityLoader => "a dataloader-backed #[entity] function",
        }
    }
}

impl Site {
    /// Whether the generated call passes a parameter of role `role` at
    /// this site (`Supplied` in `spec/Params.tla`). A dataloader-backed
    /// entity's key closure only receives the representation's key fields;
    /// a subscribe resolver has no parent value.
    pub(crate) const fn admits(self, role: &Role) -> bool {
        match self {
            Self::EntityLoader => matches!(role, Role::Input { .. }),
            Self::Subscription => !matches!(role, Role::Parent { .. }),
            Self::Resolver | Self::ListStream | Self::EntitySingle | Self::EntityBatch => true,
        }
    }
}

/// What a parameter does with the closure's context or representation(s)
/// in the generated call. `Ctx`, `Representation` and
/// `Vec<Representation>` are not `Copy`: a by-value parameter moves them
/// (`EntityCtx` is `Copy` and every extraction borrows, so neither counts).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Use {
    /// Neither.
    None,
    /// `ctx: Ctx<'_>`.
    MoveCtx,
    /// `ctx: &Ctx<'_>`.
    BorrowCtx,
    /// `rep: Representation` / `reps: Vec<Representation>`.
    MoveRep,
    /// `rep: &Representation`.
    BorrowRep,
}

impl Use {
    pub(crate) const fn of(role: &Role) -> Self {
        match role {
            Role::Ctx { by_ref: false } => Self::MoveCtx,
            Role::Ctx { by_ref: true } => Self::BorrowCtx,
            Role::Representation { by_ref: false } | Role::Representations => Self::MoveRep,
            Role::Representation { by_ref: true } => Self::BorrowRep,
            _ => Self::None,
        }
    }
}

/// How the parameters so far use one value (the context, or the
/// representation(s)).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) enum Taken {
    /// Not used.
    #[default]
    Unused,
    /// Borrowed (any number of times).
    Borrowed,
    /// Moved (once).
    Moved,
}

impl Taken {
    /// `Step` in `spec/Params.tla`: a value is moved only if unused, and
    /// used only if not moved.
    const fn step(self, moves: bool) -> Option<Self> {
        match (self, moves) {
            (Self::Unused, true) => Some(Self::Moved),
            (Self::Unused | Self::Borrowed, false) => Some(Self::Borrowed),
            (Self::Borrowed | Self::Moved, true) | (Self::Moved, false) => None,
        }
    }
}

/// The uses made so far by a function's parameters: the state of the
/// `MovedAtMostOnce` rule of `spec/Params.tla`, one step per parameter.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Uses {
    ctx: Taken,
    rep: Taken,
}

/// A parameter that would use a moved value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Conflict {
    /// The context is moved by one parameter and used by another.
    Ctx,
    /// The representation is moved by one parameter and used by another.
    Rep,
}

impl Uses {
    /// The next parameter's use.
    pub(crate) const fn take(self, u: Use) -> Result<Self, Conflict> {
        match u {
            Use::None => Ok(self),
            Use::MoveCtx | Use::BorrowCtx => match self.ctx.step(matches!(u, Use::MoveCtx)) {
                Some(ctx) => Ok(Self { ctx, ..self }),
                None => Err(Conflict::Ctx),
            },
            Use::MoveRep | Use::BorrowRep => match self.rep.step(matches!(u, Use::MoveRep)) {
                Some(rep) => Ok(Self { rep, ..self }),
                None => Err(Conflict::Rep),
            },
        }
    }
}

/// How injected data is taken.
#[derive(Clone)]
pub(crate) enum Data {
    Ref(Type),
    OptRef(Type),
    Arc(Type),
    OptArc(Type),
    Owned(Type),
    OptOwned(Type),
}

impl Data {
    const fn inner(&self) -> &Type {
        match self {
            Self::Ref(t)
            | Self::OptRef(t)
            | Self::Arc(t)
            | Self::OptArc(t)
            | Self::Owned(t)
            | Self::OptOwned(t) => t,
        }
    }
}

/// A parameter's role.
#[derive(Clone)]
pub(crate) enum Role {
    /// A GraphQL argument (resolvers) or representation field (entities).
    Input {
        name: String,
        span: Span,
        /// Named explicitly with `#[arg]` / `#[key]`.
        explicit: bool,
    },
    Ctx {
        by_ref: bool,
    },
    EntityCtx {
        by_ref: bool,
    },
    Representation {
        by_ref: bool,
    },
    Representations,
    Data(Box<Data>),
    Local(Box<Data>),
    LocalContext {
        by_ref: bool,
    },
    Loader {
        key: Box<Type>,
        loader: Box<Type>,
        name: Option<LitStr>,
    },
    Parent {
        field: Option<LitStr>,
    },
}

/// A parameter.
#[derive(Clone)]
pub(crate) struct Param {
    pub(crate) ty: Type,
    pub(crate) role: Role,
}

/// The return type.
#[derive(Clone)]
pub(crate) enum Output {
    /// No return type (`()`).
    Unit,
    /// `T`.
    Plain(Type),
    /// `Result<T, E>`: `T`.
    Result(Type),
}

impl Output {
    /// The success type (what the SDL type is checked against).
    pub(crate) const fn value_type(&self) -> Option<&Type> {
        match self {
            Self::Unit => None,
            Self::Plain(t) | Self::Result(t) => Some(t),
        }
    }
}

/// A parsed function.
#[derive(Clone)]
pub(crate) struct Func {
    pub(crate) ident: Ident,
    pub(crate) is_async: bool,
    pub(crate) receiver: bool,
    /// When `true`, `&self` is deserialized from `ctx.parent()` via `FromValue`
    /// (used by `artemis-code-first`'s `#[object(complex)]` on `SimpleObject`s).
    pub(crate) parent_receiver: bool,
    pub(crate) params: Vec<Param>,
    pub(crate) output: Output,
}

impl Func {
    /// Whether any parameter moves `Ctx` or `Representation` by value (in
    /// which case extractions must bind locals before the call so borrows of
    /// `ctx`/`rep` finish before the move).
    fn moves_ctx_or_rep(&self) -> bool {
        self.params
            .iter()
            .any(|p| matches!(Use::of(&p.role), Use::MoveCtx | Use::MoveRep))
    }

    /// Whether the function reads the context itself (and may read
    /// arguments the macro cannot see).
    pub(crate) fn takes_ctx(&self) -> bool {
        self.params
            .iter()
            .any(|p| matches!(p.role, Role::Ctx { .. }))
    }

    /// The `impl Stream` a field resolver returns (`#[query]` /
    /// `#[mutation]` / `#[resolver]` without `stream`): reported by
    /// `item::misplaced_stream`, which knows what the field is.
    pub(crate) fn misplaced_stream(&self) -> Option<&syn::TypeImplTrait> {
        match self.output.value_type() {
            Some(Type::ImplTrait(t)) if bounds_name(&t.bounds, "Stream") => Some(t),
            _ => None,
        }
    }

    /// The input (argument / representation field) parameters.
    pub(crate) fn inputs(&self) -> impl Iterator<Item = (&Param, &str, Span)> {
        self.params.iter().filter_map(|p| match &p.role {
            Role::Input { name, span, .. } => Some((p, name.as_str(), *span)),
            _ => None,
        })
    }
}

fn helper_name(attr: &syn::Attribute) -> Option<&'static str> {
    let path = attr.path();
    if path.segments.len() != 1 {
        return None;
    }
    let ident = &path.segments[0].ident;
    if ident == "arg" {
        Some("arg")
    } else if ident == "key" {
        Some("key")
    } else if ident == "data" {
        Some("data")
    } else if ident == "local" {
        Some("local")
    } else if ident == "loader" {
        Some("loader")
    } else if ident == "parent" {
        Some("parent")
    } else if ident == "ctx" {
        Some("ctx")
    } else {
        None
    }
}

/// Parse `sig` for `site`, removing the helper attributes from its
/// parameters (so the function can be emitted unchanged otherwise).
pub(crate) fn parse(sig: &mut Signature, site: Site, errors: &mut Errors) -> Func {
    if let Some(param) = sig
        .generics
        .params
        .iter()
        .find(|p| !matches!(p, syn::GenericParam::Lifetime(_)))
    {
        errors.spanned(
            param,
            format!(
                "{} cannot be generic: the macro must name every argument type",
                site.what()
            ),
        );
    }
    let mut receiver = false;
    let mut params = Vec::with_capacity(sig.inputs.len());
    let mut uses = Uses::default();
    for input in &mut sig.inputs {
        match input {
            FnArg::Receiver(r) => {
                if r.reference.is_none() || r.mutability.is_some() {
                    errors.spanned(
                        &*r,
                        "take `&self`: the value is shared by every request (registration \
                         moves it into an `Arc`)",
                    );
                }
                if site == Site::EntityLoader {
                    errors.spanned(
                        &*r,
                        "a dataloader-backed #[entity] function only maps key fields to a \
                         loader key; it cannot take `self`",
                    );
                }
                receiver = true;
            }
            FnArg::Typed(pt) => {
                let mut helper = None;
                if !pt.attrs.is_empty() {
                    let mut keep = Vec::with_capacity(pt.attrs.len());
                    for attr in pt.attrs.drain(..) {
                        match helper_name(&attr) {
                            Some(name) if helper.is_some() => {
                                errors.spanned(
                                    &attr,
                                    format!("`#[{name}]`: a parameter takes one role attribute"),
                                );
                            }
                            Some(name) => helper = Some((name, attr)),
                            None => keep.push(attr),
                        }
                    }
                    pt.attrs = keep;
                }
                let ident = match &*pt.pat {
                    Pat::Ident(p) if p.by_ref.is_none() && p.subpat.is_none() => p.ident.clone(),
                    other => {
                        errors.spanned(
                            other,
                            "use a plain identifier here: the macro derives the GraphQL name from it",
                        );
                        Ident::new("__artemis_unnamed", Span::call_site())
                    }
                };
                let Some(role) = role(
                    &ident,
                    &pt.ty,
                    helper,
                    site,
                    sig.asyncness.is_some(),
                    errors,
                ) else {
                    continue;
                };
                if !admit(site, &role, &pt.ty, &mut uses, errors) {
                    continue;
                }
                params.push(Param {
                    ty: (*pt.ty).clone(),
                    role,
                });
            }
        }
    }
    let output = output_of(&sig.output);
    check_impl_return(&output, site, errors);
    Func {
        ident: sig.ident.clone(),
        is_async: sig.asyncness.is_some(),
        receiver,
        parent_receiver: false,
        params,
        output,
    }
}

/// An `impl Trait` return: only a subscription or an async-list resolver
/// returns one (`impl Stream`); elsewhere an `async fn` replaces `impl
/// Future`, and a stream belongs to `#[subscription]` or `stream`.
fn check_impl_return(output: &Output, site: Site, errors: &mut Errors) {
    if let Some(Type::ImplTrait(t)) = output.value_type() {
        if site == Site::Resolver && bounds_name(&t.bounds, "Stream") {
            // `Func::misplaced_stream`: reported with what the field is
            // (a list field may stream; a subscription field takes
            // `#[subscription]`).
        } else if !site.streams() && bounds_name(&t.bounds, "Stream") {
            errors.spanned(
                t,
                format!(
                    "{} returns one value, not a stream: a stream of events is returned by a \
                 `#[subscription]` function, on a subscription root field",
                    site.what()
                ),
            );
        } else if !site.streams() || bounds_name(&t.bounds, "Future") {
            errors.spanned(t, "write an `async fn` instead of returning `impl Future`");
        }
    }
}

/// Whether one of `bounds` is a trait named `name` (by its last segment).
fn bounds_name<'a>(bounds: impl IntoIterator<Item = &'a syn::TypeParamBound>, name: &str) -> bool {
    bounds.into_iter().any(|b| match b {
        syn::TypeParamBound::Trait(t) => t.path.segments.last().is_some_and(|s| s.ident == name),
        _ => false,
    })
}

/// The item type of a subscription's stream type, when the macro can see
/// it: `impl Stream<Item = T>`, `dyn Stream<Item = T>` behind `Box` /
/// `Pin<Box<..>>`, or `BoxStream<'_, T>`. `None` for a named stream type
/// (only rustc knows its item).
pub(crate) fn stream_item(ty: &Type) -> Option<&Type> {
    match ty {
        Type::ImplTrait(t) => stream_bound_item(&t.bounds),
        Type::TraitObject(t) => stream_bound_item(&t.bounds),
        Type::Paren(p) => stream_item(&p.elem),
        Type::Group(g) => stream_item(&g.elem),
        Type::Path(p) => {
            let last = p.path.segments.last()?;
            let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
                return None;
            };
            let mut types = args.args.iter().filter_map(|a| match a {
                syn::GenericArgument::Type(t) => Some(t),
                _ => None,
            });
            if last.ident == "BoxStream" || last.ident == "LocalBoxStream" {
                types.next()
            } else if last.ident == "Box" || last.ident == "Pin" {
                types.next().and_then(stream_item)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `Item` of a `Stream<Item = T>` bound among `bounds`.
fn stream_bound_item(
    bounds: &syn::punctuated::Punctuated<syn::TypeParamBound, syn::Token![+]>,
) -> Option<&Type> {
    bounds.iter().find_map(|b| {
        let syn::TypeParamBound::Trait(t) = b else {
            return None;
        };
        let last = t.path.segments.last()?;
        if last.ident != "Stream" {
            return None;
        }
        let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
            return None;
        };
        args.args.iter().find_map(|a| match a {
            syn::GenericArgument::AssocType(at) if at.ident == "Item" => Some(&at.ty),
            _ => None,
        })
    })
}

/// The return type: `()`, `T` or `Result<T, E>`.
fn output_of(output: &ReturnType) -> Output {
    match output {
        ReturnType::Default => Output::Unit,
        ReturnType::Type(_, ty) => match unwrap_first_arg(ty, "Result") {
            Some(ok) => Output::Result(ok.clone()),
            None => Output::Plain((**ty).clone()),
        },
    }
}

/// Whether a classified parameter is kept: the site's call passes it
/// (`Site::admits`) and it does not conflict with the uses of the
/// parameters before it (`Uses::take`); else an error spanned on `ty`.
fn admit(site: Site, role: &Role, ty: &Type, uses: &mut Uses, errors: &mut Errors) -> bool {
    if !site.admits(role) {
        errors.spanned(
            ty,
            if site == Site::Subscription {
                "a subscribe resolver has no parent value (it runs on the subscription root); \
                 map each event with `ServerBuilder::subscription_event` instead"
            } else {
                "a dataloader-backed #[entity] function only takes key fields (the loader does \
                 the loading): move this parameter to a resolver"
            },
        );
        return false;
    }
    match uses.take(Use::of(role)) {
        Ok(next) => {
            *uses = next;
            true
        }
        Err(Conflict::Ctx) => {
            errors.spanned(
                ty,
                "the context is taken by another parameter: a function takes `Ctx<'_>` by \
                 value once, or `&Ctx<'_>` any number of times",
            );
            false
        }
        Err(Conflict::Rep) => {
            errors.spanned(
                ty,
                "the representation is taken by another parameter: a function takes it by \
                 value once, or by reference any number of times",
            );
            false
        }
    }
}

#[allow(clippy::too_many_lines, clippy::single_match_else)]
fn role(
    ident: &Ident,
    ty: &Type,
    helper: Option<(&'static str, syn::Attribute)>,
    site: Site,
    is_async: bool,
    errors: &mut Errors,
) -> Option<Role> {
    let borrow_hint = "async functions return a `'static` future, so they cannot borrow from \
                       the request context";
    if let Type::ImplTrait(_) = ty {
        errors.spanned(ty, "parameters cannot be `impl Trait`: name the type");
        return None;
    }
    if site == Site::EntityLoader && !matches!(helper.as_ref().map(|h| h.0), None | Some("key")) {
        let (name, attr) = helper.as_ref()?;
        errors.spanned(
            attr,
            format!(
                "`#[{name}]` is not available here: a dataloader-backed #[entity] function \
                 only takes key fields (the loader does the loading)"
            ),
        );
        return None;
    }
    let input = |name: Option<LitStr>, errors: &mut Errors| -> Option<Role> {
        if let Some(inner) = unwrap_ref(ty) {
            let owned = if is_named(inner, "str") {
                "String".to_owned()
            } else {
                inner.to_token_stream().to_string()
            };
            errors.spanned(
                ty,
                format!(
                    "{} are converted into owned values; take `{owned}`",
                    if site.is_entity() {
                        "representation fields"
                    } else {
                        "arguments"
                    }
                ),
            );
            return None;
        }
        let explicit = name.is_some();
        let (name, span) = match name {
            Some(n) => (n.value(), n.span()),
            None => (to_camel_case(&ident.to_string()), ident.span()),
        };
        Some(Role::Input {
            name,
            span,
            explicit,
        })
    };
    match helper {
        Some((kind, attr)) => {
            let args = errors.take(Args::from_attr(&attr))?;
            match kind {
                "arg" | "key" => {
                    let wrong = match (kind, site.is_entity()) {
                        ("arg", true) => {
                            Some("#[entity] functions take representation fields: use `#[key]`")
                        }
                        ("key", false) => {
                            Some("`#[key]` is for #[entity] functions; use `#[arg]` for arguments")
                        }
                        _ => None,
                    };
                    if let Some(msg) = wrong {
                        errors.spanned(&attr, msg);
                        return None;
                    }
                    let what = if kind == "arg" { "#[arg]" } else { "#[key]" };
                    let name = errors.take(args.name(what))?;
                    if site == Site::EntityBatch {
                        return batch_input(ident, ty, name, errors);
                    }
                    input(name, errors)
                }
                "data" => {
                    errors.take(args.check("#[data]", &[], 0))?;
                    let data = data_form(ty);
                    if is_async && matches!(data, Data::Ref(_) | Data::OptRef(_)) {
                        errors.spanned(
                            ty,
                            format!("{borrow_hint}: take `Arc<T>` or an owned `T: Clone` instead"),
                        );
                        return None;
                    }
                    Some(Role::Data(Box::new(data)))
                }
                "local" => {
                    errors.take(args.check("#[local]", &[], 0))?;
                    let data = data_form(ty);
                    if wraps_local_context(data.inner()) {
                        // `&Arc<LocalContext>`, `Option<&Arc<LocalContext>>`,
                        // `Option<Option<LocalContext>>`, ...: still a wrapped
                        // `LocalContext`, never a nested lookup.
                        errors.spanned(
                            ty,
                            "`LocalContext` is always available and cheap to clone; take \
                             `LocalContext` directly (not wrapped in `Option` or `Arc`)",
                        );
                        return None;
                    }
                    if is_named(data.inner(), "LocalContext") {
                        return match data {
                            Data::Owned(_) => Some(Role::LocalContext { by_ref: false }),
                            Data::Ref(_) => {
                                if is_async {
                                    errors.spanned(
                                        ty,
                                        format!("{borrow_hint}: take `LocalContext` by value"),
                                    );
                                    None
                                } else {
                                    Some(Role::LocalContext { by_ref: true })
                                }
                            }
                            Data::OptRef(_)
                            | Data::Arc(_)
                            | Data::OptArc(_)
                            | Data::OptOwned(_) => {
                                errors.spanned(
                                    ty,
                                    if is_async {
                                        "`LocalContext` is always available and cheap to clone; \
                                         take `LocalContext` directly (not wrapped in `Option` or \
                                         `Arc`)"
                                    } else {
                                        "`LocalContext` is always available and cheap to clone; \
                                         take `&LocalContext` or `LocalContext` directly (not \
                                         wrapped in `Option` or `Arc`)"
                                    },
                                );
                                None
                            }
                        };
                    }
                    if is_async && matches!(data, Data::Ref(_) | Data::OptRef(_)) {
                        errors.spanned(
                            ty,
                            format!("{borrow_hint}: take `Arc<T>` or an owned `T: Clone` instead"),
                        );
                        return None;
                    }
                    Some(Role::Local(Box::new(data)))
                }
                "loader" => {
                    let name = errors.take(args.name("#[loader]"))?;
                    loader(ty, name, errors)
                }
                "parent" => {
                    if site.is_entity() {
                        errors.spanned(&attr, "#[entity] functions have no parent value; use `#[key]` for representation fields");
                        return None;
                    }
                    let field = errors.take(args.name("#[parent]"))?;
                    if is_async && unwrap_ref(ty).is_some() {
                        errors.spanned(ty, format!("{borrow_hint}: take an owned value"));
                        return None;
                    }
                    Some(Role::Parent { field })
                }
                _ => {
                    errors.take(args.check("#[ctx]", &[], 0))?;
                    context(ty, site, is_async, errors).or_else(|| {
                        errors.spanned(
                            ty,
                            if site.is_entity() {
                                "`#[ctx]` parameters must be `EntityCtx<'_>`"
                            } else {
                                "`#[ctx]` parameters must be `&Ctx<'_>` or `Ctx<'_>`"
                            },
                        );
                        None
                    })
                }
            }
        }
        None => {
            if named_or_ref(ty, "Ctx").is_some() || named_or_ref(ty, "EntityCtx").is_some() {
                return context(ty, site, is_async, errors);
            }
            if let Some(by_ref) = named_or_ref(ty, "LocalContext") {
                if is_async && by_ref {
                    errors.spanned(ty, format!("{borrow_hint}: take `LocalContext` by value"));
                    return None;
                }
                return Some(Role::LocalContext { by_ref });
            }
            if is_named(ty, "DataLoader") {
                return loader(ty, None, errors);
            }
            if site.is_entity() {
                if let Some(by_ref) = named_or_ref(ty, "Representation") {
                    if site == Site::EntityBatch {
                        errors
                            .spanned(ty, "a batch #[entity] function takes `Vec<Representation>`");
                        return None;
                    }
                    if is_async && by_ref {
                        errors
                            .spanned(ty, format!("{borrow_hint}: take `Representation` by value"));
                        return None;
                    }
                    return Some(Role::Representation { by_ref });
                }
                if site == Site::EntityBatch {
                    if unwrap_named(ty, "Vec").is_some_and(|t| is_named(t, "Representation")) {
                        return Some(Role::Representations);
                    }
                    return batch_input(ident, ty, None, errors);
                }
            }
            input(None, errors)
        }
    }
}

/// The keys parameter of a batch entity function: `Vec<K>`.
fn batch_input(
    ident: &Ident,
    ty: &Type,
    name: Option<LitStr>,
    errors: &mut Errors,
) -> Option<Role> {
    if unwrap_named(ty, "Vec").is_none() {
        errors.spanned(
            ty,
            "a batch #[entity] function takes its keys as `Vec<K>`: `#[key(\"field\")] ids: \
             Vec<String>` for one field, or `Vec<K>` with `K: FromValue` built from each \
             whole representation",
        );
        return None;
    }
    let explicit = name.is_some();
    let (name, span) = match name {
        Some(n) => (n.value(), n.span()),
        None => (to_camel_case(&ident.to_string()), ident.span()),
    };
    Some(Role::Input {
        name,
        span,
        explicit,
    })
}

fn context(ty: &Type, site: Site, is_async: bool, errors: &mut Errors) -> Option<Role> {
    let (by_ref, entity) = match (named_or_ref(ty, "Ctx"), named_or_ref(ty, "EntityCtx")) {
        (Some(r), _) => (r, false),
        (_, Some(r)) => (r, true),
        _ => return None,
    };
    if entity != site.is_entity() {
        errors.spanned(
            ty,
            if entity {
                "resolvers receive `Ctx<'_>`; `EntityCtx` is for #[entity] functions"
            } else {
                "#[entity] functions receive `EntityCtx<'_>`; `Ctx` is for resolvers"
            },
        );
        return None;
    }
    if is_async {
        errors.spanned(
            ty,
            "async functions return a `'static` future, so they cannot take the context: \
             take what you need as parameters (`#[data] x: Arc<T>`, `DataLoader<K, L>`, \
             arguments)",
        );
        return None;
    }
    Some(if entity {
        Role::EntityCtx { by_ref }
    } else {
        Role::Ctx { by_ref }
    })
}

fn loader(ty: &Type, name: Option<LitStr>, errors: &mut Errors) -> Option<Role> {
    if let Some((key, loader)) = unwrap_pair(ty, "DataLoader") {
        Some(Role::Loader {
            key: Box::new(key.clone()),
            loader: Box::new(loader.clone()),
            name,
        })
    } else {
        errors.spanned(ty, "dataloader parameters must be `DataLoader<K, L>`");
        None
    }
}

/// Whether `ty` is `LocalContext` behind at least one `&`, `Option` or `Arc`.
fn wraps_local_context(ty: &Type) -> bool {
    let inner = unwrap_ref(ty)
        .or_else(|| unwrap_named(ty, "Option"))
        .or_else(|| unwrap_named(ty, "Arc"));
    inner.is_some_and(|t| is_named(t, "LocalContext") || wraps_local_context(t))
}

fn data_form(ty: &Type) -> Data {
    if let Some(inner) = unwrap_ref(ty) {
        return Data::Ref(inner.clone());
    }
    if let Some(inner) = unwrap_named(ty, "Option") {
        if let Some(t) = unwrap_ref(inner) {
            return Data::OptRef(t.clone());
        }
        if let Some(t) = unwrap_named(inner, "Arc") {
            return Data::OptArc(t.clone());
        }
        return Data::OptOwned(inner.clone());
    }
    if let Some(t) = unwrap_named(ty, "Arc") {
        return Data::Arc(t.clone());
    }
    Data::Owned(ty.clone())
}

// ---------------------------------------------------------------------------
// Code generation
// ---------------------------------------------------------------------------

/// What the generated closure works with.
pub(crate) struct Gen<'a> {
    /// Path of `artemis_server`.
    pub(crate) krate: CratePath<'a>,
    /// How to call the function (`name`, `Self::name`).
    pub(crate) callee: Callee<'a>,
    /// The GraphQL type (for entity representation errors).
    pub(crate) type_name: &'a str,
    /// What the function is registered as.
    pub(crate) site: Site,
}

#[derive(Clone, Copy)]
enum ParamKind {
    Direct,
    Local { fallible: bool },
}

fn param_kind(p: &Param) -> ParamKind {
    match &p.role {
        Role::Ctx { .. }
        | Role::EntityCtx { .. }
        | Role::Representation { .. }
        | Role::Representations => ParamKind::Direct,
        Role::Data(d) | Role::Local(d)
            if matches!(**d, Data::OptRef(_) | Data::OptArc(_) | Data::OptOwned(_)) =>
        {
            ParamKind::Local { fallible: false }
        }
        Role::LocalContext { .. } => ParamKind::Local { fallible: false },
        Role::Parent { field: None } if unwrap_ref(&p.ty).is_some() || is_named(&p.ty, "Value") => {
            ParamKind::Local { fallible: false }
        }
        _ => ParamKind::Local { fallible: true },
    }
}

const LOCAL_NAMES: [&str; 16] = [
    "__artemis_0",
    "__artemis_1",
    "__artemis_2",
    "__artemis_3",
    "__artemis_4",
    "__artemis_5",
    "__artemis_6",
    "__artemis_7",
    "__artemis_8",
    "__artemis_9",
    "__artemis_10",
    "__artemis_11",
    "__artemis_12",
    "__artemis_13",
    "__artemis_14",
    "__artemis_15",
];

fn emit_local(out: &mut TokenStream, i: usize, span: Span) {
    if let Some(&name) = LOCAL_NAMES.get(i) {
        emit::ident(out, name, span);
    } else {
        out.append(format_ident!("__artemis_{i}", span = span));
    }
}

/// Emit `method::<T>(args)` on `receiver` at `span`.
fn emit_method_turbo1(
    out: &mut TokenStream,
    receiver: &str,
    method: &str,
    ty: &Type,
    span: Span,
    args: impl FnOnce(&mut TokenStream),
) {
    emit::ident(out, receiver, span);
    emit::punct(out, '.', Spacing::Alone, span);
    emit::ident(out, method, span);
    emit::colon2(out, span);
    emit::punct(out, '<', Spacing::Alone, span);
    ty.to_tokens(out);
    emit::punct(out, '>', Spacing::Alone, span);
    emit::group(out, Delimiter::Parenthesis, span, args);
}

/// Emit `krate::input_field::<T>(rep.fields(), type_name, name)` at `span`.
fn emit_input_field(
    out: &mut TokenStream,
    krate: CratePath<'_>,
    ty: &Type,
    rep_ident: &str,
    type_name: &str,
    field_name: &str,
    span: Span,
) {
    krate.emit(out, span);
    emit::colon2(out, span);
    emit::ident(out, "input_field", span);
    emit::colon2(out, span);
    emit::punct(out, '<', Spacing::Alone, span);
    ty.to_tokens(out);
    emit::punct(out, '>', Spacing::Alone, span);
    emit::group(out, Delimiter::Parenthesis, span, |g| {
        emit::ident(g, rep_ident, span);
        emit::punct(g, '.', Spacing::Alone, span);
        emit::ident(g, "fields", span);
        emit::group(g, Delimiter::Parenthesis, span, |_| {});
        emit::punct(g, ',', Spacing::Alone, span);
        emit::str_lit(g, type_name, span);
        emit::punct(g, ',', Spacing::Alone, span);
        emit::str_lit(g, field_name, span);
    });
}

#[allow(clippy::too_many_lines)]
fn emit_extraction_expr(g: &Gen<'_>, p: &Param, ctx: &str, rep: &str, out: &mut TokenStream) {
    let krate = g.krate;
    let ty = &p.ty;
    let span = ty.span();
    let type_name = g.type_name;
    match &p.role {
        Role::Input { name, explicit, .. } => match (g.site, unwrap_named(ty, "Vec")) {
            (Site::EntityBatch, Some(k)) => {
                emit::ident(out, rep, span);
                emit::punct(out, '.', Spacing::Alone, span);
                emit::ident(out, if *explicit { "iter" } else { "into_iter" }, span);
                emit::group(out, Delimiter::Parenthesis, span, |_| {});
                emit::punct(out, '.', Spacing::Alone, span);
                emit::ident(out, "map", span);
                emit::group(out, Delimiter::Parenthesis, span, |g| {
                    emit::punct(g, '|', Spacing::Alone, span);
                    emit::ident(g, "__r", span);
                    emit::punct(g, '|', Spacing::Alone, span);
                    if *explicit {
                        emit_input_field(g, krate, k, "__r", type_name, name, span);
                    } else {
                        emit::punct(g, '<', Spacing::Alone, span);
                        k.to_tokens(g);
                        emit::ident(g, "as", span);
                        krate.emit(g, span);
                        emit::colon2(g, span);
                        emit::ident(g, "FromValue", span);
                        emit::punct(g, '>', Spacing::Alone, span);
                        emit::colon2(g, span);
                        emit::ident(g, "from_value", span);
                        emit::group(g, Delimiter::Parenthesis, span, |a| {
                            emit::punct(a, '&', Spacing::Alone, span);
                            emit::ident(a, "__r", span);
                            emit::punct(a, '.', Spacing::Alone, span);
                            emit::ident(a, "into_value", span);
                            emit::group(a, Delimiter::Parenthesis, span, |_| {});
                        });
                    }
                });
                emit::punct(out, '.', Spacing::Alone, span);
                emit::ident(out, "collect", span);
                emit::colon2(out, span);
                emit::punct(out, '<', Spacing::Alone, span);
                emit::path(out, &["core", "result", "Result"], span);
                emit::punct(out, '<', Spacing::Alone, span);
                emit::path(out, &["std", "vec", "Vec"], span);
                emit::punct(out, '<', Spacing::Alone, span);
                k.to_tokens(out);
                emit::punct(out, '>', Spacing::Alone, span);
                emit::punct(out, ',', Spacing::Alone, span);
                krate.emit(out, span);
                emit::colon2(out, span);
                emit::ident(out, "Error", span);
                emit::punct(out, '>', Spacing::Alone, span);
                emit::punct(out, '>', Spacing::Alone, span);
                emit::group(out, Delimiter::Parenthesis, span, |_| {});
            }
            (Site::EntitySingle | Site::EntityLoader, _) => {
                emit_input_field(out, krate, ty, rep, type_name, name, span);
            }
            _ => {
                emit_method_turbo1(out, ctx, "arg", ty, span, |a| {
                    emit::str_lit(a, name, span);
                });
            }
        },
        Role::Data(d) => match &**d {
            Data::Ref(t) => emit_method_turbo1(out, ctx, "try_data", t, span, |_| {}),
            Data::OptRef(t) => emit_method_turbo1(out, ctx, "data", t, span, |_| {}),
            Data::Arc(t) => emit_method_turbo1(out, ctx, "data_arc", t, span, |_| {}),
            Data::OptArc(t) => {
                emit_method_turbo1(out, ctx, "data_arc", t, span, |_| {});
                emit::punct(out, '.', Spacing::Alone, span);
                emit::ident(out, "ok", span);
                emit::group(out, Delimiter::Parenthesis, span, |_| {});
            }
            Data::Owned(t) => {
                let cs = Span::call_site();
                emit_method_turbo1(out, ctx, "try_data", t, span, |_| {});
                emit::punct(out, '.', Spacing::Alone, cs);
                emit::ident(out, "map", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    emit::path(a, &["core", "clone", "Clone", "clone"], cs);
                });
            }
            Data::OptOwned(t) => {
                emit_method_turbo1(out, ctx, "data", t, span, |_| {});
                emit::punct(out, '.', Spacing::Alone, span);
                emit::ident(out, "cloned", span);
                emit::group(out, Delimiter::Parenthesis, span, |_| {});
            }
        },
        Role::Local(d) => match &**d {
            Data::Ref(t) => emit_method_turbo1(out, ctx, "try_local", t, span, |_| {}),
            Data::OptRef(t) => emit_method_turbo1(out, ctx, "local", t, span, |_| {}),
            Data::Arc(t) => emit_method_turbo1(out, ctx, "local_arc", t, span, |_| {}),
            Data::OptArc(t) => {
                emit::ident(out, ctx, span);
                emit::punct(out, '.', Spacing::Alone, span);
                emit::ident(out, "local_context", span);
                emit::group(out, Delimiter::Parenthesis, span, |_| {});
                emit::punct(out, '.', Spacing::Alone, span);
                emit::ident(out, "get_arc", span);
                emit::colon2(out, span);
                emit::punct(out, '<', Spacing::Alone, span);
                t.to_tokens(out);
                emit::punct(out, '>', Spacing::Alone, span);
                emit::group(out, Delimiter::Parenthesis, span, |_| {});
            }
            Data::Owned(t) => {
                let cs = Span::call_site();
                emit_method_turbo1(out, ctx, "try_local", t, span, |_| {});
                emit::punct(out, '.', Spacing::Alone, cs);
                emit::ident(out, "map", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    emit::path(a, &["core", "clone", "Clone", "clone"], cs);
                });
            }
            Data::OptOwned(t) => {
                emit_method_turbo1(out, ctx, "local", t, span, |_| {});
                emit::punct(out, '.', Spacing::Alone, span);
                emit::ident(out, "cloned", span);
                emit::group(out, Delimiter::Parenthesis, span, |_| {});
            }
        },
        Role::LocalContext { by_ref } => {
            if *by_ref {
                emit::ident(out, ctx, span);
                emit::punct(out, '.', Spacing::Alone, span);
                emit::ident(out, "local_context", span);
                emit::group(out, Delimiter::Parenthesis, span, |_| {});
            } else {
                emit::path(out, &["core", "clone", "Clone", "clone"], span);
                emit::group(out, Delimiter::Parenthesis, span, |a| {
                    emit::ident(a, ctx, span);
                    emit::punct(a, '.', Spacing::Alone, span);
                    emit::ident(a, "local_context", span);
                    emit::group(a, Delimiter::Parenthesis, span, |_| {});
                });
            }
        }
        Role::Loader { key, loader, name } => {
            emit::ident(out, ctx, span);
            emit::punct(out, '.', Spacing::Alone, span);
            emit::ident(
                out,
                if name.is_some() {
                    "loader_named"
                } else {
                    "loader"
                },
                span,
            );
            emit::colon2(out, span);
            emit::punct(out, '<', Spacing::Alone, span);
            key.to_tokens(out);
            emit::punct(out, ',', Spacing::Alone, span);
            loader.to_tokens(out);
            emit::punct(out, '>', Spacing::Alone, span);
            emit::group(out, Delimiter::Parenthesis, span, |a| {
                if let Some(n) = name {
                    n.to_tokens(a);
                }
            });
        }
        Role::Parent { field: Some(f) } => {
            emit_method_turbo1(out, ctx, "parent_as", ty, span, |a| {
                f.to_tokens(a);
            });
        }
        Role::Parent { field: None } => {
            let cs = Span::call_site();
            if unwrap_ref(ty).is_some() {
                emit::ident(out, ctx, cs);
                emit::punct(out, '.', Spacing::Alone, cs);
                emit::ident(out, "parent", cs);
                emit::group(out, Delimiter::Parenthesis, cs, |_| {});
            } else if is_named(ty, "Value") {
                emit::path(out, &["core", "clone", "Clone", "clone"], cs);
                emit::group(out, Delimiter::Parenthesis, cs, |a| {
                    emit::ident(a, ctx, cs);
                    emit::punct(a, '.', Spacing::Alone, cs);
                    emit::ident(a, "parent", cs);
                    emit::group(a, Delimiter::Parenthesis, cs, |_| {});
                });
            } else {
                emit::punct(out, '<', Spacing::Alone, span);
                ty.to_tokens(out);
                emit::ident(out, "as", span);
                krate.emit(out, span);
                emit::colon2(out, span);
                emit::ident(out, "FromValue", span);
                emit::punct(out, '>', Spacing::Alone, span);
                emit::colon2(out, span);
                emit::ident(out, "from_value", span);
                emit::group(out, Delimiter::Parenthesis, span, |a| {
                    emit::ident(a, ctx, span);
                    emit::punct(a, '.', Spacing::Alone, span);
                    emit::ident(a, "parent", span);
                    emit::group(a, Delimiter::Parenthesis, span, |_| {});
                });
            }
        }
        Role::Ctx { .. }
        | Role::EntityCtx { .. }
        | Role::Representation { .. }
        | Role::Representations => unreachable!("direct parameter"),
    }
}

fn emit_pre(
    g: &Gen<'_>,
    f: &Func,
    ctx: &str,
    rep: &str,
    defer_errors: bool,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    if f.parent_receiver {
        let krate = g.krate;
        let ctx_id = Ident::new(ctx, cs);
        if defer_errors {
            out.extend(quote! {
                let __artemis_this = <Self as #krate::FromValue>::from_value(#ctx_id.parent());
            });
        } else {
            out.extend(quote! {
                let __artemis_this = <Self as #krate::FromValue>::from_value(#ctx_id.parent())?;
            });
        }
    }
    for (i, p) in f.params.iter().enumerate() {
        let ParamKind::Local { fallible } = param_kind(p) else {
            continue;
        };
        emit::ident(out, "let", cs);
        emit_local(out, i, cs);
        emit::punct(out, '=', Spacing::Alone, cs);
        emit_extraction_expr(g, p, ctx, rep, out);
        if fallible && !defer_errors {
            emit::punct(out, '?', Spacing::Alone, cs);
        }
        emit::punct(out, ';', Spacing::Alone, cs);
    }
}

fn emit_post(f: &Func, out: &mut TokenStream) {
    let cs = Span::call_site();
    if f.parent_receiver {
        out.extend(quote! {
            let __artemis_this = __artemis_this?;
        });
    }
    for (i, p) in f.params.iter().enumerate() {
        if matches!(param_kind(p), ParamKind::Local { fallible: true }) {
            emit::ident(out, "let", cs);
            emit_local(out, i, cs);
            emit::punct(out, '=', Spacing::Alone, cs);
            emit_local(out, i, cs);
            emit::punct(out, '?', Spacing::Alone, cs);
            emit::punct(out, ';', Spacing::Alone, cs);
        }
    }
}

fn emit_call(
    g: &Gen<'_>,
    f: &Func,
    ctx: &str,
    rep: &str,
    inline_extractions: bool,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    g.callee.to_tokens(out);
    emit::group(out, Delimiter::Parenthesis, cs, |args| {
        let mut first = true;
        if f.receiver || f.parent_receiver {
            emit::punct(args, '&', Spacing::Alone, cs);
            emit::ident(args, "__artemis_this", cs);
            first = false;
        }
        for (i, p) in f.params.iter().enumerate() {
            if !first {
                emit::punct(args, ',', Spacing::Alone, cs);
            }
            first = false;
            match &p.role {
                Role::Ctx { by_ref } | Role::EntityCtx { by_ref } => {
                    if *by_ref {
                        emit::punct(args, '&', Spacing::Alone, cs);
                    }
                    emit::ident(args, ctx, cs);
                }
                Role::Representation { by_ref } => {
                    if *by_ref {
                        emit::punct(args, '&', Spacing::Alone, cs);
                    }
                    emit::ident(args, rep, cs);
                }
                Role::Representations => emit::ident(args, rep, cs),
                _ if inline_extractions => {
                    emit_extraction_expr(g, p, ctx, rep, args);
                    if matches!(param_kind(p), ParamKind::Local { fallible: true }) {
                        emit::punct(args, '?', Spacing::Alone, cs);
                    }
                }
                _ => emit_local(args, i, cs),
            }
        }
    });
}

fn emit_this_clone(f: &Func, out: &mut TokenStream) {
    if f.receiver {
        let cs = Span::call_site();
        emit::ident(out, "let", cs);
        emit::ident(out, "__artemis_this", cs);
        emit::punct(out, '=', Spacing::Alone, cs);
        emit::path(out, &["std", "sync", "Arc", "clone"], cs);
        emit::group(out, Delimiter::Parenthesis, cs, |a| {
            emit::punct(a, '&', Spacing::Alone, cs);
            emit::ident(a, "__artemis_this", cs);
        });
        emit::punct(out, ';', Spacing::Alone, cs);
    }
}

/// Emit `Ok(<call>[.await])` or `<call>[.await].map_err(Error::from)`.
fn emit_wrapped_call(
    g: &Gen<'_>,
    f: &Func,
    ctx: &str,
    rep: &str,
    inline_extractions: bool,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    if let Output::Result(_) = f.output {
        emit_call(g, f, ctx, rep, inline_extractions, out);
        if f.is_async {
            emit::punct(out, '.', Spacing::Alone, cs);
            emit::ident(out, "await", cs);
        }
        emit::punct(out, '.', Spacing::Alone, cs);
        emit::ident(out, "map_err", cs);
        emit::group(out, Delimiter::Parenthesis, cs, |a| {
            g.krate.emit(a, cs);
            emit::colon2(a, cs);
            emit::ident(a, "Error", cs);
            emit::colon2(a, cs);
            emit::ident(a, "from", cs);
        });
    } else {
        emit::path(out, &["core", "result", "Result", "Ok"], cs);
        emit::group(out, Delimiter::Parenthesis, cs, |a| {
            emit_call(g, f, ctx, rep, inline_extractions, a);
            if f.is_async {
                emit::punct(a, '.', Spacing::Alone, cs);
                emit::ident(a, "await", cs);
            }
        });
    }
}

/// Emit the body of a resolver or single-entity closure (sync or `try_*_async`).
fn emit_closure_body(g: &Gen<'_>, f: &Func, ctx: &str, rep: &str, body: &mut TokenStream) {
    let cs = Span::call_site();
    let direct_try_async =
        f.is_async && !f.receiver && !f.parent_receiver && matches!(f.output, Output::Result(_));
    let inline = (!f.is_async || direct_try_async) && !f.moves_ctx_or_rep() && !f.parent_receiver;
    if !inline {
        emit_pre(g, f, ctx, rep, false, body);
    }
    if !f.is_async {
        emit_wrapped_call(g, f, ctx, rep, inline, body);
        return;
    }
    emit_this_clone(f, body);
    emit::path(body, &["core", "result", "Result", "Ok"], cs);
    emit::group(body, Delimiter::Parenthesis, cs, |ok| {
        if direct_try_async {
            // Return the async fn's future directly — no outer `async move`
            // state machine and no nested future allocation overhead.
            emit_call(g, f, ctx, rep, inline, ok);
        } else {
            emit::ident(ok, "async", cs);
            emit::ident(ok, "move", cs);
            emit::group(ok, Delimiter::Brace, cs, |fut| {
                if matches!(f.output, Output::Result(_)) {
                    emit_call(g, f, ctx, rep, false, fut);
                    emit::punct(fut, '.', Spacing::Alone, cs);
                    emit::ident(fut, "await", cs);
                } else {
                    emit::path(fut, &["core", "result", "Result"], cs);
                    emit::colon2(fut, cs);
                    emit::punct(fut, '<', Spacing::Alone, cs);
                    emit::ident(fut, "_", cs);
                    emit::punct(fut, ',', Spacing::Alone, cs);
                    g.krate.emit(fut, cs);
                    emit::colon2(fut, cs);
                    emit::ident(fut, "Error", cs);
                    emit::punct(fut, '>', Spacing::Alone, cs);
                    emit::colon2(fut, cs);
                    emit::ident(fut, "Ok", cs);
                    emit::group(fut, Delimiter::Parenthesis, cs, |a| {
                        emit_call(g, f, ctx, rep, false, a);
                        emit::punct(a, '.', Spacing::Alone, cs);
                        emit::ident(a, "await", cs);
                    });
                }
            });
        }
    });
}

/// Emit the resolver closure for `ServerBuilder::{resolver, query, mutation}`
/// (sync) or their `try_*_async` variants directly into `out`.
pub(crate) fn emit_resolver_closure(g: &Gen<'_>, f: &Func, out: &mut TokenStream) {
    let cs = Span::call_site();
    let ctx = "__artemis_ctx";
    let rep = "__artemis_none";
    emit::ident(out, "move", cs);
    emit::punct(out, '|', Spacing::Alone, cs);
    emit::ident(out, ctx, cs);
    emit::punct(out, ':', Spacing::Alone, cs);
    g.krate.emit(out, cs);
    emit::colon2(out, cs);
    emit::ident(out, "Ctx", cs);
    emit::punct(out, '<', Spacing::Alone, cs);
    emit::punct(out, '\'', Spacing::Joint, cs);
    emit::ident(out, "_", cs);
    emit::punct(out, '>', Spacing::Alone, cs);
    emit::punct(out, '|', Spacing::Alone, cs);
    emit::group(out, Delimiter::Brace, cs, |body| {
        emit_closure_body(g, f, ctx, rep, body);
    });
}

/// Emit the closure for `ServerBuilder::list_stream_async`, which takes the
/// setup future itself (no `Result` around it): extraction errors are
/// raised inside the future, before the function is awaited.
pub(crate) fn emit_list_stream_async_closure(g: &Gen<'_>, f: &Func, out: &mut TokenStream) {
    let krate = g.krate;
    let ctx = "__artemis_ctx";
    let rep = "__artemis_none";
    let pre = lazy(|t| emit_pre(g, f, ctx, rep, true, t));
    let post = lazy(|t| emit_post(f, t));
    let this = lazy(|t| emit_this_clone(f, t));
    let call = lazy(|t| {
        let cs = Span::call_site();
        if matches!(f.output, Output::Result(_)) {
            emit_call(g, f, ctx, rep, false, t);
            emit::punct(t, '.', Spacing::Alone, cs);
            emit::ident(t, "await", cs);
            emit::punct(t, '.', Spacing::Alone, cs);
            emit::ident(t, "map_err", cs);
            emit::group(t, Delimiter::Parenthesis, cs, |a| {
                krate.emit(a, cs);
                emit::colon2(a, cs);
                emit::ident(a, "Error", cs);
                emit::colon2(a, cs);
                emit::ident(a, "from", cs);
            });
        } else {
            t.extend(quote!(::core::result::Result::<_, #krate::Error>::Ok));
            emit::group(t, Delimiter::Parenthesis, cs, |a| {
                emit_call(g, f, ctx, rep, false, a);
                emit::punct(a, '.', Spacing::Alone, cs);
                emit::ident(a, "await", cs);
            });
        }
    });
    out.extend(quote! {
        move |__artemis_ctx: #krate::Ctx<'_>| {
            #pre
            #this
            async move {
                #post
                #call
            }
        }
    });
}

/// Emit the closure for `ServerBuilder::entity_fn` / `try_entity_fn_async`.
pub(crate) fn emit_entity_single_closure(g: &Gen<'_>, f: &Func, out: &mut TokenStream) {
    let cs = Span::call_site();
    let ctx = "__artemis_ctx";
    let rep = "__artemis_rep";
    emit::ident(out, "move", cs);
    emit::punct(out, '|', Spacing::Alone, cs);
    emit::ident(out, ctx, cs);
    emit::punct(out, ':', Spacing::Alone, cs);
    g.krate.emit(out, cs);
    emit::colon2(out, cs);
    emit::ident(out, "EntityCtx", cs);
    emit::punct(out, '<', Spacing::Alone, cs);
    emit::punct(out, '\'', Spacing::Joint, cs);
    emit::ident(out, "_", cs);
    emit::punct(out, '>', Spacing::Alone, cs);
    emit::punct(out, ',', Spacing::Alone, cs);
    emit::ident(out, rep, cs);
    emit::punct(out, ':', Spacing::Alone, cs);
    g.krate.emit(out, cs);
    emit::colon2(out, cs);
    emit::ident(out, "Representation", cs);
    emit::punct(out, '|', Spacing::Alone, cs);
    emit::group(out, Delimiter::Brace, cs, |body| {
        emit_closure_body(g, f, ctx, rep, body);
    });
}

/// How a batch entity function's output maps to per-representation
/// results.
#[derive(Clone, Copy)]
pub(crate) struct BatchOutput {
    /// `Result<Vec<_>, E>` rather than `Vec<_>`.
    pub(crate) outer_result: bool,
    /// `Vec<Result<T, E>>` rather than `Vec<T>`.
    pub(crate) item_result: bool,
}

/// Analyse a batch entity function's return type.
pub(crate) fn batch_output(f: &Func) -> Option<BatchOutput> {
    let (outer_result, ty) = match &f.output {
        Output::Result(t) => (true, t),
        Output::Plain(t) => (false, t),
        Output::Unit => return None,
    };
    let item = unwrap_named(ty, "Vec")?;
    Some(BatchOutput {
        outer_result,
        item_result: is_named(item, "Result"),
    })
}

/// Emit the closure for `ServerBuilder::entity_batch`.
pub(crate) fn emit_entity_batch_closure(
    g: &Gen<'_>,
    f: &Func,
    out_kind: BatchOutput,
    out: &mut TokenStream,
) {
    let krate = g.krate;
    let ctx = "__artemis_ctx";
    let reps = "__artemis_reps";
    let pre = lazy(|t| emit_pre(g, f, ctx, reps, f.is_async, t));
    let post = lazy(|t| emit_post(f, t));
    let this = lazy(|t| emit_this_clone(f, t));
    let body_tail = lazy(|t| {
        let cs = Span::call_site();
        emit::ident(t, "let", cs);
        emit::ident(t, "__artemis_out", cs);
        emit::punct(t, '=', Spacing::Alone, cs);
        emit_call(g, f, ctx, reps, false, t);
        if f.is_async {
            emit::punct(t, '.', Spacing::Alone, cs);
            emit::ident(t, "await", cs);
        }
        if out_kind.outer_result {
            emit::punct(t, '.', Spacing::Alone, cs);
            emit::ident(t, "map_err", cs);
            emit::group(t, Delimiter::Parenthesis, cs, |a| {
                krate.emit(a, cs);
                emit::colon2(a, cs);
                emit::ident(a, "Error", cs);
                emit::colon2(a, cs);
                emit::ident(a, "from", cs);
            });
            emit::punct(t, '?', Spacing::Alone, cs);
        }
        emit::punct(t, ';', Spacing::Alone, cs);
        emit::path(t, &["core", "result", "Result", "Ok"], cs);
        emit::group(t, Delimiter::Parenthesis, cs, |ok| {
            emit::ident(ok, "__artemis_out", cs);
            emit::punct(ok, '.', Spacing::Alone, cs);
            emit::ident(ok, "into_iter", cs);
            emit::group(ok, Delimiter::Parenthesis, cs, |_| {});
            emit::punct(ok, '.', Spacing::Alone, cs);
            emit::ident(ok, "map", cs);
            emit::group(ok, Delimiter::Parenthesis, cs, |m| {
                if out_kind.item_result {
                    emit::punct(m, '|', Spacing::Alone, cs);
                    emit::ident(m, "__r", cs);
                    emit::punct(m, '|', Spacing::Alone, cs);
                    emit::ident(m, "__r", cs);
                    emit::punct(m, '.', Spacing::Alone, cs);
                    emit::ident(m, "map_err", cs);
                    emit::group(m, Delimiter::Parenthesis, cs, |a| {
                        krate.emit(a, cs);
                        emit::colon2(a, cs);
                        emit::ident(a, "Error", cs);
                        emit::colon2(a, cs);
                        emit::ident(a, "from", cs);
                    });
                } else {
                    emit::path(m, &["core", "result", "Result", "Ok"], cs);
                }
            });
            emit::punct(ok, '.', Spacing::Alone, cs);
            emit::ident(ok, "collect", cs);
            emit::group(ok, Delimiter::Parenthesis, cs, |_| {});
        });
    });
    if f.is_async {
        out.extend(quote! {
            move |__artemis_ctx: #krate::EntityCtx<'_>, __artemis_reps: ::std::vec::Vec<#krate::Representation>| {
                #pre
                #this
                async move {
                    #post
                    #body_tail
                }
            }
        });
    } else {
        out.extend(quote! {
            move |__artemis_ctx: #krate::EntityCtx<'_>, __artemis_reps: ::std::vec::Vec<#krate::Representation>| {
                let __artemis_result = (|| -> #krate::Result<::std::vec::Vec<#krate::Result<_>>> {
                    #pre
                    #body_tail
                })();
                ::core::future::ready(__artemis_result)
            }
        });
    }
}

/// Emit the key closure for `ServerBuilder::entity_loader`: key fields → the
/// loader key (`None` when a field is missing or malformed).
pub(crate) fn emit_entity_loader_closure(
    g: &Gen<'_>,
    f: &Func,
    returns_option: bool,
    out: &mut TokenStream,
) {
    let cs = Span::call_site();
    let rep = "__artemis_rep";
    emit::ident(out, "move", cs);
    emit::punct(out, '|', Spacing::Alone, cs);
    emit::ident(out, rep, cs);
    emit::punct(out, ':', Spacing::Alone, cs);
    emit::punct(out, '&', Spacing::Alone, cs);
    g.krate.emit(out, cs);
    emit::colon2(out, cs);
    emit::ident(out, "Representation", cs);
    emit::punct(out, '|', Spacing::Alone, cs);
    emit::group(out, Delimiter::Brace, cs, |body| {
        let emit_call_inner = |target: &mut TokenStream| {
            g.callee.to_tokens(target);
            emit::group(target, Delimiter::Parenthesis, cs, |args| {
                let mut first = true;
                for p in &f.params {
                    if let Role::Input { name, .. } = &p.role {
                        if !first {
                            emit::punct(args, ',', Spacing::Alone, cs);
                        }
                        first = false;
                        let span = p.ty.span();
                        emit_input_field(args, g.krate, &p.ty, rep, g.type_name, name, span);
                        emit::punct(args, '.', Spacing::Alone, span);
                        emit::ident(args, "ok", span);
                        emit::group(args, Delimiter::Parenthesis, span, |_| {});
                        emit::punct(args, '?', Spacing::Alone, span);
                    }
                }
            });
        };
        if returns_option {
            emit_call_inner(body);
        } else {
            emit::path(body, &["core", "option", "Option", "Some"], cs);
            emit::group(body, Delimiter::Parenthesis, cs, emit_call_inner);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    fn parse_fn(site: Site, mut f: syn::ItemFn) -> (Func, syn::ItemFn, Errors) {
        let mut errors = Errors::default();
        let func = parse(&mut f.sig, site, &mut errors);
        (func, f, errors)
    }

    fn err(site: Site, f: syn::ItemFn) -> String {
        let (_, _, errors) = parse_fn(site, f);
        errors
            .finish()
            .expect_err("expected parameter error")
            .to_string()
    }

    #[test]
    fn local_context_wrapped_under_local_attr_is_rejected() {
        for (site, f) in [
            (
                Site::Resolver,
                parse_quote! { fn f(#[local] x: Option<&LocalContext>) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { fn f(#[local] x: Option<LocalContext>) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { fn f(#[local] x: Arc<LocalContext>) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { fn f(#[local] x: Option<Arc<LocalContext>>) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { async fn f(#[local] x: Option<&LocalContext>) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { async fn f(#[local] x: Option<LocalContext>) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { async fn f(#[local] x: Arc<LocalContext>) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { async fn f(#[local] x: Option<Arc<LocalContext>>) {} },
            ),
            (
                Site::EntitySingle,
                parse_quote! { fn f(#[local] x: Arc<LocalContext>, id: String) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { fn f(#[local] x: &Arc<LocalContext>) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { fn f(#[local] x: Option<&Arc<LocalContext>>) {} },
            ),
            (
                Site::Resolver,
                parse_quote! { fn f(#[local] x: Option<Option<LocalContext>>) {} },
            ),
        ] {
            let msg = err(site, f);
            assert!(
                msg.contains("LocalContext") && !msg.contains("take `Arc<T>`"),
                "unexpected diagnostic: {msg}"
            );
        }
    }

    #[test]
    fn local_and_local_context_diagnostics() {
        let e = err(
            Site::Resolver,
            parse_quote! { async fn f(#[local] x: &Tenant) {} },
        );
        assert!(e.contains("take `Arc<T>`"), "{e}");

        let e = err(
            Site::Resolver,
            parse_quote! { async fn f(#[local] x: Option<&Tenant>) {} },
        );
        assert!(e.contains("take `Arc<T>`"), "{e}");

        let e = err(
            Site::Resolver,
            parse_quote! { async fn f(x: &LocalContext) {} },
        );
        assert!(e.contains("take `LocalContext` by value"), "{e}");

        let e = err(
            Site::Resolver,
            parse_quote! { async fn f(#[local] x: &LocalContext) {} },
        );
        assert!(e.contains("take `LocalContext` by value"), "{e}");

        let e = err(
            Site::Resolver,
            parse_quote! { fn f(#[local("tenant")] x: &Tenant) {} },
        );
        assert!(e.contains("unexpected argument for #[local]"), "{e}");

        // Duplicate helper attributes are rejected and both stripped.
        for f in [
            parse_quote! { fn f(#[local] #[data] x: &Tenant) {} },
            parse_quote! { fn f(#[data] #[local] x: &Tenant) {} },
            parse_quote! { fn f(#[local] #[local] x: &Tenant) {} },
            parse_quote! { fn f(#[arg] #[local] x: String) {} },
        ] {
            let (_, stripped, errors) = parse_fn(Site::Resolver, f);
            let msg = errors.finish().unwrap_err().to_string();
            assert!(msg.contains("one role attribute"), "{msg}");
            assert!(stripped.sig.inputs.iter().all(|i| match i {
                FnArg::Typed(t) => t.attrs.is_empty(),
                FnArg::Receiver(_) => true,
            }));
        }

        // EntityLoader rejects both #[local] and bare LocalContext / &LocalContext.
        let e = err(
            Site::EntityLoader,
            parse_quote! { fn f(#[local] t: &Tenant, id: String) -> String { id } },
        );
        assert!(e.contains("`#[local]` is not available here"), "{e}");

        let e = err(
            Site::EntityLoader,
            parse_quote! { fn f(lc: LocalContext, id: String) -> String { id } },
        );
        assert!(e.contains("only takes key fields"), "{e}");

        let e = err(
            Site::EntityLoader,
            parse_quote! { fn f(lc: &LocalContext, id: String) -> String { id } },
        );
        assert!(e.contains("only takes key fields"), "{e}");

        // Subscription admits #[local] and LocalContext (async; sync is
        // covered by the model-agreement tests).
        let (func, _, errors) = parse_fn(
            Site::Subscription,
            parse_quote! {
                async fn f(#[local] t: Arc<Tenant>, lc: LocalContext) -> impl Stream<Item = i32> {
                    todo!()
                }
            },
        );
        assert!(errors.is_empty());
        assert_eq!(func.params.len(), 2);
        assert!(matches!(func.params[0].role, Role::Local(_)));
        assert!(matches!(
            func.params[1].role,
            Role::LocalContext { by_ref: false }
        ));
    }

    // -----------------------------------------------------------------------
    // Model-agreement tests pinning `spec/Params.tla`
    // -----------------------------------------------------------------------

    const SITES: [(&str, Site); 6] = [
        ("resolver", Site::Resolver),
        ("subscription", Site::Subscription),
        ("stream", Site::ListStream),
        ("single", Site::EntitySingle),
        ("batch", Site::EntityBatch),
        ("loader", Site::EntityLoader),
    ];

    const HELPERS: [&str; 8] = [
        "none", "arg", "key", "data", "local", "loader", "parent", "ctx",
    ];

    const TYPES: [&str; 15] = [
        "CtxV",
        "CtxR",
        "ECtx",
        "RepV",
        "RepR",
        "VecRep",
        "DL",
        "VecK",
        "Plain",
        "RefPlain",
        "OptRefPlain",
        "LCtxV",
        "LCtxR",
        "OptLCtxR",
        "ArcLCtx",
    ];

    fn is_ref(t: &str) -> bool {
        matches!(t, "CtxR" | "RepR" | "RefPlain" | "LCtxR")
    }

    fn is_data_ref(t: &str) -> bool {
        is_ref(t) || matches!(t, "OptRefPlain" | "OptLCtxR")
    }

    fn is_wrapped_lctx(t: &str) -> bool {
        matches!(t, "OptLCtxR" | "ArcLCtx")
    }

    fn is_entity_site(s: &str) -> bool {
        !matches!(s, "resolver" | "subscription" | "stream")
    }

    /// `Classify` in `spec/Params.tla`, transcribed.
    fn model_classify(s: &str, is_async: bool, h: &str, t: &str) -> &'static str {
        let context = |s: &str, a: bool, t: &str| match t {
            "CtxV" if !is_entity_site(s) && !a => "CtxV",
            "CtxR" if !is_entity_site(s) && !a => "CtxR",
            "ECtx" if is_entity_site(s) && !a => "ECtx",
            _ => "err",
        };
        let input = |t: &str| if is_ref(t) { "err" } else { "Input" };
        let batch_input = |t: &str| {
            if matches!(t, "VecK" | "VecRep") {
                "Input"
            } else {
                "err"
            }
        };
        if s == "loader" && !matches!(h, "none" | "key") {
            return "err";
        }
        match h {
            "arg" | "key" => {
                if (h == "arg" && is_entity_site(s)) || (h == "key" && !is_entity_site(s)) {
                    "err"
                } else if s == "batch" {
                    batch_input(t)
                } else {
                    input(t)
                }
            }
            "data" => {
                if is_async && is_data_ref(t) {
                    "err"
                } else if is_data_ref(t) {
                    "DataRef"
                } else {
                    "DataOwned"
                }
            }
            "local" => match t {
                "LCtxV" => "LCtxV",
                "LCtxR" if !is_async => "LCtxR",
                "LCtxR" => "err",
                _ if is_wrapped_lctx(t) || (is_async && is_data_ref(t)) => "err",
                _ if is_data_ref(t) => "LocalRef",
                _ => "LocalOwned",
            },
            "loader" if t == "DL" => "Loader",
            "loader" => "err",
            "parent" => {
                if is_entity_site(s) || (is_async && is_ref(t)) {
                    "err"
                } else if is_ref(t) {
                    "ParentRef"
                } else {
                    "ParentOwned"
                }
            }
            "ctx" => context(s, is_async, t),
            "none" => match t {
                "CtxV" | "CtxR" | "ECtx" => context(s, is_async, t),
                "LCtxV" => "LCtxV",
                "LCtxR" if !is_async => "LCtxR",
                "LCtxR" => "err",
                "DL" => "Loader",
                "RepV" if is_entity_site(s) && s != "batch" => "RepV",
                "RepR" if is_entity_site(s) && s != "batch" && !is_async => "RepR",
                "RepV" | "RepR" if is_entity_site(s) => "err",
                "VecRep" if s == "batch" => "Reps",
                _ if s == "batch" => batch_input(t),
                _ => input(t),
            },
            _ => unreachable!(),
        }
    }

    fn model_admit(s: &str, r: &'static str) -> &'static str {
        if r == "err"
            || (s == "loader" && r != "Input")
            || (s == "subscription" && matches!(r, "ParentRef" | "ParentOwned"))
        {
            "err"
        } else {
            r
        }
    }

    fn model_use(r: &str) -> Use {
        match r {
            "CtxV" => Use::MoveCtx,
            "CtxR" => Use::BorrowCtx,
            "RepV" | "Reps" => Use::MoveRep,
            "RepR" => Use::BorrowRep,
            _ => Use::None,
        }
    }

    fn model_keep(s: &str, r1: &'static str, r2: &'static str) -> (&'static str, &'static str) {
        let k1 = model_admit(s, r1);
        let u1 = if k1 == "err" {
            Uses::default()
        } else {
            Uses::default().take(model_use(k1)).unwrap()
        };
        let a2 = model_admit(s, r2);
        let k2 = if a2 == "err" || u1.take(model_use(a2)).is_err() {
            "err"
        } else {
            a2
        };
        (k1, k2)
    }

    fn abstract_role(p: &Param) -> &'static str {
        match &p.role {
            Role::Input { .. } => "Input",
            Role::Ctx { by_ref: false } => "CtxV",
            Role::Ctx { by_ref: true } => "CtxR",
            Role::EntityCtx { .. } => "ECtx",
            Role::Representation { by_ref: false } => "RepV",
            Role::Representation { by_ref: true } => "RepR",
            Role::Representations => "Reps",
            Role::Data(d) => match &**d {
                Data::Ref(_) | Data::OptRef(_) => "DataRef",
                Data::Arc(_) | Data::OptArc(_) | Data::Owned(_) | Data::OptOwned(_) => "DataOwned",
            },
            Role::Local(d) => match &**d {
                Data::Ref(_) | Data::OptRef(_) => "LocalRef",
                Data::Arc(_) | Data::OptArc(_) | Data::Owned(_) | Data::OptOwned(_) => "LocalOwned",
            },
            Role::LocalContext { by_ref: false } => "LCtxV",
            Role::LocalContext { by_ref: true } => "LCtxR",
            Role::Loader { .. } => "Loader",
            Role::Parent { .. } => {
                if unwrap_ref(&p.ty).is_some() {
                    "ParentRef"
                } else {
                    "ParentOwned"
                }
            }
        }
    }

    fn build_fn_arg(idx: usize, helper: &str, ty: &str) -> FnArg {
        let name = format_ident!("p{idx}");
        let attr: TokenStream = match helper {
            "none" => quote!(),
            "arg" => quote!(#[arg]),
            "key" => quote!(#[key]),
            "data" => quote!(#[data]),
            "local" => quote!(#[local]),
            "loader" => quote!(#[loader]),
            "parent" => quote!(#[parent]),
            "ctx" => quote!(#[ctx]),
            _ => unreachable!(),
        };
        let ty_tok: TokenStream = match ty {
            "CtxV" => quote!(Ctx<'_>),
            "CtxR" => quote!(&Ctx<'_>),
            "ECtx" => quote!(EntityCtx<'_>),
            "RepV" => quote!(Representation),
            "RepR" => quote!(&Representation),
            "VecRep" => quote!(Vec<Representation>),
            "DL" => quote!(DataLoader<K, L>),
            "VecK" => quote!(Vec<K>),
            "Plain" => quote!(T),
            "RefPlain" => quote!(&T),
            "OptRefPlain" => quote!(Option<&T>),
            "LCtxV" => quote!(LocalContext),
            "LCtxR" => quote!(&LocalContext),
            "OptLCtxR" => quote!(Option<&LocalContext>),
            "ArcLCtx" => quote!(Arc<LocalContext>),
            _ => unreachable!(),
        };
        parse_quote!(#attr #name: #ty_tok)
    }

    fn empty_sig(is_async: bool) -> Signature {
        let f: syn::ItemFn = if is_async {
            parse_quote!(
                async fn f() {}
            )
        } else {
            parse_quote!(
                fn f() {}
            )
        };
        f.sig
    }

    #[test]
    fn classification_agrees_with_the_model() {
        let mut rows = 0;
        for (site_name, site) in SITES {
            for is_async in [false, true] {
                let template = empty_sig(is_async);
                for h in HELPERS {
                    for t in TYPES {
                        let mut sig = template.clone();
                        sig.inputs.push(build_fn_arg(1, h, t));
                        let mut errors = Errors::default();
                        let func = parse(&mut sig, site, &mut errors);
                        let got = func.params.first().map_or("err", abstract_role);
                        let want =
                            model_admit(site_name, model_classify(site_name, is_async, h, t));
                        assert_eq!(got, want, "{site_name} async={is_async} {h} {t}");
                        assert_eq!(
                            got == "err",
                            !errors.is_empty(),
                            "{site_name} async={is_async} {h} {t}"
                        );
                        rows += 1;
                    }
                }
            }
        }
        assert_eq!(rows, 6 * 2 * 8 * 15);
    }

    #[test]
    fn uses_agree_with_the_model() {
        use Taken::{Borrowed, Moved, Unused};
        let uses = [
            Use::None,
            Use::MoveCtx,
            Use::BorrowCtx,
            Use::MoveRep,
            Use::BorrowRep,
        ];
        let step = |prev: Taken, moves: bool| match (prev, moves) {
            (Unused, true) => Some(Moved),
            (Unused | Borrowed, false) => Some(Borrowed),
            _ => None,
        };
        for ctx in [Unused, Borrowed, Moved] {
            for rep in [Unused, Borrowed, Moved] {
                let state = Uses { ctx, rep };
                for u in uses {
                    let want = match u {
                        Use::None => Ok(state),
                        Use::MoveCtx | Use::BorrowCtx => step(ctx, u == Use::MoveCtx)
                            .map(|ctx| Uses { ctx, rep })
                            .ok_or(Conflict::Ctx),
                        Use::MoveRep | Use::BorrowRep => step(rep, u == Use::MoveRep)
                            .map(|rep| Uses { ctx, rep })
                            .ok_or(Conflict::Rep),
                    };
                    assert_eq!(state.take(u), want, "{state:?} {u:?}");
                }
            }
        }
    }

    /// Every row of `spec/Params.tla` (6 sites x 2 async x 120 x 120 parameter
    /// pairs): `parse` keeps exactly the roles the model keeps, and reports an
    /// error exactly when it drops one.
    #[test]
    fn pairs_agree_with_the_model() {
        let params: Vec<(&str, &str, FnArg, FnArg)> = HELPERS
            .iter()
            .flat_map(|h| {
                TYPES
                    .iter()
                    .map(move |t| (*h, *t, build_fn_arg(1, h, t), build_fn_arg(2, h, t)))
            })
            .collect();
        let mut rows = 0;
        for (site_name, site) in SITES {
            for is_async in [false, true] {
                let template = empty_sig(is_async);
                for (h1, t1, a1, _) in &params {
                    let r1 = model_classify(site_name, is_async, h1, t1);
                    for (h2, t2, _, a2) in &params {
                        rows += 1;
                        let mut sig = template.clone();
                        sig.inputs.push(a1.clone());
                        sig.inputs.push(a2.clone());
                        let mut errors = Errors::default();
                        let func = parse(&mut sig, site, &mut errors);
                        let got: Vec<&str> = func.params.iter().map(abstract_role).collect();
                        let r2 = model_classify(site_name, is_async, h2, t2);
                        let (k1, k2) = model_keep(site_name, r1, r2);
                        let want: Vec<&str> =
                            [k1, k2].into_iter().filter(|k| *k != "err").collect();
                        assert_eq!(
                            got, want,
                            "{site_name} async={is_async} ({h1} {t1}) ({h2} {t2})"
                        );
                        assert_eq!(
                            errors.is_empty(),
                            want.len() == 2,
                            "{site_name} async={is_async} ({h1} {t1}) ({h2} {t2})"
                        );
                        assert!(func.params.iter().all(|p| site.admits(&p.role)));
                        assert!(
                            func.params
                                .iter()
                                .map(|p| Use::of(&p.role))
                                .try_fold(Uses::default(), Uses::take)
                                .is_ok(),
                            "{site_name} async={is_async} ({h1} {t1}) ({h2} {t2})"
                        );
                    }
                }
            }
        }
        assert_eq!(rows, 6 * 2 * 120 * 120);
    }
}
