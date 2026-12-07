//! Ergonomic resolver wrapper ([`WithLocal`]) and output conversion
//! ([`IntoResolveOutput`]) for subtree-scoped [`LocalContext`].

use std::sync::Arc;

use artemis_core::{LocalContext, LocalContextTree, LocalContextUpdate, ResolvedValue, Value};

use crate::value::IntoValue;

/// Wrapper attaching subtree-scoped [`LocalContext`] update(s) to a resolver's
/// return value (the Rust-idiomatic analog of `graphql-java`'s
/// `DataFetcherResult`).
///
/// Return `WithLocal<T>` (or `Option<WithLocal<T>>`, `Vec<WithLocal<T>>`,
/// `Option<Vec<WithLocal<T>>>`, etc.) from any field resolver, federation
/// entity resolver, subscription event stream, or `@stream` async-list
/// resolver. Every descendant field in `value`'s subtree — children,
/// grandchildren, list elements, `@defer` fragments, `@stream` items — sees
/// the attached local context through [`crate::Ctx::local`],
/// [`crate::Ctx::try_local`], [`crate::Ctx::local_arc`], or the `#[local]`
/// macro attribute, while sibling fields remain isolated.
///
/// # Examples
///
/// ```
/// use artemis_server::{Request, Server, Value, WithLocal};
///
/// #[derive(Clone)]
/// struct OrgScope {
///     currency: &'static str,
/// }
///
/// let server = Server::builder()
///     .sdl(r#"
///         type Query { org(id: ID!): Org! }
///         type Org { invoice: Invoice! }
///         type Invoice { total: String! }
///     "#)
///     .query("org", |ctx| {
///         let id: String = ctx.arg("id")?;
///         let currency = if id == "eu" { "EUR" } else { "USD" };
///         let org = Value::object([("invoice", Value::object([("cents", Value::Int(1999))]))]);
///         Ok(WithLocal::new(org, OrgScope { currency }))
///     })
///     .resolver("Invoice", "total", |ctx| {
///         let cents: i64 = ctx.parent_as("cents")?;
///         let scope = ctx.try_local::<OrgScope>()?;
///         Ok(format!("{}.{:02} {}", cents / 100, cents % 100, scope.currency))
///     })
///     .build()
///     .unwrap();
///
/// let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
/// let resp = rt.block_on(server.execute(Request::new(r#"{ org(id: "eu") { invoice { total } } }"#)));
/// assert_eq!(resp.to_json_string(), r#"{"data":{"org":{"invoice":{"total":"19.99 EUR"}}}}"#);
/// ```
#[derive(Debug, Clone)]
pub struct WithLocal<T> {
    value: T,
    update: Option<LocalContextUpdate>,
}

impl<T> WithLocal<T> {
    /// Wrap `value` and layer `local` on top of the inherited [`LocalContext`]
    /// (shadowing any ancestor value of type `L`, while keeping all other
    /// inherited types intact).
    #[inline]
    pub fn new<L: Send + Sync + 'static>(value: T, local: L) -> Self {
        Self {
            value,
            update: Some(LocalContextUpdate::extend(local)),
        }
    }

    /// Wrap `value` and layer an already `Arc`-wrapped value on top of the
    /// inherited [`LocalContext`].
    #[inline]
    pub fn new_arc<L: Send + Sync + 'static>(value: T, local: Arc<L>) -> Self {
        Self {
            value,
            update: Some(LocalContextUpdate::extend_arc(local)),
        }
    }

    /// Wrap `value` without modifying the inherited [`LocalContext`] yet
    /// (handy when attaching local context conditionally with
    /// [`WithLocal::with`] or [`WithLocal::with_if_some`]).
    #[inline]
    pub const fn empty(value: T) -> Self {
        Self {
            value,
            update: None,
        }
    }

    /// Wrap `value` and replace the inherited [`LocalContext`] completely with
    /// `local` (exact `graphql-java` override semantics).
    #[inline]
    pub const fn replace(value: T, local: LocalContext) -> Self {
        Self {
            value,
            update: Some(LocalContextUpdate::replace(local)),
        }
    }

    /// Wrap `value` and replace the inherited [`LocalContext`] with a fresh
    /// context containing only `local`.
    #[inline]
    pub fn replace_with<L: Send + Sync + 'static>(value: T, local: L) -> Self {
        Self::replace(value, LocalContext::new().with(local))
    }

    /// Wrap `value` and clear all inherited [`LocalContext`] entries for this
    /// subtree.
    #[inline]
    pub const fn clear(value: T) -> Self {
        Self {
            value,
            update: Some(LocalContextUpdate::clear()),
        }
    }

    /// Layer an additional typed value onto this wrapper's local context.
    #[inline]
    pub fn with<L: Send + Sync + 'static>(self, local: L) -> Self {
        self.with_arc(Arc::new(local))
    }

    /// Layer an additional `Arc<L>` onto this wrapper's local context.
    #[inline]
    pub fn with_arc<L: Send + Sync + 'static>(mut self, local: Arc<L>) -> Self {
        self.update = Some(match self.update {
            Some(prev) => prev.and_with_arc(local),
            None => LocalContextUpdate::extend_arc(local),
        });
        self
    }

    /// Conditionally layer `local` when `Some`.
    #[inline]
    pub fn with_if_some<L: Send + Sync + 'static>(self, local: Option<L>) -> Self {
        match local {
            Some(l) => self.with(l),
            None => self,
        }
    }

    /// Compose an explicit [`LocalContextUpdate`] on top of any update already
    /// attached to `self`.
    #[inline]
    pub fn with_update(mut self, update: LocalContextUpdate) -> Self {
        self.update = Some(match self.update {
            Some(prev) => LocalContextUpdate::compose(prev, update),
            None => update,
        });
        self
    }

    /// Borrow the wrapped value.
    #[inline]
    pub const fn value(&self) -> &T {
        &self.value
    }

    /// Mutably borrow the wrapped value.
    #[inline]
    pub const fn value_mut(&mut self) -> &mut T {
        &mut self.value
    }

    /// Consume the wrapper and return the inner value, discarding the local
    /// context update.
    #[inline]
    pub fn into_value(self) -> T {
        self.value
    }

    /// Transform the wrapped value while preserving the local context update.
    #[inline]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> WithLocal<U> {
        WithLocal {
            value: f(self.value),
            update: self.update,
        }
    }
}

