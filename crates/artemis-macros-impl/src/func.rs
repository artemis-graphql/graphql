//! The model of an annotated function — its parameters' roles and its
//! return type — shared by resolvers and entity resolvers.
//!
//! Every parameter has one role, given by a helper attribute or inferred
//! from its type:
//!
//! | Parameter | Role | Extracted with |
//! |---|---|---|
//! | `name: T` (no attribute), `#[arg("gqlName")]` | GraphQL argument | `ctx.arg::<T>("name")` |
//! | `name: T` in `#[entity]`, `#[key("field")]` | representation field | `input_field::<T>(rep.fields(), ..)` |
//! | `#[data] x: &T` / `Option<&T>` / `Arc<T>` / `Option<Arc<T>>` / `T` / `Option<T>` | app or request data | `ctx.try_data` / `data` / `data_arc` / `.cloned()` |
//! | `x: DataLoader<K, L>`, `#[loader("name")]` | this request's dataloader | `ctx.loader::<K, L>()` |
//! | `#[parent] p: T`, `#[parent("field")] f: T` | the parent value / one of its fields | `T::from_value(ctx.parent())` / `ctx.parent_as` |
//! | `ctx: &Ctx<'_>` / `Ctx<'_>`, `ctx: EntityCtx<'_>` | the context itself | — |
//! | `rep: Representation`, `reps: Vec<Representation>` | the raw representation(s) | — |

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{FnArg, Ident, LitStr, Pat, ReturnType, Signature, Type};

use crate::args::Args;
use crate::diag::Errors;
use crate::names::to_camel_case;
use crate::types::{
    is_named, named_or_ref, unwrap_first_arg, unwrap_named, unwrap_pair, unwrap_ref,
};

/// Where a function is registered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Site {
    /// A field resolver (`#[query]`, `#[mutation]`, `#[resolver]`).
    Resolver,
    /// `#[entity]`, one representation per call.
    EntitySingle,
    /// `#[entity(batch)]`.
    EntityBatch,
    /// `#[entity(loader = L)]`: maps key fields to a dataloader key.
    EntityLoader,
}

impl Site {
    const fn is_entity(self) -> bool {
        !matches!(self, Self::Resolver)
    }

    const fn what(self) -> &'static str {
        match self {
            Self::Resolver => "a resolver",
            Self::EntitySingle | Self::EntityBatch => "an #[entity] function",
            Self::EntityLoader => "a dataloader-backed #[entity] function",
        }
    }
}

