//! A standalone, runtime-agnostic `DataLoader` implementation for Rust.
//!
//! `artemis-dataloader` provides per-request batching, deduplication, caching,
//! priming/clearing, and an explicit `dispatch()` / `dispatch_all()` execution model
//! (no hidden background timers or runtime coupling).
//!
//! # Core concepts
//!
//! - [`BatchLoader`]: trait implemented by data sources to fetch a batch of keys at once,
//!   returning a `HashMap<Self::Key, Self::Value>`.
//! - [`DataLoader`]: per-request loader handle with [`DataLoader::load`],
//!   [`DataLoader::load_many`], [`DataLoader::prime`], [`DataLoader::clear`], and
//!   [`DataLoader::dispatch`].
//! - [`LoaderConfig`]: configures caching, in-batch deduplication, error caching, and
//!   maximum batch size splitting.
//! - [`LoaderRegistry`]: standalone request-scoped registry holding heterogeneous
//!   [`DataLoader`]s and driving concurrent [`LoaderRegistry::dispatch_all`] waves.
//!
//! # Explicit dispatch
//!
//! Calling [`DataLoader::load`] enqueues the key immediately (synchronously) and returns
//! a [`LoadFuture`] that resolves once [`DataLoader::dispatch`] (or
//! [`LoaderRegistry::dispatch_all`]) executes the queued batch. Cache hits resolve
//! immediately on the first poll without touching the queue.
//!
//! # Example
//!
//! ```
//! use std::collections::HashMap;
//! use std::future::Future;
//!
//! use artemis_dataloader::{BatchLoader, DataLoader};
//!
//! struct Squares;
//!
//! impl BatchLoader for Squares {
//!     type Key = u64;
//!     type Value = u64;
//!     type Error = std::convert::Infallible;
//!
//!     fn load_batch(&self, keys: &[u64]) -> impl Future<Output = Result<HashMap<u64, u64>, Self::Error>> + Send {
//!         std::future::ready(Ok(keys.iter().map(|&k| (k, k * k)).collect()))
//!     }
//! }
//!
//! let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
//! let loader = DataLoader::new(Squares);
//! // Loading only queues the keys (deduplicated)...
//! let (a, b, again) = (loader.load(3), loader.load(4), loader.load(3));
//! assert_eq!(loader.pending_len(), 2);
//! // ...one dispatch sends them in one batch...
//! assert_eq!(rt.block_on(loader.dispatch()), 2);
//! // ...and every future is then ready.
//! assert_eq!(rt.block_on(a).unwrap(), Some(9));
//! assert_eq!(rt.block_on(b).unwrap(), Some(16));
//! assert_eq!(rt.block_on(again).unwrap(), Some(9));
//! ```

mod hash;
mod join;
mod lifecycle;
mod loader;
mod registry;
mod slot;

pub use loader::{BatchLoader, DataLoader, DispatchFuture, Dispatchable, LoaderConfig};
pub use registry::LoaderRegistry;
pub use slot::{LoadFuture, LoadManyFuture, LoadManyOrderedFuture};
