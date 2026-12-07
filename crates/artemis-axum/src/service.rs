//! [`GraphQL`]: the GraphQL-over-HTTP `tower::Service`.

use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use artemis_core::{TimeoutFuture, resolve_timeout};
use artemis_server::{
    Request, Server, persisted_query_not_supported_response, request_timeout_response,
};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http::header::CONTENT_LENGTH;
use http::request::Parts;
use http::{HeaderValue, Method};
use http_body_util::{BodyExt, LengthLimitError, Limited};

use crate::extract::{
    GetParams, body_event, decode_get, early_rejection, federated_trace_request, finish_decoding,
    query_event,
};
use crate::lifecycle::{Delivery, Event, Failure, MethodKind, Outcome, Reply, Stage, negotiate};
use crate::params;
use crate::rejection::GraphQLRejection;

/// The default request body limit: 2 MiB (axum's default as well).
pub const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// The default interval of the keep-alive comments of an event stream
/// ([`GraphQL::sse_keep_alive`]): 12 seconds, the `graphql-sse` reference
/// server's.
#[cfg(feature = "sse")]
pub const DEFAULT_SSE_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(12);

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

type SyncContextFn = dyn Fn(&Parts, Request) -> Result<Request, Response> + Send + Sync;
type AsyncContextFn = dyn Fn(Parts, Request) -> BoxFuture<Result<Request, Response>> + Send + Sync;

#[derive(Clone)]
enum ContextHook {
    Sync(Arc<SyncContextFn>),
    Async(Arc<AsyncContextFn>),
}

