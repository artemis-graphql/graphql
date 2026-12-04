//! A standalone, runtime-agnostic `DataLoader` implementation for Rust.
//!
//! `artemis-dataloader` provides per-request batching, deduplication, caching,
//! priming/clearing, and an explicit `dispatch()` / `dispatch_all()` execution model
//! (no hidden background timers or runtime coupling).
//!
//! # Core concepts
//!
//! - [`BatchLoader`]: trait implemented by data sources to fetch a batch of keys at once,
//!   returning a `HashMap<K, Value>`.
//! - [`DataLoader`]: per-request handle with [`DataLoader::load`], [`DataLoader::load_many`],
//!   [`DataLoader::prime`], [`DataLoader::clear`], and [`DataLoader::dispatch`].
//! - [`LoaderConfig`]: configures caching, in-batch deduplication, error caching, and
//!   maximum batch size splitting.
//! - [`LoaderRegistry`]: request-scoped registry holding heterogeneous loaders and driving
//!   concurrent [`LoaderRegistry::dispatch_all`] waves.
//!
//! # Explicit dispatch
//!
//! Calling [`DataLoader::load`] enqueues the key immediately (synchronously) and returns
//! a [`LoadFuture`] that resolves once [`DataLoader::dispatch`] (or
//! [`LoaderRegistry::dispatch_all`]) executes the queued batch. Cache hits resolve
//! immediately on the first poll without touching the queue.

mod hash;
mod join;
mod lifecycle;
mod loader;
mod registry;
mod slot;

pub use loader::{BatchLoader, DataLoader, Dispatchable, LoaderConfig};
pub use registry::LoaderRegistry;
pub use slot::{LoadFuture, LoadManyFuture, LoadManyOrderedFuture};
