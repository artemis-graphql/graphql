//! `execute_incremental` and `subscribe` for the incremental suites, with
//! every fast path of the incremental executor forced off when the
//! including test crate sets `FORCE_GENERAL`
//! (`incremental_on_general.rs` re-runs the suites that way, so their pinned
//! payloads check both the fast paths and the general incremental
//! executor). See `incremental_equivalence.rs`.

#![allow(dead_code, unreachable_pub)]

use std::ops::Deref;

use artemis_core::incremental::__private::IncrementalPathProbe;
use artemis_core::{ExecutionRequest, Schema, SubscribeResult};

fn prepare(request: &mut ExecutionRequest) {
    if crate::FORCE_GENERAL {
        request.data.insert(IncrementalPathProbe::force_general());
    }
}

/// [`artemis_core::execute_incremental`], forced onto the general path when
/// `crate::FORCE_GENERAL`.
#[allow(clippy::result_large_err)]
pub async fn execute_incremental<'s, S>(
    schema: S,
    mut request: ExecutionRequest,
) -> SubscribeResult<'s>
where
    S: Deref<Target = Schema> + Send + Sync + 's,
{
    prepare(&mut request);
    artemis_core::execute_incremental(schema, request).await
}

/// [`artemis_core::subscribe`], forced onto the general path when
/// `crate::FORCE_GENERAL`.
#[allow(clippy::result_large_err)]
pub async fn subscribe<'s, S>(schema: S, mut request: ExecutionRequest) -> SubscribeResult<'s>
where
    S: Deref<Target = Schema> + Send + Sync + 's,
{
    prepare(&mut request);
    artemis_core::subscribe(schema, request).await
}