/// A GraphQL-over-HTTP endpoint for an [`artemis_server::Server`], as a
/// [`tower::Service`] you mount at any path:
///
/// ```
/// use artemis_axum::GraphQL;
/// use artemis_server::{Request, Server, persisted_query_not_supported_response};
/// use axum::Router;
/// use axum::http::request::Parts;
///
/// struct UserId(String);
///
/// let server = Server::builder()
///     .sdl("type Query { me: String }")
///     .query("me", |ctx| Ok(ctx.data::<UserId>().map(|u| u.0.clone())))
///     .build()
///     .unwrap();
///
/// let graphql = GraphQL::new(server)
///     .body_limit(64 * 1024)
///     // Runs for every request after it is decoded, before execution.
///     .context(|parts: &Parts, request: Request| {
///         Ok(match parts.headers.get("x-user-id").and_then(|v| v.to_str().ok()) {
///             Some(id) => request.data(UserId(id.to_owned())),
///             None => request,
///         })
///     });
///
/// let app: Router = Router::new().route_service("/graphql", graphql);
/// # let _ = app;
/// ```
///
/// For each request it:
///
/// 1. negotiates the response from `Accept` (the `GraphiQL` page, with the
///    `graphiql` feature, for a GET without `query` that prefers
///    `text/html`; else [`ResponseFormat::negotiate`](crate::ResponseFormat::negotiate); `406` if neither
///    `application/graphql-response+json` nor `application/json` is
///    acceptable);
/// 2. decodes the parameters: GET and HEAD from the query string (a
///    mutation is rejected with `405` and `Allow: POST`), POST from an
///    `application/json` body (`415` for another `Content-Type`, `413`
///    over [`GraphQL::body_limit`]); other methods get `405` with
///    `Allow: GET, HEAD, POST`; malformed JSON, a missing `query` or
///    ill-typed `variables` / `operationName` / `extensions` get `400`;
/// 3. runs the [context hook](GraphQL::context), if any, which can attach
///    request data from the HTTP request parts or reject the request;
/// 4. executes on the server and encodes the response
///    ([`GraphQLResponse`](crate::GraphQLResponse)): `200` in the negotiated media type with
///    `data`, `400` in `application/graphql-response+json` without (a
///    request error).
///
/// The first step that fails decides the response. Rejections are
/// labelled `application/graphql-response+json` (a `406`,
/// `application/json`); a HEAD request gets GET's status and headers
/// without content.
///
/// # Server-Sent Events
///
/// With the `sse` feature (on by default), a request whose `Accept` lists
/// `text/event-stream` exactly, at least as high as the GraphQL JSON types,
/// is answered with an event stream (GraphQL over SSE, distinct connections
/// mode): any operation — a subscription streams one `next` event per
/// event, a query or mutation one — then a `complete` event. The request is
/// decoded, checked and hooked exactly as above (a malformed request is
/// still a `4xx` with a JSON error body, a mutation over GET still `405`);
/// a GraphQL request error (unparsable or invalid document, unknown
/// operation, variables, a refused subscription) is a `200` event stream
/// with one `next` carrying it, as the protocol requires. Disconnecting
/// cancels the operation (its response stream is dropped with the
/// response body). [`GraphQL::sse`] turns it off; `*/*` and other
/// wildcards never select it, so other clients are unaffected.
///
/// ```
/// # #[cfg(feature = "sse")] {
/// use artemis_axum::GraphQL;
/// use artemis_server::{Server, stream};
/// use http_body_util::BodyExt;
/// use tower::ServiceExt;
///
/// let server = Server::builder()
///     .sdl("type Query { a: Int } type Subscription { ticks: Int! }")
///     .query("a", |_| Ok(1))
///     .subscription("ticks", |_| Ok(stream::iter(0..2)))
///     .build()
///     .unwrap();
///
/// let request = axum::http::Request::post("/graphql")
///     .header("content-type", "application/json")
///     .header("accept", "text/event-stream")
///     .body(axum::body::Body::from(r#"{"query":"subscription { ticks }"}"#))
///     .unwrap();
/// let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
/// let body = rt.block_on(async {
///     let response = GraphQL::new(server).oneshot(request).await.unwrap();
///     assert_eq!(response.headers()["content-type"], "text/event-stream; charset=utf-8");
///     response.into_body().collect().await.unwrap().to_bytes()
/// });
/// assert_eq!(
///     body,
///     ":\n\n\
///      event: next\ndata: {\"data\":{\"ticks\":0}}\n\n\
///      event: next\ndata: {\"data\":{\"ticks\":1}}\n\n\
///      event: complete\ndata:\n\n"
/// );
/// # }
/// ```
///
/// # Incremental delivery (`@defer` and `@stream`)
///
/// With a server that enables
/// [incremental delivery](artemis_server::ServerBuilder::incremental_delivery):
///
/// - a query or mutation whose `Accept` lists `multipart/mixed` exactly, at
///   least as high as the GraphQL JSON types (and above
///   `text/event-stream`, which wins ties), is answered with
///   `200 multipart/mixed; boundary="-"`: the initial result and every
///   subsequent payload as one part each (incremental delivery over HTTP;
///   Apollo Client and Relay send such an `Accept`). A request error is a
///   single `400` GraphQL response, as without multipart; a subscription
///   operation is one ([`artemis_server::Server::execute_incremental`]
///   does not run subscriptions: use SSE or WebSocket). Disconnecting
///   cancels all pending deferred and streamed work. [`GraphQL::multipart`]
///   turns it off.
/// - over SSE (and WebSocket, `artemis_axum::ws`), each payload is one
///   `next` message.
/// - any other `Accept` (`application/json`, `*/*`, …) gets the complete,
///   merged result in one response: a client that cannot read a stream
///   still gets everything, without the directives' effect on timing.
///
/// Cloning is cheap (reference-counted).
#[derive(Clone)]
pub struct GraphQL {
    server: Server,
    body_limit: usize,
    timeout: Option<Duration>,
    context: Option<ContextHook>,
    #[cfg(feature = "graphiql")]
    graphiql: bool,
    multipart: bool,
    #[cfg(feature = "sse")]
    sse: bool,
    #[cfg(feature = "sse")]
    sse_keep_alive: Option<std::time::Duration>,
    #[cfg(feature = "sse")]
    shutdown: Option<crate::Shutdown>,
}

impl fmt::Debug for GraphQL {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("GraphQL");
        s.field("server", &self.server)
            .field("body_limit", &self.body_limit)
            .field("timeout", &self.timeout)
            .field("context", &self.context.is_some())
            .field("multipart", &self.multipart);
        #[cfg(feature = "graphiql")]
        s.field("graphiql", &self.graphiql);
        #[cfg(feature = "sse")]
        s.field("sse", &self.sse)
            .field("sse_keep_alive", &self.sse_keep_alive)
            .field("shutdown", &self.shutdown.is_some());
        s.finish()
    }
}

