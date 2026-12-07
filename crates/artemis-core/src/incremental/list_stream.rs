//! Async-list resolvers: list fields whose items are produced by a stream.
//!
//! A [`ListStreamResolver`] returns an [`ItemStream`] instead of a complete
//! list (graphql-js' async iterables, graphql-java's `Publisher`-returning
//! list fetchers). What happens to the stream depends on how the field is
//! executed:
//!
//! - With an active `@stream` under incremental execution
//!   ([`crate::execute_incremental`]), the first `initialCount` items are
//!   awaited for the initial result and every later item is delivered in its
//!   own payload as the stream produces it. When the response stream is
//!   dropped (the client went away) or the list becomes unreachable (a null
//!   bubbled above it, its deferred fragment failed), the item stream is
//!   dropped at once: that is the early-termination signal (graphql-js
//!   calls `return()` on the iterator).
//! - Everywhere else (no `@stream`, [`crate::execute`], subscriptions), the
//!   stream is collected into a list before the field completes, so the
//!   field behaves like one with an ordinary [`crate::FieldResolver`].
//!
//! An `Err` item ends the stream with a field error at the list field (like
//! an iterator that throws).
//!
//! ```
//! use artemis_core::incremental::{ItemStream, item_stream};
//! use artemis_core::{ExecutionRequest, SchemaBuilder, Value, execute, subscription};
//!
//! let schema = SchemaBuilder::new()
//!     .add_sdl("type Query { numbers(to: Int!): [Int!]! }")
//!     .sync_list_stream("Query", "numbers", |ctx| {
//!         let to = ctx.arg("to").and_then(Value::as_i64).unwrap_or(0);
//!         Ok(item_stream(subscription::iter((1..=to).map(|i| Ok(Value::Int(i))))))
//!     })
//!     .build()
//!     .unwrap();
//!
//! let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
//! let response = rt.block_on(execute(&schema, ExecutionRequest::new("{ numbers(to: 3) }")));
//! assert_eq!(response.to_json_string(), r#"{"data":{"numbers":[1,2,3]}}"#);
//! # let _: Option<ItemStream> = None;
//! ```

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use futures_core::Stream;

use crate::error::FieldError;
use crate::local_context::{LocalContextTree, ResolvedValue};
use crate::resolver::{BoxFuture, FieldResolver, ResolveContext, ResolveFuture};
use crate::value::Value;

/// The items of an async list: boxed, `Send` and `'static` (it can outlive
/// the resolver call and the payload that started it). Each item is one list
/// item ([`ResolvedValue`], carrying the [`Value`] and optional per-item local
/// context), or an error that ends the list.
pub type ItemStream =
    Pin<Box<dyn Stream<Item = Result<ResolvedValue, FieldError>> + Send + 'static>>;

struct MapResolvedItemStream<S>(Pin<Box<S>>);

