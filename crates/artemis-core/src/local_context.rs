//! Subtree-scoped immutable local context (`LocalContext`), mirroring
//! `graphql-java`'s `DataFetcherResult` local-context propagation with
//! Rust-idiomatic typed layering.
//!
//! Unlike [`crate::RequestData`] (which is shared across the entire request),
//! [`LocalContext`] flows strictly downward along the GraphQL execution tree:
//!
//! - Extending a [`LocalContext`] layers a typed value on top of the inherited
//!   context without mutating or copying it (siblings remain isolated).
//! - Descendant fields (children, grandchildren, list elements, `@defer`
//!   branches, `@stream` items, federation entity subtrees, subscription
//!   events) inherit the active [`LocalContext`].
//! - Setting a value of the same Rust type shadows the ancestor's value for
//!   that subtree; setting a different type composes alongside ancestor types.
//! - [`LocalContextUpdate::Replace`] / [`LocalContextUpdate::clear`] let a
//!   field replace or clear inherited local context completely.

use std::any::{Any, TypeId};
use std::fmt;
use std::sync::Arc;

use crate::map::OrderedMap;
use crate::value::Value;

/// Subtree-scoped heterogeneous context container indexed by concrete Rust
/// [`TypeId`].
///
/// Internally this is a persistent, parent-linked chain (`Option<Arc<...>>`):
/// an empty `LocalContext` is a single null pointer (zero heap allocations and
/// zero atomic operations on clone), and extending it shares the parent chain
/// in `O(1)` time without copying.
#[derive(Default, Clone)]
pub struct LocalContext {
    head: Option<Arc<LocalNode>>,
}

const _: () = assert!(std::mem::size_of::<LocalContext>() == std::mem::size_of::<usize>());

enum LocalNode {
    Single {
        type_id: TypeId,
        value: Arc<dyn Any + Send + Sync>,
        parent: Option<Arc<Self>>,
    },
    Many {
        entries: OrderedMap<TypeId, Arc<dyn Any + Send + Sync>>,
        parent: Option<Arc<Self>>,
    },
}

impl fmt::Debug for LocalContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut layers = 0usize;
        let mut entries = 0usize;
        let mut cur = self.head.as_deref();
        while let Some(node) = cur {
            layers += 1;
            match node {
                LocalNode::Single { parent, .. } => {
                    entries += 1;
                    cur = parent.as_deref();
                }
                LocalNode::Many {
                    entries: map,
                    parent,
                } => {
                    entries += map.len();
                    cur = parent.as_deref();
                }
            }
        }
        f.debug_struct("LocalContext")
            .field("layers", &layers)
            .field("entries", &entries)
            .finish()
    }
}

impl LocalContext {
    /// Create an empty `LocalContext`.
    #[inline]
    pub const fn new() -> Self {
        Self { head: None }
    }

    /// Alias for [`LocalContext::new`] emphasizing replacement/clearing intent.
    #[inline]
    pub const fn empty() -> Self {
        Self { head: None }
    }