impl GraphQL {
    /// An endpoint for `server` with the default body limit and no context
    /// hook.
    pub fn new(server: Server) -> Self {
        Self {
            server,
            body_limit: DEFAULT_BODY_LIMIT,
            timeout: None,
            context: None,
            #[cfg(feature = "graphiql")]
            graphiql: true,
            multipart: true,
            #[cfg(feature = "sse")]
            sse: true,
            #[cfg(feature = "sse")]
            sse_keep_alive: Some(DEFAULT_SSE_KEEP_ALIVE),
            #[cfg(feature = "sse")]
            shutdown: None,
        }
    }

    /// The server requests are executed on.
    pub const fn server(&self) -> &Server {
        &self.server
    }

    /// Set the maximum POST body size in bytes (default
    /// [`DEFAULT_BODY_LIMIT`]); larger bodies get `413 Payload Too Large`.
    #[must_use]
    pub const fn body_limit(mut self, limit: usize) -> Self {
        self.body_limit = limit;
        self
    }

    /// Set a per-endpoint HTTP request timeout (default `None`: inherits
    /// [`Server::timeout`]).
    ///
    /// When a timeout is active (either configured here or on [`Server`]), the
    /// deadline starts as soon as the HTTP request arrives and is shared across
    /// reading the POST body (`408 Request Timeout` on expiry), running an
    /// async context hook (`504 Gateway Timeout`), and executing the operation
    /// (`504 Gateway Timeout` for single responses; terminal timeout payload
    /// for in-flight `multipart/mixed` streams).
    ///
    /// Pass `None` to fall back to [`Server::timeout`].
    #[must_use]
    pub const fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set a synchronous context hook. It receives the HTTP request parts
    /// (method, URI, headers, and extensions set by earlier middleware —
    /// e.g. an authenticated user) and the decoded
    /// [`artemis_server::Request`], and returns the request with any
    /// request data attached ([`artemis_server::Request::data`]) — or an
    /// HTTP response to send instead (e.g. `401`).
    ///
    /// Replaces a previously set hook.
    #[must_use]
    pub fn context<F>(mut self, hook: F) -> Self
    where
        F: Fn(&Parts, Request) -> Result<Request, Response> + Send + Sync + 'static,
    {
        self.context = Some(ContextHook::Sync(Arc::new(hook)));
        self
    }