impl<S, V> Stream for MapResolvedItemStream<S>
where
    S: Stream<Item = Result<V, FieldError>>,
    V: Into<ResolvedValue>,
{
    type Item = Result<ResolvedValue, FieldError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.0.as_mut().poll_next(cx) {
            Poll::Ready(Some(res)) => Poll::Ready(Some(res.map(Into::into))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

/// Box any suitable stream of [`Value`] items as an [`ItemStream`].
pub fn item_stream<S>(stream: S) -> ItemStream
where
    S: Stream<Item = Result<Value, FieldError>> + Send + 'static,
{
    Box::pin(MapResolvedItemStream(Box::pin(stream)))
}

/// Box any suitable stream of [`ResolvedValue`] items (carrying optional
/// per-item local context) as an [`ItemStream`].
pub fn scoped_item_stream<S>(stream: S) -> ItemStream
where
    S: Stream<Item = Result<ResolvedValue, FieldError>> + Send + 'static,
{
    Box::pin(stream)
}

/// Return value of [`ListStreamResolver::resolve_stream`]: the item stream,
/// created synchronously or by an async setup.
pub enum ListStreamFuture<'a> {
    /// The item stream (or the field error) is available immediately.
    Ready(Result<ItemStream, FieldError>),
    /// An async setup producing the item stream (or the field error).
    Pending(BoxFuture<'a, Result<ItemStream, FieldError>>),
}

impl<'a> ListStreamFuture<'a> {
    /// Wrap an async setup future.
    pub fn pending<F>(fut: F) -> Self
    where
        F: Future<Output = Result<ItemStream, FieldError>> + Send + 'a,
    {
        Self::Pending(Box::pin(fut))
    }
}

/// Resolves a list field to a stream of items (an "async list"): the
/// resolver-side counterpart of `@stream`. See the [module docs](self).
///
/// It receives the same [`ResolveContext`] as a [`FieldResolver`]. An error
/// returned here is a field error for the list field.
pub trait ListStreamResolver: Send + Sync {
    /// Create the item stream for one execution of the field.
    fn resolve_stream<'a>(&'a self, ctx: ResolveContext<'a>) -> ListStreamFuture<'a>;
}

/// Adapter wrapping a synchronous closure as a [`ListStreamResolver`].
pub struct SyncListStreamer<F>(pub F);

impl<F> ListStreamResolver for SyncListStreamer<F>
where
    F: Fn(ResolveContext<'_>) -> Result<ItemStream, FieldError> + Send + Sync,
{
    fn resolve_stream<'a>(&'a self, ctx: ResolveContext<'a>) -> ListStreamFuture<'a> {
        ListStreamFuture::Ready((self.0)(ctx))
    }
}

/// Adapter wrapping an async closure as a [`ListStreamResolver`].
pub struct AsyncListStreamer<F>(pub F);

impl<F, Fut> ListStreamResolver for AsyncListStreamer<F>
where
    F: Fn(ResolveContext<'_>) -> Fut + Send + Sync,
    Fut: Future<Output = Result<ItemStream, FieldError>> + Send + 'static,
{
    fn resolve_stream<'a>(&'a self, ctx: ResolveContext<'a>) -> ListStreamFuture<'a> {
        ListStreamFuture::Pending(Box::pin((self.0)(ctx)))
    }
}

/// The [`FieldResolver`] registered for an async-list field: collects the
/// whole stream into a list (how the field executes without an active
/// `@stream`).
pub(crate) struct CollectListStream(pub(crate) Arc<dyn ListStreamResolver>);

/// Drain whatever `stream` has ready now into `items` (and lazily `locals`
/// only when at least one item attaches a local-context update): `Some(Ok(()))`
/// when it ended, `Some(Err)` on an error item, `None` when it is pending.
fn drain_ready(
    stream: &mut ItemStream,
    items: &mut Vec<Value>,
    locals: &mut Option<Vec<Option<LocalContextTree>>>,
    cx: &mut Context<'_>,
) -> Option<Result<(), FieldError>> {
    loop {
        match stream.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(ResolvedValue {
                value,
                local_context,
            }))) => {
                if let Some(tree) = local_context {
                    let vec = locals.get_or_insert_with(|| vec![None; items.len()]);
                    vec.push(Some(*tree));
                } else if let Some(vec) = locals.as_mut() {
                    vec.push(None);
                }
                items.push(value);
            }
            Poll::Ready(Some(Err(err))) => return Some(Err(err)),
            Poll::Ready(None) => return Some(Ok(())),
            Poll::Pending => return None,
        }
    }
}

fn finish_collected(
    items: Vec<Value>,
    locals: Option<Vec<Option<LocalContextTree>>>,
) -> ResolvedValue {
    let local_context = locals.and_then(LocalContextTree::list).map(Box::new);
    ResolvedValue::with_tree(Value::List(items), local_context)
}

/// Collect `stream`: synchronously when every item is ready now (no future
/// is boxed), otherwise as a future.
fn collect(mut stream: ItemStream) -> ResolveFuture<'static> {
    let mut items = Vec::with_capacity(stream.size_hint().0);
    let mut locals: Option<Vec<Option<LocalContextTree>>> = None;
    let mut cx = Context::from_waker(Waker::noop());
    match drain_ready(&mut stream, &mut items, &mut locals, &mut cx) {
        Some(Ok(())) => ResolveFuture::Ready(Ok(finish_collected(items, locals))),
        Some(Err(err)) => ResolveFuture::Ready(Err(err)),
        None => ResolveFuture::Pending(Box::pin(std::future::poll_fn(
            move |cx| match drain_ready(&mut stream, &mut items, &mut locals, cx) {
                Some(Ok(())) => Poll::Ready(Ok(finish_collected(
                    std::mem::take(&mut items),
                    locals.take(),
                ))),
                Some(Err(err)) => Poll::Ready(Err(err)),
                None => Poll::Pending,
            },
        ))),
    }
}

impl FieldResolver for CollectListStream {
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
        match self.0.resolve_stream(ctx) {
            ListStreamFuture::Ready(Ok(stream)) => collect(stream),
            ListStreamFuture::Ready(Err(err)) => ResolveFuture::Ready(Err(err)),
            ListStreamFuture::Pending(fut) => ResolveFuture::Pending(Box::pin(async move {
                match collect(fut.await?) {
                    ResolveFuture::Ready(result) => result,
                    ResolveFuture::Pending(rest) => rest.await,
                }
            })),
        }
    }
}
