//! [`GraphQL`]: the GraphQL-over-HTTP `tower::Service`.

use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use artemis_server::{Request, Server};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http::header::CONTENT_LENGTH;
use http::request::Parts;
use http::{Method, StatusCode};
use http_body_util::{BodyExt, LengthLimitError, Limited};

use crate::extract::{decode_get, unsupported_method};
use crate::format::ResponseFormat;
use crate::params::{self, Params};
use crate::rejection::GraphQLRejection;
use crate::response::GraphQLResponse;

/// The default request body limit: 2 MiB (axum's default as well).
pub const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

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
/// use artemis_server::{Request, Server};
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
/// 1. negotiates the response media type from `Accept`
///    ([`ResponseFormat::negotiate`]; `406` if neither
///    `application/graphql-response+json` nor `application/json` is
///    acceptable);
/// 2. decodes the parameters: GET from the query string (a mutation is
///    rejected with `405` and `Allow: POST`), POST from an
///    `application/json` body (`415` for another `Content-Type`, `413`
///    over [`GraphQL::body_limit`]); other methods get `405`; malformed
///    JSON, a missing `query` or ill-typed `variables` / `operationName` /
///    `extensions` get `400`;
/// 3. runs the [context hook](GraphQL::context), if any, which can attach
///    request data from the HTTP request parts or reject the request;
/// 4. executes on the server and encodes the response
///    ([`GraphQLResponse`]): under `application/graphql-response+json` a
///    response without `data` (a request error) is `400`, under
///    `application/json` it is `200`.
///
/// Cloning is cheap (reference-counted).
#[derive(Clone)]
pub struct GraphQL {
    server: Server,
    body_limit: usize,
    context: Option<ContextHook>,
    #[cfg(feature = "graphiql")]
    graphiql: bool,
}

impl fmt::Debug for GraphQL {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("GraphQL");
        s.field("server", &self.server)
            .field("body_limit", &self.body_limit)
            .field("context", &self.context.is_some());
        #[cfg(feature = "graphiql")]
        s.field("graphiql", &self.graphiql);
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
            context: None,
            #[cfg(feature = "graphiql")]
            graphiql: true,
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

    /// Serve the `GraphiQL` IDE to browsers (`GET` with `Accept: text/html`
    /// and no `query` parameter). On by default when the `graphiql`
    /// feature is enabled.
    #[cfg(feature = "graphiql")]
    #[must_use]
    pub const fn graphiql(mut self, enabled: bool) -> Self {
        self.graphiql = enabled;
        self
    }

    /// Handle one HTTP request.
    pub async fn handle<B>(&self, request: http::Request<B>) -> Response
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        let (parts, body) = request.into_parts();

        #[cfg(feature = "graphiql")]
        if self.graphiql && crate::graphiql::wants_page(&parts) {
            return crate::graphiql::page(None).into_response();
        }

        let Some(format) = ResponseFormat::negotiate(&parts.headers) else {
            return GraphQLRejection::not_acceptable().into_response();
        };
        let params = match self.decode(&parts, body).await {
            Ok(params) => params,
            Err(rejection) => return rejection.with_format(format).into_response(),
        };
        let mut request = params.into_request();
        match &self.context {
            None => {}
            Some(ContextHook::Sync(hook)) => match hook(&parts, request) {
                Ok(r) => request = r,
                Err(response) => return response,
            },
            Some(ContextHook::Async(hook)) => match hook(parts, request).await {
                Ok(r) => request = r,
                Err(response) => return response,
            },
        }
        GraphQLResponse::new(self.server.execute(request).await, format).into_response()
    }

    async fn decode<B>(&self, parts: &Parts, body: B) -> Result<Params, GraphQLRejection>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        match parts.method {
            Method::GET => decode_get(parts.uri.query()),
            Method::POST => {
                params::check_content_type(&parts.headers)?;
                let body = self.read_body(parts, body).await?;
                params::from_json_body(&body)
            }
            ref method => Err(unsupported_method(method)),
        }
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
        match Limited::new(body, self.body_limit).collect().await {
            Ok(collected) => Ok(collected.to_bytes()),
            Err(e) if e.is::<LengthLimitError>() => {
                Err(GraphQLRejection::payload_too_large(self.body_limit))
            }
            Err(e) => Err(GraphQLRejection::new(
                StatusCode::BAD_REQUEST,
                format!("failed to read the request body: {e}"),
            )),
        }
    }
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