    /// Set an asynchronous context hook (for lookups that await, like
    /// validating a token against a remote service). It takes ownership of
    /// the request parts; see [`GraphQL::context`].
    ///
    /// ```
    /// # use artemis_axum::GraphQL;
    /// # use artemis_server::Server;
    /// use axum::http::StatusCode;
    /// use axum::response::IntoResponse;
    ///
    /// struct User(String);
    ///
    /// async fn verify(token: &str) -> Option<User> {
    ///     (token == "Bearer secret").then(|| User("ada".into()))
    /// }
    ///
    /// # let server = Server::builder().sdl("type Query { a: Int }").query("a", |_| Ok(1)).build().unwrap();
    /// let graphql = GraphQL::new(server).context_async(|parts, request| async move {
    ///     let token = parts.headers.get("authorization").and_then(|v| v.to_str().ok());
    ///     match token {
    ///         None => Ok(request),
    ///         Some(token) => match verify(token).await {
    ///             Some(user) => Ok(request.data(user)),
    ///             None => Err(StatusCode::UNAUTHORIZED.into_response()),
    ///         },
    ///     }
    /// });
    /// ```
    #[must_use]
    pub fn context_async<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(Parts, Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Request, Response>> + Send + 'static,
    {
        self.context = Some(ContextHook::Async(Arc::new(move |parts, request| {
            Box::pin(hook(parts, request))
        })));
        self
    }

    /// Serve the `GraphiQL` IDE to browsers: a `GET` (or `HEAD`) with no
    /// `query` parameter whose `Accept` lists `text/html` at least as high
    /// as the GraphQL media types. On by default when the `graphiql`
    /// feature is enabled.
    #[cfg(feature = "graphiql")]
    #[must_use]
    pub const fn graphiql(mut self, enabled: bool) -> Self {
        self.graphiql = enabled;
        self
    }

    /// Answer queries and mutations whose `Accept` lists `multipart/mixed`
    /// with a multipart response of their incremental delivery payloads
    /// (on by default, see [above](GraphQL#incremental-delivery-defer-and-stream)).
    /// Off, such a request is negotiated as if `multipart/mixed` were not
    /// listed: it gets the complete, merged result in a GraphQL JSON type.
    #[must_use]
    pub const fn multipart(mut self, enabled: bool) -> Self {
        self.multipart = enabled;
        self
    }

    /// Answer requests that accept `text/event-stream` with an event stream
    /// (GraphQL over SSE; on by default, see [above](GraphQL#server-sent-events)).
    /// Off, such a request is negotiated as if `text/event-stream` were not
    /// listed (`406` if nothing else is acceptable).
    #[cfg(feature = "sse")]
    #[must_use]
    pub const fn sse(mut self, enabled: bool) -> Self {
        self.sse = enabled;
        self
    }

    /// Send a keep-alive comment (`:`) on an idle event stream every
    /// `interval` (`None`: never; default [`DEFAULT_SSE_KEEP_ALIVE`]), so
    /// proxies do not time it out.
    #[cfg(feature = "sse")]
    #[must_use]
    pub fn sse_keep_alive(mut self, interval: Option<std::time::Duration>) -> Self {
        self.sse_keep_alive = interval.filter(|d| !d.is_zero());
        self
    }

    /// End every event stream with a `complete` event, and every
    /// `multipart/mixed` response with its close delimiter, when `shutdown`
    /// is triggered (one opened afterwards ends at once), so that
    /// `axum::serve`'s graceful shutdown, which waits for in-flight
    /// responses, finishes; see [`crate::Shutdown`].
    #[cfg(feature = "sse")]
    #[must_use]
    pub fn shutdown(mut self, shutdown: crate::Shutdown) -> Self {
        self.shutdown = Some(shutdown);
        self
    }

    /// Whether event streams may be negotiated.
    #[allow(clippy::unused_self)]
    const fn event_streams(&self) -> bool {
        #[cfg(feature = "sse")]
        {
            self.sse
        }
        #[cfg(not(feature = "sse"))]
        {
            false
        }
    }

    /// Handle one HTTP request.
    ///
    /// The request goes through the explicit lifecycle in
    /// `src/lifecycle.rs` (model-checked by `spec/HttpRequest.tla`): each
    /// step below reports what it observed and the transition table decides
    /// what comes next and what is sent.
    pub async fn handle<B>(&self, request: http::Request<B>) -> Response
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        let (parts, body) = request.into_parts();
        if parts.method == Method::HEAD {
            // RFC 9110 §9.3.2: the response GET would get, without content.
            without_body(self.respond(parts, body).await)
        } else {
            self.respond(parts, body).await
        }
    }

    /// Whether the `GraphiQL` page may answer this request (the page is on,
    /// a GET or HEAD whose query string has no `query`); negotiation then
    /// decides whether it does.
    #[allow(clippy::unused_self)]
    fn page_candidate(&self, method: MethodKind, query_string: Option<&str>) -> bool {
        #[cfg(feature = "graphiql")]
        {
            self.graphiql
                && method == MethodKind::Safe
                && !query_string.is_some_and(params::has_query_key)
        }
        #[cfg(not(feature = "graphiql"))]
        {
            let _ = (method, query_string);
            false
        }
    }

    async fn respond<B>(&self, parts: Parts, body: B) -> Response
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        let effective_timeout = self.timeout.or_else(|| self.server.timeout());
        let budget = effective_timeout.and_then(|t| resolve_timeout(None, Some(t)));
        let timer = if budget.is_some() {
            self.server
                .timer()
                .cloned()
                .or_else(crate::timer::transport_timer)
        } else {
            None
        };