impl Site {
    /// Whether the generated call passes a parameter of role `role` at
    /// this site (`Supplied` in `spec/Params.tla`). A dataloader-backed
    /// entity's key closure only receives the representation's key fields.
    pub(crate) const fn admits(self, role: &Role) -> bool {
        match self {
            Self::EntityLoader => matches!(role, Role::Input { .. }),
            Self::Resolver | Self::EntitySingle | Self::EntityBatch => true,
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
    pub(crate) params: Vec<Param>,
    pub(crate) output: Output,
}

impl Func {
    /// Whether the function reads the context itself (and may read
    /// arguments the macro cannot see).
    pub(crate) fn takes_ctx(&self) -> bool {
        self.params
            .iter()
            .any(|p| matches!(p.role, Role::Ctx { .. }))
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
    if let Some(Type::ImplTrait(t)) = output.value_type() {
        errors.spanned(t, "write an `async fn` instead of returning `impl Future`");
    }
    Func {
        ident: sig.ident.clone(),
        is_async: sig.asyncness.is_some(),
        receiver,
        params,
        output,
    }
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
            "a dataloader-backed #[entity] function only takes key fields (the loader does \
             the loading): move this parameter to a resolver",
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
    pub(crate) krate: &'a TokenStream,
    /// How to call the function (`name`, `Self::name`).
    pub(crate) callee: TokenStream,
    /// The GraphQL type (for entity representation errors).
    pub(crate) type_name: &'a str,
    /// What the function is registered as.
    pub(crate) site: Site,
}

/// One parameter's extraction: a local computed before the call (and, for
/// async functions, unwrapped inside the future), or an expression used
/// directly as the call argument.
enum Extract {
    Local { expr: TokenStream, fallible: bool },
    Direct(TokenStream),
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

fn local(i: usize) -> Ident {
    if let Some(&name) = LOCAL_NAMES.get(i) {
        Ident::new(name, Span::call_site())
    } else {
        format_ident!("__artemis_{i}")
    }
}

fn extraction(g: &Gen<'_>, p: &Param, ctx: &Ident, rep: &Ident) -> Extract {
    let krate = g.krate;
    let ty = &p.ty;
    let span = ty.span();
    let type_name = g.type_name;
    let fallible = |expr| Extract::Local {
        expr,
        fallible: true,
    };
    let infallible = |expr| Extract::Local {
        expr,
        fallible: false,
    };
    match &p.role {
        Role::Input { name, explicit, .. } => match (g.site, unwrap_named(ty, "Vec")) {
            (Site::EntityBatch, Some(k)) => {
                if *explicit {
                    fallible(quote_spanned! {span=>
                        #rep.iter()
                            .map(|__r| #krate::input_field::<#k>(__r.fields(), #type_name, #name))
                            .collect::<::core::result::Result<::std::vec::Vec<#k>, #krate::Error>>()
                    })
                } else {
                    fallible(quote_spanned! {span=>
                        #rep.into_iter()
                            .map(|__r| <#k as #krate::FromValue>::from_value(&__r.into_value()))
                            .collect::<::core::result::Result<::std::vec::Vec<#k>, #krate::Error>>()
                    })
                }
            }
            (Site::EntitySingle | Site::EntityLoader, _) => fallible(quote_spanned! {span=>
                #krate::input_field::<#ty>(#rep.fields(), #type_name, #name)
            }),
            _ => fallible(quote_spanned! {span=> #ctx.arg::<#ty>(#name) }),
        },
        Role::Ctx { by_ref } | Role::EntityCtx { by_ref } => {
            if *by_ref {
                Extract::Direct(quote!(&#ctx))
            } else {
                Extract::Direct(quote!(#ctx))
            }
        }
        Role::Representation { by_ref } => {
            if *by_ref {
                Extract::Direct(quote!(&#rep))
            } else {
                Extract::Direct(quote!(#rep))
            }
        }
        Role::Representations => Extract::Direct(quote!(#rep)),
        Role::Data(d) => match &**d {
            Data::Ref(t) => fallible(quote_spanned! {span=> #ctx.try_data::<#t>() }),
            Data::OptRef(t) => infallible(quote_spanned! {span=> #ctx.data::<#t>() }),
            Data::Arc(t) => fallible(quote_spanned! {span=> #ctx.data_arc::<#t>() }),
            Data::OptArc(t) => infallible(quote_spanned! {span=> #ctx.data_arc::<#t>().ok() }),
            Data::Owned(t) => fallible(quote_spanned! {span=>
                #ctx.try_data::<#t>().map(::core::clone::Clone::clone)
            }),
            Data::OptOwned(t) => infallible(quote_spanned! {span=> #ctx.data::<#t>().cloned() }),
        },
        Role::Loader { key, loader, name } => match name {
            None => fallible(quote_spanned! {span=> #ctx.loader::<#key, #loader>() }),
            Some(n) => fallible(quote_spanned! {span=> #ctx.loader_named::<#key, #loader>(#n) }),
        },
        Role::Parent { field: Some(f) } => {
            fallible(quote_spanned! {span=> #ctx.parent_as::<#ty>(#f) })
        }
        Role::Parent { field: None } => {
            if unwrap_ref(ty).is_some() {
                infallible(quote!(#ctx.parent()))
            } else if is_named(ty, "Value") {
                infallible(quote!(::core::clone::Clone::clone(#ctx.parent())))
            } else {
                fallible(
                    quote_spanned! {span=> <#ty as #krate::FromValue>::from_value(#ctx.parent()) },
                )
            }
        }
    }
}

/// The pieces of a generated closure body.
struct Body {
    /// `let` statements before the call (sync: `?` applied).
    pre: Vec<TokenStream>,
    /// Async only: unwrapping of fallible locals inside the future.
    post: Vec<TokenStream>,
    /// The call expression.
    call: TokenStream,
}

fn body(g: &Gen<'_>, f: &Func, ctx: &Ident, rep: &Ident, defer_errors: bool) -> Body {
    let mut pre = Vec::new();
    let mut post = Vec::new();
    let mut call_args = Vec::new();
    if f.receiver {
        call_args.push(quote!(&__artemis_this));
    }
    for (i, p) in f.params.iter().enumerate() {
        match extraction(g, p, ctx, rep) {
            Extract::Direct(e) => call_args.push(e),
            Extract::Local { expr, fallible } => {
                let l = local(i);
                if fallible && defer_errors {
                    pre.push(quote!(let #l = #expr;));
                    post.push(quote!(let #l = #l?;));
                } else if fallible {
                    pre.push(quote!(let #l = #expr?;));
                } else {
                    pre.push(quote!(let #l = #expr;));
                }
                call_args.push(quote!(#l));
            }
        }
    }
    let callee = &g.callee;
    Body {
        pre,
        post,
        call: quote!(#callee(#(#call_args),*)),
    }
}

/// `Ok(call)` or `call.map_err(Error::from)` for `output`.
fn wrap_result(krate: &TokenStream, output: &Output, call: &TokenStream) -> TokenStream {
    if let Output::Result(_) = output {
        quote!(#call.map_err(#krate::Error::from))
    } else {
        quote!(::core::result::Result::Ok(#call))
    }
}

fn this_clone(f: &Func) -> TokenStream {
    if f.receiver {
        quote!(let __artemis_this = ::std::sync::Arc::clone(&__artemis_this);)
    } else {
        TokenStream::new()
    }
}

/// The resolver closure for `ServerBuilder::{resolver, query, mutation}`
/// (sync) or their `_async` variants.
pub(crate) fn resolver_closure(g: &Gen<'_>, f: &Func) -> TokenStream {
    let ctx = Ident::new("__artemis_ctx", Span::call_site());
    let rep = Ident::new("__artemis_none", Span::call_site());
    let krate = g.krate;
    let Body { pre, post, call } = body(g, f, &ctx, &rep, f.is_async);
    if f.is_async {
        let this = this_clone(f);
        let result = wrap_result(krate, &f.output, &quote!(#call.await));
        quote! {
            move |#ctx: #krate::Ctx<'_>| {
                #(#pre)*
                #this
                async move {
                    #(#post)*
                    #result
                }
            }
        }
    } else {
        let result = wrap_result(krate, &f.output, &call);
        quote! {
            move |#ctx: #krate::Ctx<'_>| {
                #(#pre)*
                #result
            }
        }
    }
}

/// The closure for `ServerBuilder::entity_fn` / `entity_fn_async`.
pub(crate) fn entity_single_closure(g: &Gen<'_>, f: &Func) -> TokenStream {
    let ctx = Ident::new("__artemis_ctx", Span::call_site());
    let rep = Ident::new("__artemis_rep", Span::call_site());
    let krate = g.krate;
    let Body { pre, post, call } = body(g, f, &ctx, &rep, f.is_async);
    if f.is_async {
        let this = this_clone(f);
        let result = wrap_result(krate, &f.output, &quote!(#call.await));
        quote! {
            move |#ctx: #krate::EntityCtx<'_>, #rep: #krate::Representation| {
                #(#pre)*
                #this
                async move {
                    #(#post)*
                    #result
                }
            }
        }
    } else {
        let result = wrap_result(krate, &f.output, &call);
        quote! {
            move |#ctx: #krate::EntityCtx<'_>, #rep: #krate::Representation| {
                #(#pre)*
                #result
            }
        }
    }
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

/// The closure for `ServerBuilder::entity_batch`.
pub(crate) fn entity_batch_closure(g: &Gen<'_>, f: &Func, out: BatchOutput) -> TokenStream {
    let ctx = Ident::new("__artemis_ctx", Span::call_site());
    let reps = Ident::new("__artemis_reps", Span::call_site());
    let krate = g.krate;
    let Body { pre, post, call } = body(g, f, &ctx, &reps, f.is_async);
    let call = if f.is_async {
        quote!(#call.await)
    } else {
        call
    };
    let out_stmt = if out.outer_result {
        quote!(let __artemis_out = #call.map_err(#krate::Error::from)?;)
    } else {
        quote!(let __artemis_out = #call;)
    };
    let items = if out.item_result {
        quote!(__artemis_out.into_iter().map(|__r| __r.map_err(#krate::Error::from)).collect())
    } else {
        quote!(
            __artemis_out
                .into_iter()
                .map(::core::result::Result::Ok)
                .collect()
        )
    };
    if f.is_async {
        let this = this_clone(f);
        quote! {
            move |#ctx: #krate::EntityCtx<'_>, #reps: ::std::vec::Vec<#krate::Representation>| {
                #(#pre)*
                #this
                async move {
                    #(#post)*
                    #out_stmt
                    ::core::result::Result::Ok(#items)
                }
            }
        }
    } else {
        quote! {
            move |#ctx: #krate::EntityCtx<'_>, #reps: ::std::vec::Vec<#krate::Representation>| {
                let __artemis_result = (|| -> #krate::Result<::std::vec::Vec<#krate::Result<_>>> {
                    #(#pre)*
                    #out_stmt
                    ::core::result::Result::Ok(#items)
                })();
                ::core::future::ready(__artemis_result)
            }
        }
    }
}

/// The key closure for `ServerBuilder::entity_loader`: key fields → the
/// loader key (`None` when a field is missing or malformed).
pub(crate) fn entity_loader_closure(g: &Gen<'_>, f: &Func, returns_option: bool) -> TokenStream {
    let rep = Ident::new("__artemis_rep", Span::call_site());
    let krate = g.krate;
    let type_name = g.type_name;
    let mut lets = Vec::new();
    let mut args = Vec::new();
    for (i, p) in f.params.iter().enumerate() {
        if let Role::Input { name, .. } = &p.role {
            let l = local(i);
            let ty = &p.ty;
            lets.push(quote_spanned! {ty.span()=>
                let #l = #krate::input_field::<#ty>(#rep.fields(), #type_name, #name).ok()?;
            });
            args.push(quote!(#l));
        }
    }
    let callee = &g.callee;
    let call = quote!(#callee(#(#args),*));
    let result = if returns_option {
        call
    } else {
        quote!(::core::option::Option::Some(#call))
    };
    quote! {
        move |#rep: &#krate::Representation| {
            #(#lets)*
            #result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    fn parse_fn(site: Site, f: syn::ItemFn) -> (Func, syn::ItemFn, Errors) {
        let mut f = f;
        let mut errors = Errors::default();
        let func = parse(&mut f.sig, site, &mut errors);
        (func, f, errors)
    }

    fn err(site: Site, f: syn::ItemFn) -> String {
        let (_, _, errors) = parse_fn(site, f);
        errors.finish().unwrap_err().to_string()
    }

    #[test]
    fn roles_and_names() {
        let (func, stripped, errors) = parse_fn(
            Site::Resolver,
            parse_quote! {
                fn products(
                    first: Option<i32>,
                    #[arg("since")] updated_since: Option<i64>,
                    #[data] inventory: &Inventory,
                    #[data] viewer: Option<Arc<Viewer>>,
                    loader: DataLoader<String, ProductLoader>,
                    #[parent("warehouseCode")] code: String,
                    ctx: &Ctx<'_>,
                ) -> Result<Vec<Value>, Error> { todo!() }
            },
        );
        assert!(errors.is_empty());
        let names: Vec<_> = func.inputs().map(|(_, n, _)| n.to_owned()).collect();
        assert_eq!(names, ["first", "since"]);
        assert!(matches!(&func.params[2].role, Role::Data(d) if matches!(**d, Data::Ref(_))));
        assert!(matches!(&func.params[3].role, Role::Data(d) if matches!(**d, Data::OptArc(_))));
        assert!(matches!(func.params[4].role, Role::Loader { .. }));
        assert!(matches!(
            func.params[5].role,
            Role::Parent { field: Some(_) }
        ));
        assert!(matches!(func.params[6].role, Role::Ctx { by_ref: true }));
        assert!(func.takes_ctx());
        assert!(matches!(func.output, Output::Result(_)));
        // Helper attributes are stripped from the emitted function.
        assert!(stripped.sig.inputs.iter().all(|i| match i {
            FnArg::Typed(t) => t.attrs.is_empty(),
            FnArg::Receiver(_) => true,
        }));
        let input = stripped.sig.inputs.first().unwrap();
        assert_eq!(quote!(#input).to_string(), "first : Option < i32 >");
    }

    #[test]
    fn data_forms() {
        let ty: Type = parse_quote!(Option<&Viewer>);
        assert!(matches!(data_form(&ty), Data::OptRef(_)));
        let ty: Type = parse_quote!(Arc<Inventory>);
        assert!(matches!(data_form(&ty), Data::Arc(_)));
        let ty: Type = parse_quote!(Option<Viewer>);
        assert!(matches!(data_form(&ty), Data::OptOwned(_)));
        let ty: Type = parse_quote!(Config);
        assert!(matches!(data_form(&ty), Data::Owned(_)));
    }

    #[test]
    fn async_functions_cannot_borrow() {
        let e = err(
            Site::Resolver,
            parse_quote! { async fn f(#[data] x: &Inventory) {} },
        );
        assert!(e.contains("take `Arc<T>`"), "{e}");
        let e = err(
            Site::Resolver,
            parse_quote! { async fn f(ctx: &Ctx<'_>) {} },
        );
        assert!(e.contains("cannot take the context"), "{e}");
        let e = err(
            Site::Resolver,
            parse_quote! { async fn f(#[parent] p: &Value) {} },
        );
        assert!(e.contains("take an owned value"), "{e}");
    }

    #[test]
    fn misuse_is_reported() {
        let e = err(Site::Resolver, parse_quote! { fn f(name: &str) {} });
        assert_eq!(
            e,
            "arguments are converted into owned values; take `String`"
        );
        let e = err(Site::Resolver, parse_quote! { fn f<T>(x: T) {} });
        assert!(e.contains("cannot be generic"), "{e}");
        let e = err(Site::Resolver, parse_quote! { fn f(#[key] x: String) {} });
        assert!(e.contains("use `#[arg]`"), "{e}");
        let e = err(
            Site::EntitySingle,
            parse_quote! { fn f(#[arg] x: String) {} },
        );
        assert!(e.contains("use `#[key]`"), "{e}");
        let e = err(Site::EntitySingle, parse_quote! { fn f(ctx: &Ctx<'_>) {} });
        assert!(e.contains("receive `EntityCtx"), "{e}");
        let e = err(
            Site::Resolver,
            parse_quote! { fn f(#[loader] l: Loader) {} },
        );
        assert!(e.contains("DataLoader<K, L>"), "{e}");
        let e = err(Site::Resolver, parse_quote! { fn f((a, b): (i32, i32)) {} });
        assert!(e.contains("plain identifier"), "{e}");
        let e = err(
            Site::Resolver,
            parse_quote! { fn f(#[data] #[arg] x: i32) {} },
        );
        assert!(e.contains("one role attribute"), "{e}");
        let e = err(Site::Resolver, parse_quote! { fn f(self) {} });
        assert!(e.contains("take `&self`"), "{e}");
        let e = err(
            Site::EntityBatch,
            parse_quote! { async fn f(ids: String) {} },
        );
        assert!(e.contains("Vec<K>"), "{e}");
        let e = err(
            Site::EntityLoader,
            parse_quote! { fn f(#[data] x: &Db) -> String { todo!() } },
        );
        assert!(e.contains("only takes key fields"), "{e}");
        let e = err(Site::Resolver, parse_quote! { fn f(#[data(x)] x: &Db) {} });
        assert_eq!(e, "unexpected argument for #[data]");
    }

    #[test]
    fn entity_roles() {
        let (func, _, errors) = parse_fn(
            Site::EntityBatch,
            parse_quote! { async fn f(#[key("sku")] skus: Vec<String>, reps: Vec<Representation>) -> Vec<Value> { todo!() } },
        );
        assert!(errors.is_empty());
        assert!(matches!(
            func.params[0].role,
            Role::Input { explicit: true, .. }
        ));
        assert!(matches!(func.params[1].role, Role::Representations));
        let out = batch_output(&func).unwrap();
        assert!(!out.outer_result && !out.item_result);
    }

    // -----------------------------------------------------------------
    // spec/Params.tla, row by row.

    const SITES: [(&str, Site); 4] = [
        ("resolver", Site::Resolver),
        ("single", Site::EntitySingle),
        ("batch", Site::EntityBatch),
        ("loader", Site::EntityLoader),
    ];
    const HELPERS: [&str; 7] = ["none", "arg", "key", "data", "loader", "parent", "ctx"];
    const TYPES: [&str; 10] = [
        "CtxV", "CtxR", "ECtx", "RepV", "RepR", "VecRep", "DL", "VecK", "Plain", "RefPlain",
    ];

    fn param_tokens(i: usize, helper: &str, ty: &str) -> TokenStream {
        let attr = match helper {
            "none" => quote!(),
            h => {
                let h = format_ident!("{h}");
                quote!(#[#h])
            }
        };
        let ty = match ty {
            "CtxV" => quote!(Ctx<'_>),
            "CtxR" => quote!(&Ctx<'_>),
            "ECtx" => quote!(EntityCtx<'_>),
            "RepV" => quote!(Representation),
            "RepR" => quote!(&Representation),
            "VecRep" => quote!(Vec<Representation>),
            "DL" => quote!(DataLoader<String, L>),
            "VecK" => quote!(Vec<String>),
            "Plain" => quote!(String),
            _ => quote!(&String),
        };
        let name = format_ident!("p{i}");
        quote!(#attr #name: #ty)
    }

    /// The abstract role of `spec/Params.tla`.
    fn abstract_role(role: &Role) -> &'static str {
        match role {
            Role::Input { .. } => "Input",
            Role::Ctx { by_ref: false } => "CtxV",
            Role::Ctx { by_ref: true } => "CtxR",
            Role::EntityCtx { .. } => "ECtx",
            Role::Representation { by_ref: false } => "RepV",
            Role::Representation { by_ref: true } => "RepR",
            Role::Representations => "Reps",
            Role::Data(_) => "Data",
            Role::Loader { .. } => "Loader",
            Role::Parent { .. } => "Parent",
        }
    }

    /// `Classify` in `spec/Params.tla`, transcribed.
    fn model_classify(site: &str, h: &str, t: &str) -> &'static str {
        let entity = site != "resolver";
        let refs = ["CtxR", "RepR", "RefPlain"];
        let context = |t: &str| match t {
            "CtxV" if !entity => "CtxV",
            "CtxR" if !entity => "CtxR",
            "ECtx" if entity => "ECtx",
            _ => "err",
        };
        let input = |t: &str| if refs.contains(&t) { "err" } else { "Input" };
        let batch_input = |t: &str| {
            if matches!(t, "VecK" | "VecRep") {
                "Input"
            } else {
                "err"
            }
        };
        if site == "loader" && !matches!(h, "none" | "key") {
            return "err";
        }
        match h {
            "arg" | "key" => {
                if (h == "arg" && entity) || (h == "key" && !entity) {
                    "err"
                } else if site == "batch" {
                    batch_input(t)
                } else {
                    input(t)
                }
            }
            "data" => "Data",
            "loader" => {
                if t == "DL" {
                    "Loader"
                } else {
                    "err"
                }
            }
            "parent" => {
                if entity {
                    "err"
                } else {
                    "Parent"
                }
            }
            "ctx" => context(t),
            _ => {
                if matches!(t, "CtxV" | "CtxR" | "ECtx") {
                    context(t)
                } else if t == "DL" {
                    "Loader"
                } else if entity && matches!(t, "RepV" | "RepR") {
                    if site == "batch" {
                        "err"
                    } else if t == "RepV" {
                        "RepV"
                    } else {
                        "RepR"
                    }
                } else if site == "batch" && t == "VecRep" {
                    "Reps"
                } else if site == "batch" {
                    batch_input(t)
                } else {
                    input(t)
                }
            }
        }
    }

    /// `Admit` + `Take` in `spec/Params.tla`, transcribed: the kept roles.
    fn model_keep(site: &str, r1: &'static str, r2: &'static str) -> (&'static str, &'static str) {
        let admit = |r: &'static str| {
            if r == "err" || (site == "loader" && r != "Input") {
                "err"
            } else {
                r
            }
        };
        let use_of = |r: &str| match r {
            "CtxV" => Some(("ctx", true)),
            "CtxR" => Some(("ctx", false)),
            "RepV" | "Reps" => Some(("rep", true)),
            "RepR" => Some(("rep", false)),
            _ => None,
        };
        let k1 = admit(r1);
        let k2 = match (k1, admit(r2)) {
            (_, "err") => "err",
            (k1, k2) => match (use_of(k1).filter(|_| k1 != "err"), use_of(k2)) {
                (Some((v1, m1)), Some((v2, m2))) if v1 == v2 && (m1 || m2) => "err",
                _ => k2,
            },
        };
        (k1, k2)
    }

    #[test]
    fn classification_agrees_with_the_model() {
        let mut rows = 0;
        for (site_name, site) in SITES {
            for h in HELPERS {
                for t in TYPES {
                    let p = param_tokens(0, h, t);
                    let f: syn::ItemFn = parse_quote!(fn f(#p) {});
                    let FnArg::Typed(pt) = &f.sig.inputs[0] else {
                        unreachable!()
                    };
                    let helper = pt.attrs.first().map(|a| (h, a.clone()));
                    let mut errors = Errors::default();
                    let ident = format_ident!("p0");
                    let got = role(&ident, &pt.ty, helper, site, false, &mut errors)
                        .as_ref()
                        .map_or("err", abstract_role);
                    assert_eq!(got, model_classify(site_name, h, t), "{site_name} {h} {t}");
                    assert_eq!(got == "err", !errors.is_empty(), "{site_name} {h} {t}");
                    rows += 1;
                }
            }
        }
        assert_eq!(rows, 4 * 7 * 10);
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
        // `Step` in the spec, transcribed.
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

    /// Every row of `spec/Params.tla` (4 sites x 70 x 70 parameter pairs):
    /// `parse` keeps exactly the roles the model keeps, and reports an
    /// error exactly when it drops one.
    #[test]
    fn pairs_agree_with_the_model() {
        let params: Vec<(&str, &str)> = HELPERS
            .iter()
            .flat_map(|h| TYPES.iter().map(move |t| (*h, *t)))
            .collect();
        for (site_name, site) in SITES {
            for &(h1, t1) in &params {
                for &(h2, t2) in &params {
                    let a = param_tokens(1, h1, t1);
                    let b = param_tokens(2, h2, t2);
                    let mut f: syn::ItemFn = parse_quote!(fn f(#a, #b) {});
                    let mut errors = Errors::default();
                    let func = parse(&mut f.sig, site, &mut errors);
                    let got: Vec<&str> =
                        func.params.iter().map(|p| abstract_role(&p.role)).collect();
                    let (k1, k2) = model_keep(
                        site_name,
                        model_classify(site_name, h1, t1),
                        model_classify(site_name, h2, t2),
                    );
                    let want: Vec<&str> = [k1, k2].into_iter().filter(|k| *k != "err").collect();
                    assert_eq!(got, want, "{site_name} ({h1} {t1}) ({h2} {t2})");
                    assert_eq!(
                        errors.is_empty(),
                        want.len() == 2,
                        "{site_name} ({h1} {t1}) ({h2} {t2})"
                    );
                    // The rules, on the real result.
                    assert!(func.params.iter().all(|p| site.admits(&p.role)));
                    let moved: Vec<Use> = func.params.iter().map(|p| Use::of(&p.role)).collect();
                    assert!(
                        moved
                            .iter()
                            .try_fold(Uses::default(), |u, m| u.take(*m))
                            .is_ok(),
                        "{site_name} ({h1} {t1}) ({h2} {t2})"
                    );
                }
            }
        }
    }

    #[test]
    fn sync_resolver_expansion() {
        let (func, _, _) = parse_fn(
            Site::Resolver,
            parse_quote! { fn greet(name: String, #[data] db: &Db) -> String { todo!() } },
        );
        let krate = quote!(::artemis_server);
        let g = Gen {
            krate: &krate,
            callee: quote!(greet),
            type_name: "Query",
            site: Site::Resolver,
        };
        let code = resolver_closure(&g, &func).to_string();
        let expected = quote! {
            move |__artemis_ctx: ::artemis_server::Ctx<'_>| {
                let __artemis_0 = __artemis_ctx.arg::<String>("name")?;
                let __artemis_1 = __artemis_ctx.try_data::<Db>()?;
                ::core::result::Result::Ok(greet(__artemis_0, __artemis_1))
            }
        };
        assert_eq!(code, expected.to_string());
    }
}
