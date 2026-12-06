//! The incremental suites again, with every fast path of the incremental
//! executor forced off (`IncrementalPathProbe::force_general`, applied by
//! `incremental_support`). Their payloads are pinned, so passing both here
//! and in their own targets (where the fast paths run wherever they are
//! eligible) shows the two give the pinned payload sequences for every case
//! in them. See `incremental_equivalence.rs`.

// Each included suite declares its own `mod incremental_support;`.
#![allow(clippy::duplicate_mod)]

/// Read by `incremental_support`.
const FORCE_GENERAL: bool = true;

#[path = "incremental_defer.rs"]
mod incremental_defer_cases;

#[path = "incremental_stream.rs"]
mod incremental_stream_cases;

#[path = "incremental_states.rs"]
mod incremental_states_cases;