    /// Return `true` if no local context entries are present.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    /// Builder-style: layer `value` on top of `self`, shadowing any existing
    /// value of type `T`.
    #[inline]
    pub fn with<T: Send + Sync + 'static>(self, value: T) -> Self {
        self.with_arc(Arc::new(value))
    }

    /// Builder-style: layer an already `Arc`-wrapped value on top of `self`.
    #[inline]
    pub fn with_arc<T: Send + Sync + 'static>(self, value: Arc<T>) -> Self {
        Self {
            head: Some(Arc::new(LocalNode::Single {
                type_id: TypeId::of::<T>(),
                value,
                parent: self.head,
            })),
        }
    }

    /// Non-consuming variant of [`LocalContext::with`]: returns a new
    /// `LocalContext` sharing `self`'s chain with `value` layered on top.
    #[inline]
    pub fn extended<T: Send + Sync + 'static>(&self, value: T) -> Self {
        self.extended_arc(Arc::new(value))
    }

    /// Non-consuming variant of [`LocalContext::with_arc`].
    #[inline]
    pub fn extended_arc<T: Send + Sync + 'static>(&self, value: Arc<T>) -> Self {
        Self {
            head: Some(Arc::new(LocalNode::Single {
                type_id: TypeId::of::<T>(),
                value,
                parent: self.head.clone(),
            })),
        }
    }

    /// Layer `value` onto `self` in place, shadowing any existing value of
    /// type `T`.
    #[inline]
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) -> &mut Self {
        self.insert_arc(Arc::new(value))
    }

    /// Layer an already `Arc`-wrapped value onto `self` in place.
    #[inline]
    pub fn insert_arc<T: Send + Sync + 'static>(&mut self, value: Arc<T>) -> &mut Self {
        let parent = self.head.take();
        self.head = Some(Arc::new(LocalNode::Single {
            type_id: TypeId::of::<T>(),
            value,
            parent,
        }));
        self
    }

    /// Retrieve a reference to the nearest (most deeply nested) value of type `T`.
    #[inline]
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        let target = TypeId::of::<T>();
        let mut cur = self.head.as_deref();
        while let Some(node) = cur {
            match node {
                LocalNode::Single {
                    type_id,
                    value,
                    parent,
                } => {
                    if *type_id == target
                        && let Some(v) = value.downcast_ref::<T>()
                    {
                        return Some(v);
                    }
                    cur = parent.as_deref();
                }
                LocalNode::Many { entries, parent } => {
                    if let Some(v) = entries.get(&target).and_then(|v| v.downcast_ref::<T>()) {
                        return Some(v);
                    }
                    cur = parent.as_deref();
                }
            }
        }
        None
    }

    /// Retrieve a cloned `Arc<T>` for the nearest value of type `T`.
    #[inline]
    pub fn get_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        let target = TypeId::of::<T>();
        let mut cur = self.head.as_deref();
        while let Some(node) = cur {
            match node {
                LocalNode::Single {
                    type_id,
                    value,
                    parent,
                } => {
                    if *type_id == target
                        && let Ok(v) = Arc::clone(value).downcast::<T>()
                    {
                        return Some(v);
                    }
                    cur = parent.as_deref();
                }
                LocalNode::Many { entries, parent } => {
                    if let Some(v) = entries
                        .get(&target)
                        .and_then(|v| Arc::clone(v).downcast::<T>().ok())
                    {
                        return Some(v);
                    }
                    cur = parent.as_deref();
                }
            }
        }
        None
    }

    /// Apply a [`LocalContextUpdate`] on top of `self`, returning the child
    /// subtree's [`LocalContext`].
    #[inline]
    pub fn apply(&self, update: LocalContextUpdate) -> Self {
        match update {
            LocalContextUpdate::ExtendOne { type_id, value } => Self {
                head: Some(Arc::new(LocalNode::Single {
                    type_id,
                    value,
                    parent: self.head.clone(),
                })),
            },
            LocalContextUpdate::ExtendMany(entries) => {
                if entries.is_empty() {
                    self.clone()
                } else {
                    Self {
                        head: Some(Arc::new(LocalNode::Many {
                            entries,
                            parent: self.head.clone(),
                        })),
                    }
                }
            }
            LocalContextUpdate::Replace(ctx) => ctx,
        }
    }

    /// Borrowed variant of [`LocalContext::apply`].
    #[inline]
    pub fn apply_ref(&self, update: &LocalContextUpdate) -> Self {
        self.apply(update.clone())
    }
}

/// A local-context transition attached to a resolved value for its child
/// subtree.
#[derive(Clone)]
pub enum LocalContextUpdate {
    /// Layer one typed value on top of the inherited [`LocalContext`].
    ExtendOne {
        /// Concrete Rust [`TypeId`] of `value`.
        type_id: TypeId,
        /// The stored value.
        value: Arc<dyn Any + Send + Sync>,
    },
    /// Layer multiple typed values on top of the inherited [`LocalContext`].
    ExtendMany(OrderedMap<TypeId, Arc<dyn Any + Send + Sync>>),
    /// Replace the inherited [`LocalContext`] completely (use
    /// [`LocalContext::empty`] to clear all inherited entries).
    Replace(LocalContext),
}

impl fmt::Debug for LocalContextUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExtendOne { .. } => f.debug_struct("ExtendOne").finish(),
            Self::ExtendMany(entries) => f
                .debug_struct("ExtendMany")
                .field("entry_count", &entries.len())
                .finish(),
            Self::Replace(ctx) => f.debug_tuple("Replace").field(ctx).finish(),
        }
    }
}

