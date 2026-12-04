//! Shared internal benchmark helpers for Artemis crates.
//!
//! Provides:
//! - [`alloc`]: deterministic global allocation counting (`CountingAllocator`)
//! - [`latency`]: `hdrhistogram`-backed tail-latency recording and reporting
//! - [`corpora`]: deterministic, reproducible workload generators

pub mod alloc;
pub mod corpora;
pub mod latency;
