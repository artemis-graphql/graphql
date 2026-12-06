//! [`Server`], [`Request`] and request execution.

use std::sync::Arc;

use artemis_core::{
    ExecutionRequest, ExecutionResponse, Instrumentation, OrderedMap, RequestData, Schema, Value,
    execute,
};
use artemis_federation::SubgraphMetadata;

use crate::builder::ServerBuilder;
use crate::context::{RequestScope, Shared};
use crate::error::{Error, ErrorPolicy};

/// The response to a [`Request`]: `artemis-core`'s spec-shaped execution
/// response (`data`, `errors`, `extensions`), serialisable with
/// [`ExecutionResponse::to_json_string`].
pub type Response = ExecutionResponse;

/// A GraphQL request, independent of any transport.
///
/// A transport (HTTP, WebSocket, a test) fills in the GraphQL-over-HTTP
/// fields and attaches whatever it extracted from its own request
/// (authenticated user, headers) as typed request data.
#[derive(Debug)]
#[must_use]
pub struct Request {
    /// The GraphQL document.
    pub query: String,
    /// The operation to run when the document has several.
    pub operation_name: Option<String>,
    /// Variable values (coerced against the operation's definitions).
    pub variables: OrderedMap<String, Value>,
    /// The request's `extensions` map, readable from resolvers with
    /// [`crate::Ctx::request_extensions`].
    pub extensions: OrderedMap<String, Value>,
    /// Request-scoped injected values (see [`crate::Ctx::data`]).
    pub data: RequestData,
}

impl Request {
    /// A request for `query`.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            operation_name: None,
            variables: OrderedMap::new(),
            extensions: OrderedMap::new(),
            data: RequestData::new(),
        }
    }

    /// Select the operation to run.
    pub fn operation_name(mut self, name: impl Into<String>) -> Self {
        self.operation_name = Some(name.into());
        self
    }

    /// Set all variables.
    pub fn variables(mut self, variables: OrderedMap<String, Value>) -> Self {
        self.variables = variables;
        self
    }

    /// Set one variable.
    pub fn variable(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.variables.insert(name.into(), value.into());
        self
    }

    /// Set the `extensions` map.
    pub fn extensions(mut self, extensions: OrderedMap<String, Value>) -> Self {
        self.extensions = extensions;
        self
    }

    /// Attach a request-scoped value (replacing one of the same type).
    pub fn data<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.data.insert(value);
        self
    }

    /// Attach an already shared request-scoped value.
    pub fn data_arc<T: Send + Sync + 'static>(mut self, value: Arc<T>) -> Self {
        self.data.insert_arc(value);
        self
    }
}

/// Federation details of a subgraph server.
#[derive(Debug)]
pub(crate) struct FederationInfo {
    pub(crate) sdl: String,
    pub(crate) metadata: SubgraphMetadata,
}

pub(crate) struct ServerInner {
    pub(crate) schema: Schema,
    pub(crate) shared: Arc<Shared>,
    pub(crate) federation: Option<FederationInfo>,
    pub(crate) instrumentations: Vec<Arc<dyn Instrumentation>>,
}

/// An executable GraphQL server: a verified schema with its resolvers,
/// application data, dataloader factories and error policy. Cheap to clone
/// (an `Arc`) and shareable across threads.
///
/// ```
/// use artemis_server::{Request, Server, Value};
///
/// struct Greeting(&'static str);
///
/// let server = Server::builder()
///     .sdl("type Query { hello(name: String = \"world\"): String! }")
///     .app_data(Greeting("Hello"))
///     .query("hello", |ctx| {
///         let greeting = ctx.try_data::<Greeting>()?;
///         let name: String = ctx.arg("name")?;
///         Ok(format!("{}, {name}!", greeting.0))
///     })
///     .build()
///     .expect("valid server");
///
/// let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
/// let response = rt.block_on(server.execute(Request::new("{ hello(name: \"Artemis\") }")));
/// assert_eq!(response.to_json_string(), r#"{"data":{"hello":"Hello, Artemis!"}}"#);
/// ```
#[derive(Clone)]
pub struct Server {
    inner: Arc<ServerInner>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("query_type", &self.inner.schema.query_type_name())
            .field("federated", &self.is_federated())
            .field("loaders", &self.inner.shared.loaders.len())
            .finish_non_exhaustive()
    }
}

impl Server {
    /// Start a [`ServerBuilder`].
    pub fn builder() -> ServerBuilder {
        ServerBuilder::new()
    }

    pub(crate) fn from_inner(inner: ServerInner) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Execute `request`.
    ///
    /// Each call gets its own request scope: a fresh dataloader registry
    /// (so concurrent requests never share caches or batches), the
    /// request's data and extensions, and — when loaders are registered —
    /// the executor's batch dispatcher, which fires one wave of batches
    /// whenever the current level of resolvers has yielded.
    ///
    /// The returned future is `Send` and does not depend on any async
    /// runtime.
    pub async fn execute(&self, request: Request) -> Response {
        let Request {
            query,
            operation_name,
            variables,
            extensions,
            mut data,
        } = request;
        let shared = &self.inner.shared;
        let has_loaders = !shared.loaders.is_empty();
        let mut exec = ExecutionRequest::new(query);
        exec.operation_name = operation_name;
        exec.variables = variables;
        if has_loaders || !extensions.is_empty() {
            let loaders = if has_loaders {
                shared.new_loader_registry(&data)
            } else {
                artemis_dataloader::LoaderRegistry::new()
            };
            let scope = Arc::new(RequestScope {
                loaders,
                extensions,
            });
            data.insert_arc(Arc::clone(&scope));
            if has_loaders {
                exec.dispatcher = Some(scope);
            }
        }
        exec.data = data;
        if !self.inner.instrumentations.is_empty() {
            exec.instrumentations
                .clone_from(&self.inner.instrumentations);
        }
        execute(&self.inner.schema, exec).await
    }

    /// The executable schema.
    pub fn schema(&self) -> &Schema {
        &self.inner.schema
    }

    /// `true` if the server is a federation subgraph.
    pub fn is_federated(&self) -> bool {
        self.inner.federation.is_some()
    }

    /// The subgraph SDL served by `_service { sdl }` (federation only).
    pub fn service_sdl(&self) -> Option<&str> {
        self.inner.federation.as_ref().map(|f| f.sdl.as_str())
    }

    /// Federation metadata: version, links, entities (federation only).
    pub fn federation_metadata(&self) -> Option<&SubgraphMetadata> {
        self.inner.federation.as_ref().map(|f| &f.metadata)
    }

    /// The server's error policy.
    pub fn error_policy(&self) -> &ErrorPolicy {
        &self.inner.shared.policy
    }

    /// Map `error` to the GraphQL error clients would see (for transports
    /// reporting their own failures consistently).
    pub fn map_error(&self, error: Error) -> artemis_core::FieldError {
        self.inner.shared.policy.map(error)
    }
}