        let method = MethodKind::of(&parts.method);
        let negotiation = negotiate(
            &parts.headers,
            self.page_candidate(method, parts.uri.query()),
            self.event_streams(),
            self.multipart,
        );
        let stage = Stage::Received(method).on(Event::Negotiated(negotiation));
        let (stage, decoded) = match stage {
            Stage::DecodingQuery(_) => {
                let decoded = decode_get(parts.uri.query(), Some(&self.server));
                let Some(event) = query_event(&decoded) else {
                    unreachable!("the check is never pending with a server")
                };
                (stage.on(event), decoded)
            }
            Stage::CheckingContentType(_) => {
                let checked = params::check_content_type(&parts.headers);
                let stage = stage.on(Event::ContentType(checked.is_ok()));
                if let Err(rejection) = checked {
                    (stage, Err(rejection))
                } else {
                    let read_result = if let Some(b) = budget {
                        if b.is_expired() {
                            Err(GraphQLRejection::request_timeout())
                        } else {
                            match TimeoutFuture::new(self.read_body(&parts, body), b, timer.clone())
                                .await
                            {
                                Ok(res) => res,
                                Err(_) => Err(GraphQLRejection::request_timeout()),
                            }
                        }
                    } else {
                        self.read_body(&parts, body).await
                    };
                    let decoded = match read_result {
                        Ok(body) => params::from_json_body(&body),
                        Err(rejection) => Err(rejection),
                    };
                    (
                        stage.on(body_event(&decoded)),
                        decoded.map(GetParams::Checked),
                    )
                }
            }
            #[cfg(feature = "graphiql")]
            Stage::Done(Reply::Page) => return crate::graphiql::page(None).into_response(),
            Stage::Done(reply) => return early_rejection(reply, &parts.method).into_response(),
            stage => unreachable!("after negotiation: {stage:?}"),
        };
        let (delivery, params) = match finish_decoding(stage, decoded) {
            Ok(decoded) => decoded,
            Err(rejection) => return rejection.into_response(),
        };
        let stage = Stage::Decoded(delivery);
        let mut request = self.attach_federated_trace(&parts.headers, params.into_request());
        if let Some(b) = budget {
            request.deadline = Some(b.deadline);
            if self.timeout.is_some() {
                request.timeout = self.timeout;
            }
        }
        let hooked = match &self.context {
            None => Ok(request),
            Some(ContextHook::Sync(hook)) => hook(&parts, request),
            Some(ContextHook::Async(hook)) => {
                if let Some(b) = budget {
                    let rem = resolve_timeout(Some(b.deadline), effective_timeout).unwrap_or(b);
                    if rem.is_expired() {
                        Err(timeout_http_response())
                    } else {
                        match TimeoutFuture::new(hook(parts, request), rem, timer.clone()).await {
                            Ok(res) => res,
                            Err(_) => Err(timeout_http_response()),
                        }
                    }
                } else {
                    hook(parts, request).await
                }
            }
        };
        let stage = stage.on(Event::Context(hooked.is_ok()));
        match hooked {
            Ok(r) => request = r,
            Err(response) => return response,
        }
        self.execute_stage(stage, request).await
    }

    async fn execute_stage(&self, stage: Stage, mut request: Request) -> Response {
        if request.timer.is_none()
            && self.server.timer().is_none()
            && (request.timeout.is_some()
                || request.deadline.is_some()
                || self.server.timeout().is_some())
        {
            request.timer = crate::timer::transport_timer();
        }
        // A persisted request (no `query`; `extensions.persistedQuery` or
        // `documentId`) to a server that resolves none is answered with
        // `PersistedQueryNotSupported` so Apollo Client / Apollo Router can
        // fall back cleanly to full queries.
        let unsupported = params::unsupported_persisted(&request, &self.server);
        match stage {
            Stage::Executing(Delivery::Single(_)) => {
                let response = if unsupported {
                    persisted_query_not_supported_response()
                } else {
                    self.server.execute(request).await
                };
                match stage.on(Event::Executed(Outcome::of(&response))) {
                    Stage::Done(reply @ Reply::Executed { .. }) => {
                        crate::response::reply_response(reply, &response)
                    }
                    stage => unreachable!("after execution: {stage:?}"),
                }
            }
            #[cfg(feature = "sse")]
            Stage::Executing(Delivery::EventStream) => {
                // Any operation streams; a request error is the stream's
                // only response (GraphQL over SSE, distinct connections).
                let stream = if unsupported {
                    artemis_server::ResponseStream::once(persisted_query_not_supported_response())
                } else {
                    match self.server.subscribe(request).await {
                        Ok(stream) => stream,
                        Err(response) => artemis_server::ResponseStream::once(response),
                    }
                };
                match stage.on(Event::Streamed) {
                    Stage::Done(Reply::EventStream) => {
                        crate::sse::response(stream, self.sse_keep_alive, self.shutdown.as_ref())
                    }
                    stage => unreachable!("after subscribing: {stage:?}"),
                }
            }
            Stage::Executing(Delivery::Multipart) => {
                let result = if unsupported {
                    Err(persisted_query_not_supported_response())
                } else {
                    self.server.execute_incremental(request).await
                };
                match result {
                    Ok(stream) => match stage.on(Event::Streamed) {
                        Stage::Done(Reply::Multipart) => crate::multipart::response(
                            stream,
                            #[cfg(feature = "sse")]
                            self.shutdown.as_ref(),
                        ),
                        stage => unreachable!("after executing: {stage:?}"),
                    },
                    // A request error has no payloads: one GraphQL response.
                    Err(response) => {
                        let outcome = match Outcome::of(&response) {
                            Outcome::Data => Outcome::RequestError,
                            outcome => outcome,
                        };
                        match stage.on(Event::Executed(outcome)) {
                            Stage::Done(reply @ Reply::Executed { .. }) => {
                                crate::response::reply_response(reply, &response)
                            }
                            stage => unreachable!("after executing: {stage:?}"),
                        }
                    }
                }
            }
            stage => unreachable!("after the context hook: {stage:?}"),
        }
    }

    fn attach_federated_trace(&self, headers: &http::HeaderMap, request: Request) -> Request {
        if self.server.has_federated_tracing()
            && let Some(trace) = federated_trace_request(headers)
        {
            return request.data(trace);
        }
        request
    }

    async fn read_body<B>(&self, parts: &Parts, body: B) -> Result<Bytes, GraphQLRejection>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        let declared = parts
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        if declared.is_some_and(|len| len > self.body_limit as u64) {
            return Err(GraphQLRejection::payload_too_large(self.body_limit));
        }
        let limit_error = |e: BoxError| {
            if e.is::<LengthLimitError>() {
                GraphQLRejection::payload_too_large(self.body_limit)
            } else {
                GraphQLRejection::new(
                    Failure::BadRequest,
                    format!("failed to read the request body: {e}"),
                )
            }
        };
        // Collect the data frames: a body that arrives in one chunk (the
        // common case in process and for small bodies) is returned as is,
        // without a copy; several are concatenated once into a buffer sized
        // from `Content-Length`.
        let mut body = std::pin::pin!(Limited::new(body, self.body_limit));
        let mut first = Bytes::new();
        let mut joined: Option<Vec<u8>> = None;
        while let Some(frame) = body.frame().await {
            let Ok(data) = frame.map_err(limit_error)?.into_data() else {
                continue; // trailers
            };
            if data.is_empty() {
                continue;
            }
            if let Some(buf) = &mut joined {
                buf.extend_from_slice(&data);
            } else if first.is_empty() {
                first = data;
            } else {
                let hint = declared.and_then(|len| usize::try_from(len).ok());
                let mut buf = Vec::with_capacity(
                    hint.unwrap_or(0)
                        .max(first.len() + data.len())
                        .min(self.body_limit),
                );
                buf.extend_from_slice(&first);
                buf.extend_from_slice(&data);
                joined = Some(buf);
            }
        }
        Ok(joined.map_or(first, Bytes::from))
    }
}

/// A `504 Gateway Timeout` GraphQL error response for an aborted async context
/// hook.
fn timeout_http_response() -> Response {
    crate::response::reply_response(
        Reply::Executed {
            format: crate::format::ResponseFormat::GraphQLResponseJson,
            outcome: Outcome::Timeout,
        },
        &request_timeout_response(),
    )
}

/// A HEAD response: GET's status and headers, with `Content-Length` kept
/// and no content (RFC 9110 §9.3.2).
fn without_body(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    if let Some(len) = http_body::Body::size_hint(&body).exact() {
        parts.headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
    }
    Response::from_parts(parts, axum::body::Body::empty())
}

impl<B> tower::Service<http::Request<B>> for GraphQL
where
    B: http_body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
{
    type Response = Response;
    type Error = Infallible;
    type Future = BoxFuture<Result<Response, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let this = self.clone();
        Box::pin(async move { Ok(this.handle(request).await) })
    }
}