/// Convert a resolver output into a [`ResolvedValue`] (a GraphQL [`Value`]
/// plus an optional [`LocalContextTree`]).
///
/// Every [`IntoValue`] type implements this automatically with zero overhead.
/// [`WithLocal<T>`] and standard container combinations around it
/// (`Option<WithLocal<T>>`, `Vec<WithLocal<T>>`, `Option<Vec<WithLocal<T>>>`,
/// `Vec<Option<WithLocal<T>>>`, `Option<Vec<Option<WithLocal<T>>>>`,
/// `Vec<Vec<WithLocal<T>>>`) also implement it.
pub trait IntoResolveOutput {
    /// Convert `self` into a [`ResolvedValue`].
    fn into_resolve_output(self) -> ResolvedValue;
}

impl<T: IntoValue> IntoResolveOutput for T {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        ResolvedValue::new(self.into_value())
    }
}

impl IntoResolveOutput for ResolvedValue {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        self
    }
}

impl<T: IntoResolveOutput> IntoResolveOutput for WithLocal<T> {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        let out = self.value.into_resolve_output();
        match self.update {
            Some(update) => out.with_update(update),
            None => out,
        }
    }
}

impl<T: IntoResolveOutput> IntoResolveOutput for Option<WithLocal<T>> {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        match self {
            Some(w) => w.into_resolve_output(),
            None => ResolvedValue::new(Value::Null),
        }
    }
}

fn collect_list_outputs<I, T>(iter: I) -> ResolvedValue
where
    I: IntoIterator<Item = T>,
    T: IntoResolveOutput,
{
    let iter = iter.into_iter();
    let mut values = Vec::with_capacity(iter.size_hint().0);
    let mut locals: Option<Vec<Option<LocalContextTree>>> = None;
    for item in iter {
        let ResolvedValue {
            value,
            local_context,
        } = item.into_resolve_output();
        if let Some(tree) = local_context {
            let vec = locals.get_or_insert_with(|| vec![None; values.len()]);
            vec.push(Some(*tree));
        } else if let Some(vec) = locals.as_mut() {
            vec.push(None);
        }
        values.push(value);
    }
    let local_context = locals.and_then(LocalContextTree::list).map(Box::new);
    ResolvedValue::with_tree(Value::List(values), local_context)
}

impl<T: IntoResolveOutput> IntoResolveOutput for Vec<WithLocal<T>> {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        collect_list_outputs(self)
    }
}

impl<T: IntoResolveOutput> IntoResolveOutput for Option<Vec<WithLocal<T>>> {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        match self {
            Some(items) => collect_list_outputs(items),
            None => ResolvedValue::new(Value::Null),
        }
    }
}

impl<T: IntoResolveOutput> IntoResolveOutput for Vec<Option<WithLocal<T>>> {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        collect_list_outputs(self)
    }
}

impl<T: IntoResolveOutput> IntoResolveOutput for Option<Vec<Option<WithLocal<T>>>> {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        match self {
            Some(items) => collect_list_outputs(items),
            None => ResolvedValue::new(Value::Null),
        }
    }
}

impl<T: IntoResolveOutput> IntoResolveOutput for Vec<Vec<WithLocal<T>>> {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        collect_list_outputs(self)
    }
}

impl<T: IntoResolveOutput> IntoResolveOutput for Option<Vec<Vec<WithLocal<T>>>> {
    #[inline]
    fn into_resolve_output(self) -> ResolvedValue {
        match self {
            Some(items) => collect_list_outputs(items),
            None => ResolvedValue::new(Value::Null),
        }
    }
}
