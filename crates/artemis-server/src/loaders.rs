//! Dataloader registration: factories registered once on the builder and
//! instantiated into a fresh [`LoaderRegistry`] for every request.

use std::any::{TypeId, type_name};
use std::fmt;
use std::hash::Hash;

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
        Self::Type(TypeId::of::<DataLoader<K, L>>(), type_name::<L>())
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

type Install = dyn Fn(&RequestData, &mut LoaderRegistry) + Send + Sync;

/// A registered loader: creates the request's `DataLoader` and adds it to
/// the request's registry.
pub(crate) struct LoaderFactory {
    pub(crate) key: LoaderKey,
    install: Box<Install>,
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
            install: Box::new(move |data, registry| {
                registry.register(f(data));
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
            install: Box::new(move |data, registry| {
                registry.register_named(registered.clone(), f(data));
            }),
        }
    }

    pub(crate) fn install(&self, data: &RequestData, registry: &mut LoaderRegistry) {
        (self.install)(data, registry);
    }
}
