//! OpenTelemetry semantic convention and Artemis extension constants for
//! GraphQL tracing spans.
//!
//! # OpenTelemetry semantic conventions
//!
//! The following constants come from the OpenTelemetry semantic conventions
//! (`open-telemetry/semantic-conventions`, `docs/graphql/graphql-spans.md`,
//! `docs/registry/attributes/graphql.md`, `docs/general/recording-errors.md`,
//! and exception attributes, commit
//! `17ef7b6fa65f6a07a6014f170ddbf86d12d2920e`, fetched 2026-12-06):
//!
//! - Request span attributes: [`GRAPHQL_OPERATION_TYPE`],
//!   [`GRAPHQL_OPERATION_NAME`], [`GRAPHQL_DOCUMENT`]
//! - Fallback request span name: [`SPAN_REQUEST_FALLBACK`]
//! - Error attributes: [`ERROR_TYPE`], [`EXCEPTION_MESSAGE`]
//!
//! # Artemis extensions
//!
//! The remaining constants are Artemis-specific extensions not defined by the
//! OpenTelemetry specification:
//!
//! - Phase and subscription child span names: [`SPAN_PARSE`],
//!   [`SPAN_VALIDATE`], [`SPAN_SUBSCRIBE`], [`SPAN_EXECUTE`],
//!   [`SPAN_SUBSCRIPTION_EVENT`]
//! - Opt-in field span attributes: [`GRAPHQL_FIELD_NAME`],
//!   [`GRAPHQL_FIELD_PARENT_TYPE`], [`GRAPHQL_FIELD_RETURN_TYPE`],
//!   [`GRAPHQL_FIELD_PATH`]
//! - Error event name and attributes: [`EVENT_GRAPHQL_ERROR`],
//!   [`GRAPHQL_ERROR_PATH`], [`GRAPHQL_ERROR_CODE`]
//! - Cancellation attribute: [`GRAPHQL_CANCELLED`]

/// The type of GraphQL operation being executed (`"query"`, `"mutation"`,
/// `"subscription"`).
///
/// Requirement level: Recommended.
pub const GRAPHQL_OPERATION_TYPE: &str = "graphql.operation.type";

/// The name of the GraphQL operation being executed (for example
/// `"findBookById"`).
///
/// Requirement level: Recommended.
pub const GRAPHQL_OPERATION_NAME: &str = "graphql.operation.name";

/// The GraphQL document being executed (opt-in; literals should be redacted).
///
/// Requirement level: Opt-In.
pub const GRAPHQL_DOCUMENT: &str = "graphql.document";

/// Standard error classification attribute (`docs/general/recording-errors.md`).
pub const ERROR_TYPE: &str = "error.type";

/// `error.type` value recorded on failed `graphql.parse` spans.
pub const ERROR_TYPE_PARSE: &str = "graphql.parse";

/// `error.type` value recorded on failed `graphql.validate` spans.
pub const ERROR_TYPE_VALIDATE: &str = "graphql.validate";

/// `error.type` value recorded on failed `graphql.subscribe` spans.
pub const ERROR_TYPE_SUBSCRIBE: &str = "graphql.subscribe";

/// `error.type` value recorded on failed `graphql.execute` /
/// `graphql.subscription.event` spans.
pub const ERROR_TYPE_EXECUTE: &str = "graphql.execute";

/// `error.type` value recorded on failed field spans.
pub const ERROR_TYPE_FIELD: &str = "graphql.field";

/// `error.type` value recorded on failed root request spans.
pub const ERROR_TYPE_REQUEST: &str = "graphql.error";

/// Fallback request span name when `graphql.operation.type` is not available
/// (for example on a parse failure).
pub const SPAN_REQUEST_FALLBACK: &str = "GraphQL Operation";

/// Child span name for the GraphQL parse phase.
pub const SPAN_PARSE: &str = "graphql.parse";

/// Child span name for the GraphQL validation phase.
pub const SPAN_VALIDATE: &str = "graphql.validate";

/// Child span name for subscription stream creation (`CreateSourceEventStream`).
pub const SPAN_SUBSCRIBE: &str = "graphql.subscribe";

/// Child span name for query/mutation operation execution.
pub const SPAN_EXECUTE: &str = "graphql.execute";

/// Child span name for executing a single subscription event.
pub const SPAN_SUBSCRIPTION_EVENT: &str = "graphql.subscription.event";

/// Schema field name attribute on opt-in field spans (Artemis extension).
pub const GRAPHQL_FIELD_NAME: &str = "graphql.field.name";

/// Concrete parent GraphQL type name attribute on opt-in field spans (Artemis extension).
pub const GRAPHQL_FIELD_PARENT_TYPE: &str = "graphql.field.parent_type";

/// Field return type attribute on opt-in field spans (Artemis extension).
pub const GRAPHQL_FIELD_RETURN_TYPE: &str = "graphql.field.return_type";

/// Dot-joined response path attribute on opt-in field spans (Artemis extension).
pub const GRAPHQL_FIELD_PATH: &str = "graphql.field.path";

/// Event name used when recording GraphQL errors on spans.
pub const EVENT_GRAPHQL_ERROR: &str = "graphql.error";

/// Error message attribute recorded on `graphql.error` span events.
pub const EXCEPTION_MESSAGE: &str = "exception.message";

/// Dot-joined error path attribute recorded on `graphql.error` span events.
pub const GRAPHQL_ERROR_PATH: &str = "graphql.error.path";

/// Error `extensions.code` attribute recorded on `graphql.error` span events when present.
pub const GRAPHQL_ERROR_CODE: &str = "graphql.error.code";

/// Boolean attribute set to `true` on spans closed by cancellation.
pub const GRAPHQL_CANCELLED: &str = "graphql.cancelled";