impl LocalContextUpdate {
    /// Extend the inherited [`LocalContext`] with `value`.
    #[inline]
    pub fn extend<T: Send + Sync + 'static>(value: T) -> Self {
        Self::extend_arc(Arc::new(value))
    }

    /// Extend the inherited [`LocalContext`] with an `Arc<T>`.
    #[inline]
    pub fn extend_arc<T: Send + Sync + 'static>(value: Arc<T>) -> Self {
        Self::ExtendOne {
            type_id: TypeId::of::<T>(),
            value,
        }
    }

    /// Replace the inherited [`LocalContext`] with `ctx`.
    #[inline]
    pub const fn replace(ctx: LocalContext) -> Self {
        Self::Replace(ctx)
    }

    /// Clear all inherited [`LocalContext`] entries for this subtree.
    #[inline]
    pub const fn clear() -> Self {
        Self::Replace(LocalContext::empty())
    }

    /// Layer an additional typed value onto this update.
    pub fn and_with<T: Send + Sync + 'static>(self, value: T) -> Self {
        self.and_with_arc(Arc::new(value))
    }

    /// Layer an additional `Arc<T>` onto this update.
    pub fn and_with_arc<T: Send + Sync + 'static>(self, value: Arc<T>) -> Self {
        let new_id = TypeId::of::<T>();
        let new_val: Arc<dyn Any + Send + Sync> = value;
        match self {
            Self::ExtendOne {
                type_id,
                value: prev,
            } => {
                if type_id == new_id {
                    Self::ExtendOne {
                        type_id: new_id,
                        value: new_val,
                    }
                } else {
                    let mut map = OrderedMap::with_capacity(2);
                    map.push_unique(type_id, prev);
                    map.push_unique(new_id, new_val);
                    Self::ExtendMany(map)
                }
            }
            Self::ExtendMany(mut map) => {
                map.insert(new_id, new_val);
                Self::ExtendMany(map)
            }
            Self::Replace(ctx) => Self::Replace(LocalContext {
                head: Some(Arc::new(LocalNode::Single {
                    type_id: new_id,
                    value: new_val,
                    parent: ctx.head,
                })),
            }),
        }
    }

    /// Compose two updates so `outer` is applied on top of `inner`.
    pub fn compose(inner: Self, outer: Self) -> Self {
        match (inner, outer) {
            (_, Self::Replace(ctx)) => Self::Replace(ctx),
            (Self::Replace(ctx), other) => Self::Replace(ctx.apply(other)),
            (
                Self::ExtendOne {
                    type_id: id1,
                    value: v1,
                },
                Self::ExtendOne {
                    type_id: id2,
                    value: v2,
                },
            ) => {
                if id1 == id2 {
                    Self::ExtendOne {
                        type_id: id2,
                        value: v2,
                    }
                } else {
                    let mut map = OrderedMap::with_capacity(2);
                    map.push_unique(id1, v1);
                    map.push_unique(id2, v2);
                    Self::ExtendMany(map)
                }
            }
            (Self::ExtendOne { type_id, value }, Self::ExtendMany(other)) => {
                let mut map = OrderedMap::with_capacity(other.len() + 1);
                map.push_unique(type_id, value);
                for (k, v) in other {
                    map.insert(k, v);
                }
                Self::ExtendMany(map)
            }
            (Self::ExtendMany(mut map), Self::ExtendOne { type_id, value }) => {
                map.insert(type_id, value);
                Self::ExtendMany(map)
            }
            (Self::ExtendMany(mut map), Self::ExtendMany(other)) => {
                for (k, v) in other {
                    map.insert(k, v);
                }
                Self::ExtendMany(map)
            }
        }
    }
}

/// Tree of local-context updates mirroring a resolved [`Value`] only at nodes
/// where local context is attached (supports both field-level and recursive
/// per-list-item local context).
#[derive(Clone, Debug)]
pub enum LocalContextTree {
    /// Apply `update` to the current [`LocalContext`] for this value's subtree,
    /// with optional per-element updates if the value is a [`Value::List`].
    Scoped {
        /// Update applied at this value.
        update: LocalContextUpdate,
        /// Optional per-element updates for a list value.
        items: Option<Box<[Option<Self>]>>,
    },
    /// Keep the inherited [`LocalContext`] at this list level, applying
    /// per-element updates to individual list elements.
    List(Box<[Option<Self>]>),
}

impl LocalContextTree {
    /// Create a scoped update with no per-item list updates.
    #[inline]
    pub const fn scoped(update: LocalContextUpdate) -> Self {
        Self::Scoped {
            update,
            items: None,
        }
    }

