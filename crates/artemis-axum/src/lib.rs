//! GraphQL-over-HTTP transport for Artemis on [axum].
//!
//! Serves an [`artemis_server::Server`] following the [GraphQL-over-HTTP]
//! specification draft:
//!
//! - **POST** with an `application/json` body
//!   (`{"query", "operationName", "variables", "extensions"}`) and **GET**
//!   (or **HEAD**, answered as GET without content) with the same
//!   parameters in the query string (`variables` and `extensions`
//!   JSON-encoded). Mutations over GET are refused with
//!   `405 Method Not Allowed`.
//! - **Content negotiation** between `application/graphql-response+json`
//!   and legacy `application/json` ([`ResponseFormat`]). A response with
//!   `data` is `200` in the negotiated type; a request error (unparsable or
//!   invalid document, unknown operation, variables that fail coercion —
//!   the response has no `data`) is `400` under both, labelled
//!   `application/graphql-response+json` (the draft answers legacy clients
//!   in `application/json` only for 2xx responses).
//! - **Well-formed errors** for requests that never reach execution
//!   ([`GraphQLRejection`]): malformed JSON, a missing `query`, ill-typed
//!   parameters (`400`), unsupported methods (`405`), unacceptable `Accept`
//!   (`406`), oversized bodies (`413`, configurable), unsupported
//!   `Content-Type` (`415`).
//!
//! Each request goes through one explicit lifecycle (negotiation, method,
//! parameters, context hook, execution), whose transition and reply tables
//! are model-checked (`spec/` in this crate's sources); the order of those
//! steps decides which failure is reported when several apply.
//!
//! Request bodies are decoded with `artemis-core`'s JSON decoder
//! ([`artemis_core::json`]) and responses encoded with its serializer; there
//! is no serde in the stack.
//!
//! # Two ways in
//!
//! [`GraphQL`] is a ready-made [`tower::Service`] you mount at any path
//! with [`axum::Router::route_service`]; a [context hook](GraphQL::context)
//! builds per-request data (auth, headers, tenant) from the HTTP request
//! parts, so `artemis-server` never learns about HTTP:
//!
//! ```
//! use artemis_axum::GraphQL;
//! use artemis_server::{Request, Server};
//! use axum::Router;
//! use axum::http::request::Parts;
//! use tower::ServiceExt;
//!
//! struct Locale(String);
//!
//! let server = Server::builder()
//!     .sdl("type Query { greeting: String! }")
//!     .query("greeting", |ctx| {
//!         Ok(match ctx.data::<Locale>().map(|l| l.0.as_str()) {
//!             Some("fr") => "Bonjour",
//!             _ => "Hello",
//!         })
//!     })
//!     .build()
//!     .expect("valid server");
//!
//! let graphql = GraphQL::new(server).context(|parts: &Parts, request: Request| {
//!     let locale = parts.headers.get("accept-language").and_then(|v| v.to_str().ok());
//!     Ok(request.data(Locale(locale.unwrap_or("en").to_owned())))
//! });
//! let app: Router = Router::new().route_service("/graphql", graphql);
//!
//! // Serve it with `axum::serve(listener, app)`; here, call it in process.
//! let request = axum::http::Request::post("/graphql")
//!     .header("content-type", "application/json")
//!     .header("accept", "application/graphql-response+json")
//!     .header("accept-language", "fr")
//!     .body(axum::body::Body::from(r#"{"query":"{ greeting }"}"#))
//!     .unwrap();
//! let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
//! let response = rt.block_on(app.oneshot(request)).unwrap();
//! assert_eq!(response.status(), 200);
//! assert_eq!(
//!     response.headers()["content-type"],
//!     "application/graphql-response+json; charset=utf-8"
//! );
//! ```
//!
//! For full control — axum extractors for auth or state, custom routing —
//! write your own handler with the [`GraphQLRequest`] extractor and return a
//! [`GraphQLResponse`] (see [`GraphQLRequest`] for an example).
//!
//! # The `GraphiQL` IDE
//!
//! With the `graphiql` cargo feature (off by default), [`GraphQL`] serves
//! the `GraphiQL` IDE to browsers that open the endpoint, and the `graphiql`
//! module provides the page for mounting elsewhere.
//!
//! # Subscriptions and incremental delivery
//!
//! `artemis-server` executes subscriptions as streams
//! (`Server::subscribe`), but this crate has no streaming transport yet:
//! no WebSocket (`graphql-transport-ws`), SSE or multipart incremental
//! delivery (`@defer` / `@stream` are not executed yet either; plan
//! milestone 7). They will be added as sibling modules next to [`GraphQL`],
//! negotiated from the same request decoding and `Accept` handling, each
//! driving and closing `artemis_server::ResponseStream`, without changing
//! the API above. A subscription operation sent over plain `POST` or `GET`
//! today is answered at once with a request error (`400`,
//! `application/graphql-response+json`, message
//! `artemis_core::SUBSCRIPTION_NEEDS_STREAM`), like any other request error:
//! `Server::execute` refuses it before any subscribe resolver runs.
//!
//! [axum]: https://docs.rs/axum
//! [GraphQL-over-HTTP]: https://graphql.github.io/graphql-over-http/draft/

mod extract;
mod format;
#[cfg(feature = "graphiql")]
pub mod graphiql;
mod lifecycle;
mod params;
mod rejection;
mod response;
mod service;
#[cfg(feature = "sse")]
mod sse;
#[cfg(feature = "ws")]
pub mod ws;

pub use extract::GraphQLRequest;
pub use format::{APPLICATION_JSON, GRAPHQL_RESPONSE_JSON, ResponseFormat};
pub use rejection::GraphQLRejection;
pub use response::GraphQLResponse;
pub use service::{DEFAULT_BODY_LIMIT, GraphQL};
