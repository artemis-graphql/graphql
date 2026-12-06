//! Incremental delivery: `@defer` and `@stream`.
//!
//! With [`SchemaBuilder::incremental_delivery`](crate::SchemaBuilder::incremental_delivery)
//! enabled, the schema defines the two directives of the GraphQL incremental
//! delivery RFC and [`execute_incremental`] (or [`crate::subscribe`], for a
//! query or mutation) answers an operation using them with a
//! [`ResponseStream`]: the initial result, then one payload per batch of
//! deferred fragments and streamed items that completed.
//!
//! ```
//! use artemis_core::{ExecutionRequest, SchemaBuilder, Value, execute_incremental};
//!
//! let schema = SchemaBuilder::new()
//!     .add_sdl("type Query { fast: String! slow: String! }")
//!     .incremental_delivery(true)
//!     .sync_resolver("Query", "fast", |_| Ok(Value::from("now")))
//!     .sync_resolver("Query", "slow", |_| Ok(Value::from("later")))
//!     .build()
//!     .unwrap();
//!
//! let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
//! rt.block_on(async {
//!     let request = ExecutionRequest::new("{ fast ... @defer(label: \"d\") { slow } }");
//!     let mut stream = execute_incremental(&schema, request).await.unwrap();
//!     let first = stream.next().await.unwrap();
//!     assert_eq!(
//!         first.to_json_string(),
//!         r#"{"data":{"fast":"now"},"pending":[{"id":"0","path":[],"label":"d"}],"hasNext":true}"#
//!     );
//!     let second = stream.next().await.unwrap();
//!     assert_eq!(
//!         second.to_json_string(),
//!         r#"{"incremental":[{"id":"0","data":{"slow":"later"}}],"completed":[{"id":"0"}],"hasNext":false}"#
//!     );
//!     assert!(stream.next().await.is_none());
//! });
//! ```
//!
//! # The format
//!
//! Payloads follow the current incremental delivery format
//! (`pending` / `incremental` / `completed` / `hasNext`, as implemented by
//! graphql-js 17); see [`IncrementalParts`] and the [`wire`] module, the
//! only place that knows the format.
//!
//! # Execution model
//!
//! - **Opt-in, zero cost when unused.** Without the option, `@defer` and
//!   `@stream` do not exist and validation rejects them as unknown. With it,
//!   an operation whose directives are all disabled (`if: false`) or
//!   absent executes on the ordinary executor and its response is
//!   byte-identical to [`crate::execute`]'s.
//! - **[`crate::execute`] ignores the directives**: it returns the complete,
//!   merged result in one response (what a client that cannot receive a
//!   stream gets). So do subscriptions, whose events never defer or stream
//!   (validation only allows the directives there with an `if` that can be
//!   `false`, or under a selection that `@skip` / `@include` can skip, as
//!   graphql-js 17 does).
//! - **Deferred work starts once announced.** A deferred fragment's fields
//!   run only after the payload announcing it (`pending`) was produced, so
//!   they never delay the initial result; a fragment nested in a deferred
//!   fragment waits for its parent. Fields shared by deferred and
//!   non-deferred selections execute once, with the earliest selection
//!   (deduplication); fields shared by several deferred fragments execute
//!   once and are delivered once.
//! - **Errors** stay inside the unit that raised them: a null bubbling out
//!   of a deferred fragment's fields stops at the fragment (its `completed`
//!   entry carries the errors and it delivers no data); a non-null streamed
//!   item that errors ends the stream the same way.
//! - **Cancellation.** Work whose place in the response disappeared (a null
//!   bubbled above it, its parent fragment failed) is dropped as soon as
//!   that is known, with its async item streams; dropping the
//!   [`ResponseStream`] drops everything still pending.
//! - **Each initial result, deferred grouped field set and streamed item
//!   batch is one execution** for [`crate::Instrumentation`]: its own
//!   [`crate::ExecutionId`], execute hooks (start, then exactly one of end or
//!   cancelled), field hooks and errors. The request's
//!   [`crate::BatchDispatcher`] drives all of them: loads queued by
//!   concurrently running deferred fragments batch together.

mod exec;
mod lifecycle;
pub mod list_stream;
mod plan;
mod publisher;
pub mod wire;

use std::ops::Deref;
use std::sync::atomic::AtomicUsize;

use artemis_parser as ast;

pub use list_stream::{
    AsyncListStreamer, ItemStream, ListStreamFuture, ListStreamResolver, SyncListStreamer,
    item_stream,
};
pub use wire::{CompletedResult, IncrementalParts, IncrementalResult, PendingResult};

pub(crate) use plan::Analysis;

