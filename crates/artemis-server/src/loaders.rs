//! Dataloader registration: factories registered once on the builder and
//! instantiated into a fresh [`LoaderRegistry`] for every request.

use std::any::{TypeId, type_name};
use std::fmt;
use std::hash::Hash;
use std::marker::PhantomData;

use artemis_core::RequestData;
use artemis_dataloader::{BatchLoader, DataLoader, LoaderRegistry};

/// How a loader is looked up: by its `(K, L)` type or by name.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum LoaderKey {
    Type(TypeId, &'static str),
    Named(String),
}

impl LoaderKey {
    pub(crate) fn of<K, L>() -> Self
    where
        K: 'static,
        L: BatchLoader<K> + 'static,
    {
        let t = LoaderType::of::<K, L>();
        Self::Type(t.id, t.name)
    }
}

/// The `DataLoader<K, L>` type a loader has (a named loader is looked up by
/// name *and* type, so both must match).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoaderType {
    id: TypeId,
    pub(crate) name: &'static str,
}

impl LoaderType {
    pub(crate) fn of<K, L>() -> Self
    where
        K: 'static,
        L: BatchLoader<K> + 'static,
    {
        Self {
            id: TypeId::of::<DataLoader<K, L>>(),
            name: type_name::<L>(),
        }
    }
}

impl fmt::Display for LoaderKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Type(_, name) => write!(f, "`{name}`"),
            Self::Named(name) => write!(f, "\"{name}\""),
        }
    }
}

/// What a dataloader is looked up by from an entity resolver (borrowed, so
/// checking it allocates nothing).
#[derive(Clone, Copy)]
pub(crate) enum LoaderLookup<'a> {
    Type(LoaderType),
    Named(&'a str),
}

impl LoaderLookup<'_> {
    /// `true` if a loader registered under `key` is the one looked up.
    pub(crate) fn matches(self, key: &LoaderKey) -> bool {
        match (self, key) {
            (Self::Type(t), LoaderKey::Type(id, _)) => t.id == *id,
            (Self::Named(name), LoaderKey::Named(registered)) => name == registered,
            _ => false,
        }
    }
}

impl fmt::Display for LoaderLookup<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Type(t) => write!(f, "`{}`", t.name),
            Self::Named(name) => write!(f, "\"{name}\""),
        }
    }
}

/// Creates the request's `DataLoader` and adds it to the request's
/// registry. A trait object rather than a closure so that its vtable also
/// answers [`Install::loader_type`] without a field per factory.
trait Install: Send + Sync {
    fn install(&self, data: &RequestData, registry: &mut LoaderRegistry);
    fn loader_type(&self) -> LoaderType;
}

struct TypedInstall<K, L, F> {
    f: F,
    _types: PhantomData<fn() -> (K, L)>,
}

impl<K, L, F> Install for TypedInstall<K, L, F>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K> + 'static,
    F: Fn(&RequestData) -> DataLoader<K, L> + Send + Sync + 'static,
{
    fn install(&self, data: &RequestData, registry: &mut LoaderRegistry) {
        registry.register((self.f)(data));
    }

    fn loader_type(&self) -> LoaderType {
        LoaderType::of::<K, L>()
    }
}

struct NamedInstall<K, L, F> {
    name: String,
    f: F,
    _types: PhantomData<fn() -> (K, L)>,
}

impl<K, L, F> Install for NamedInstall<K, L, F>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K> + 'static,
    F: Fn(&RequestData) -> DataLoader<K, L> + Send + Sync + 'static,
{
    fn install(&self, data: &RequestData, registry: &mut LoaderRegistry) {
        registry.register_named(self.name.clone(), (self.f)(data));
    }

    fn loader_type(&self) -> LoaderType {
        LoaderType::of::<K, L>()
    }
}

/// A registered loader: creates the request's `DataLoader` and adds it to
/// the request's registry.
pub(crate) struct LoaderFactory {
    pub(crate) key: LoaderKey,
    install: Box<dyn Install>,
}

impl LoaderFactory {
    pub(crate) fn typed<K, L, F>(f: F) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
        F: Fn(&RequestData) -> DataLoader<K, L> + Send + Sync + 'static,
    {
        Self {
            key: LoaderKey::of::<K, L>(),
            install: Box::new(TypedInstall {
                f,
                _types: PhantomData,
            }),
        }
    }

    pub(crate) fn named<K, L, F>(name: String, f: F) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
        F: Fn(&RequestData) -> DataLoader<K, L> + Send + Sync + 'static,
    {
        let registered = name.clone();
        Self {
            key: LoaderKey::Named(name),
            install: Box::new(NamedInstall {
                name: registered,
                f,
                _types: PhantomData,
            }),
        }
    }

    /// The `DataLoader<K, L>` type this factory creates.
    pub(crate) fn loader_type(&self) -> LoaderType {
        self.install.loader_type()
    }

    pub(crate) fn install(&self, data: &RequestData, registry: &mut LoaderRegistry) {
        self.install.install(data, registry);
    }
}