    /// Create a list tree from per-element updates, returning `None` if every
    /// element is `None` (avoiding heap allocation when no item sets context).
    pub fn list(items: Vec<Option<Self>>) -> Option<Self> {
        if items.iter().any(Option::is_some) {
            Some(Self::List(items.into_boxed_slice()))
        } else {
            None
        }
    }

    /// Apply `outer` on top of an optional inner [`LocalContextTree`].
    pub fn wrap(outer: LocalContextUpdate, inner: Option<Box<Self>>) -> Self {
        match inner.map(|b| *b) {
            None => Self::Scoped {
                update: outer,
                items: None,
            },
            Some(Self::List(items)) => Self::Scoped {
                update: outer,
                items: Some(items),
            },
            Some(Self::Scoped { update, items }) => Self::Scoped {
                update: LocalContextUpdate::compose(update, outer),
                items,
            },
        }
    }

    /// Apply this tree's node-level update (if any) to `base`, returning the
    /// active [`LocalContext`] for this value and any per-element list updates.
    #[inline]
    pub fn split_for_value(
        self,
        base: &LocalContext,
    ) -> (LocalContext, Option<Box<[Option<Self>]>>) {
        match self {
            Self::Scoped { update, items } => (base.apply(update), items),
            Self::List(items) => (base.clone(), Some(items)),
        }
    }

    /// Borrowed variant of [`LocalContextTree::split_for_value`].
    #[inline]
    pub fn split_for_value_ref(
        &self,
        base: &LocalContext,
    ) -> (LocalContext, Option<&[Option<Self>]>) {
        match self {
            Self::Scoped { update, items } => (base.apply_ref(update), items.as_deref()),
            Self::List(items) => (base.clone(), Some(items.as_ref())),
        }
    }
}

/// Output of a [`crate::FieldResolver`], [`crate::EventStream`], or
/// [`crate::incremental::ItemStream`]: a GraphQL [`Value`] paired with an
/// optional [`LocalContextTree`] to propagate into child selection sets.
#[derive(Debug, Clone)]
pub struct ResolvedValue {
    /// The resolved GraphQL runtime value.
    pub value: Value,
    /// Optional local-context update(s) for this value's subtree.
    pub local_context: Option<Box<LocalContextTree>>,
}

impl Default for ResolvedValue {
    #[inline]
    fn default() -> Self {
        Self::new(Value::Null)
    }
}

impl From<Value> for ResolvedValue {
    #[inline]
    fn from(value: Value) -> Self {
        Self::new(value)
    }
}

impl ResolvedValue {
    /// Wrap a plain [`Value`] with no local-context update (zero allocation).
    #[inline]
    pub const fn new(value: Value) -> Self {
        Self {
            value,
            local_context: None,
        }
    }

    /// Construct a `ResolvedValue` with an explicit [`LocalContextTree`].
    #[inline]
    pub const fn with_tree(value: Value, local_context: Option<Box<LocalContextTree>>) -> Self {
        Self {
            value,
            local_context,
        }
    }

    /// Layer a typed local-context value onto this resolved value's subtree.
    #[inline]
    pub fn with_local<T: Send + Sync + 'static>(self, local: T) -> Self {
        self.with_update(LocalContextUpdate::extend(local))
    }

    /// Layer an `Arc<T>` local-context value onto this resolved value's subtree.
    #[inline]
    pub fn with_local_arc<T: Send + Sync + 'static>(self, local: Arc<T>) -> Self {
        self.with_update(LocalContextUpdate::extend_arc(local))
    }

    /// Replace the inherited [`LocalContext`] for this resolved value's subtree.
    #[inline]
    pub fn replace_local(self, local: LocalContext) -> Self {
        self.with_update(LocalContextUpdate::replace(local))
    }

    /// Clear all inherited [`LocalContext`] entries for this resolved value's
    /// subtree.
    #[inline]
    pub fn clear_local(self) -> Self {
        self.with_update(LocalContextUpdate::clear())
    }

    /// Apply a [`LocalContextUpdate`] on top of any local context already
    /// attached to `self`.
    #[inline]
    pub fn with_update(self, update: LocalContextUpdate) -> Self {
        Self {
            value: self.value,
            local_context: Some(Box::new(LocalContextTree::wrap(update, self.local_context))),
        }
    }

    /// Transform the underlying [`Value`] while preserving any attached
    /// local-context tree.
    #[inline]
    pub fn map_value(self, f: impl FnOnce(Value) -> Value) -> Self {
        Self {
            value: f(self.value),
            local_context: self.local_context,
        }
    }
}