use crate::error::GraphQLError;
use crate::executor::{
    ExecutionRequest, ExecutionResponse, OperationEnv, ValueInput, execute_operation,
    index_fragments, parse_request, prepare_operation,
};
use crate::map::OrderedMap;
use crate::subscription::{ResponseStream, SubscribeResult};
use crate::types::Schema;
use crate::value::Value;
use exec::OpCtx;
use publisher::{Emitter, IncrementalStream, publish};

/// The request error [`execute_incremental`] returns for a subscription.
pub const INCREMENTAL_NOT_FOR_SUBSCRIPTIONS: &str = "The operation is a subscription: execute \
     it with `subscribe`, which streams one response per event.";

/// Parse, validate and execute a query or mutation with incremental
/// delivery (see the [module docs](self)).
///
/// - With an active `@defer` or `@stream`, the stream yields the initial
///   result (`hasNext: true`, `pending` announcing the deferred fragments
///   and streams) and then one subsequent payload per batch of results,
///   the last with `hasNext: false`.
/// - Otherwise (the schema does not enable incremental delivery, no
///   directive is present, or every one is disabled with `if: false`), the
///   stream yields the single complete response, exactly as
///   [`crate::execute`] would produce it.
/// - A request error (parse, validation, operation selection, variable
///   coercion, a subscription operation) is `Err`, with a response without
///   `data`.
///
/// The stream follows the [`ResponseStream`] contract: payloads are
/// produced as the consumer polls, a slow consumer is never buffered for,
/// and dropping the stream (or [`ResponseStream::close`]) cancels
/// everything still pending at once.
///
/// `schema` is `&Schema` (the stream borrows it) or a shared handle such as
/// `Arc<Schema>` (the stream is `'static`).
#[allow(clippy::result_large_err)]
pub async fn execute_incremental<'s, S>(schema: S, request: ExecutionRequest) -> SubscribeResult<'s>
where
    S: Deref<Target = Schema> + Send + Sync + 's,
{
    let document = parse_request(&request)?;
    let prepared = prepare_operation(&schema, &document, Some(&request.query), &request)?;
    if prepared.operation.operation_type == ast::OperationType::Subscription {
        return Err(ExecutionResponse::from_errors(vec![GraphQLError::new(
            INCREMENTAL_NOT_FOR_SUBSCRIPTIONS,
        )]));
    }
    let analysis = analyse(&schema, &prepared);
    if let Some(analysis) = analysis {
        let index = prepared.index;
        let variables = prepared.variables;
        return Ok(response_stream(
            schema, request, document, index, variables, analysis,
        ));
    }
    let env = OperationEnv::of(&request);
    let response = execute_operation(
        &schema,
        &document,
        Some(&request.query),
        prepared.operation,
        &prepared.fragments,
        &prepared.variables,
        &env,
        ValueInput::Borrowed(&request.root_value),
    )
    .await;
    if response.data.is_some() {
        Ok(ResponseStream::once(response))
    } else {
        Err(response)
    }
}

/// The analysis of a prepared query or mutation if it executes
/// incrementally (the schema enables it and a directive is active).
pub(crate) fn analyse(
    schema: &Schema,
    prepared: &crate::executor::PreparedOperation<'_>,
) -> Option<Analysis> {
    if !schema.supports_incremental_delivery() || prepared.saw_incremental == Some(false) {
        return None;
    }
    let analysis = Analysis::of(prepared.operation, &prepared.fragments, &prepared.variables);
    analysis.active.then_some(analysis)
}

/// The response stream of an operation that executes incrementally.
///
/// `analysis` ran on `document` (it identifies nodes by address, which do
/// not move with the document: they live in its heap-allocated vectors).
pub(crate) fn response_stream<'s, S>(
    schema: S,
    request: ExecutionRequest,
    document: ast::Document,
    index: usize,
    variables: OrderedMap<String, Value>,
    analysis: Analysis,
) -> ResponseStream<'s>
where
    S: Deref<Target = Schema> + Send + Sync + 's,
{
    let emitter = Emitter::new();
    let out = emitter.clone();
    let publisher = Box::pin(async move {
        let ExecutionRequest {
            query,
            operation_name,
            root_value,
            data,
            resolvers,
            dispatcher,
            instrumentations,
            ..
        } = request;
        let ast::Definition::Operation(operation) = &document.definitions[index] else {
            unreachable!("prepare_operation selected an operation definition");
        };
        let fragments = index_fragments(&document);
        let op = OpCtx {
            schema: &schema,
            source: Some(&query),
            document: &document,
            operation,
            fragments: &fragments,
            variables: &variables,
            data: &data,
            resolvers: resolvers.as_deref(),
            instrumentations: &instrumentations,
            operation_name: operation_name.as_deref(),
            analysis: &analysis,
            next_key: AtomicUsize::new(0),
        };
        publish(&op, &root_value, dispatcher, &out).await;
    });
    ResponseStream::new(IncrementalStream::new(publisher, emitter))
}
