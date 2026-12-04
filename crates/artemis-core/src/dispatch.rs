//! Executor-driven batch dispatch hooks for `artemis-dataloader` and concurrent
//! future combinators (runtime-agnostic, zero external dependencies).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::resolver::BoxFuture;

/// Hook implemented by request-scoped batch dispatchers (such as
/// `artemis_dataloader::LoaderRegistry`) so the GraphQL executor can fire
/// batched loads whenever the current frontier of resolvers yields.
///
/// `artemis-core` intentionally does not depend on `artemis-dataloader`; any
/// batching layer can implement this trait with a thin adapter.
pub trait BatchDispatcher: Send + Sync {
    /// Return `true` if at least one registered loader has queued keys waiting
    /// to be dispatched.
    fn has_pending(&self) -> bool;

    /// Dispatch a single wave across all pending loaders, returning the total
    /// number of keys dispatched.
    fn dispatch(&self) -> BoxFuture<'_, usize>;
}

/// Polls a vector of boxed futures concurrently and collects their outputs in
/// original input order.
///
/// On every poll, all unfinished children are polled before returning
/// [`Poll::Pending`], guaranteeing that every concurrent GraphQL resolver at
/// the current execution depth has had a chance to enqueue its `DataLoader` keys
/// before [`DispatchDriver`] triggers a batch dispatch wave.
pub(crate) struct JoinAll<F: Future + ?Sized> {
    slots: Vec<JoinSlot<F>>,
    remaining: usize,
}

enum JoinSlot<F: Future + ?Sized> {
    Pending(Pin<Box<F>>),
    Ready(F::Output),
    Taken,
}

impl<F: Future + ?Sized> Unpin for JoinAll<F> {}

impl<F: Future + ?Sized> JoinAll<F> {
    pub(crate) fn new(futures: Vec<Pin<Box<F>>>) -> Self {
        let remaining = futures.len();
        let slots = futures.into_iter().map(JoinSlot::Pending).collect();
        Self { slots, remaining }
    }
}

impl<F: Future + ?Sized> Future for JoinAll<F> {
    type Output = Vec<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.remaining == 0 {
            let out = this
                .slots
                .iter_mut()
                .map(|slot| match std::mem::replace(slot, JoinSlot::Taken) {
                    JoinSlot::Ready(v) => v,
                    _ => unreachable!("JoinAll polled after completion"),
                })
                .collect();
            return Poll::Ready(out);
        }

        for slot in &mut this.slots {
            if let JoinSlot::Pending(fut) = slot
                && let Poll::Ready(val) = fut.as_mut().poll(cx)
            {
                *slot = JoinSlot::Ready(val);
                this.remaining -= 1;
            }
        }

        if this.remaining == 0 {
            let out = this
                .slots
                .iter_mut()
                .map(|slot| match std::mem::replace(slot, JoinSlot::Taken) {
                    JoinSlot::Ready(v) => v,
                    _ => unreachable!("all slots ready when remaining == 0"),
                })
                .collect();
            Poll::Ready(out)
        } else {
            Poll::Pending
        }
    }
}

/// Drives an execution future while automatically invoking a [`BatchDispatcher`]
/// whenever the execution tree reaches quiescence (`Poll::Pending`) with queued
/// keys.
///
/// Because [`JoinAll`] polls every active sibling field and list element before
/// yielding `Pending`, all keys enqueued across the entire execution frontier
/// are coalesced into a single `dispatcher.dispatch()` wave.
pub(crate) struct DispatchDriver<F> {
    inner: Pin<Box<F>>,
    dispatcher: Arc<dyn BatchDispatcher>,
    active_dispatch: Option<BoxFuture<'static, usize>>,
}

impl<F> Unpin for DispatchDriver<F> {}

impl<F: Future> DispatchDriver<F> {
    pub(crate) fn new(inner: F, dispatcher: Arc<dyn BatchDispatcher>) -> Self {
        Self {
            inner: Box::pin(inner),
            dispatcher,
            active_dispatch: None,
        }
    }
}

fn dispatch_owned(dispatcher: Arc<dyn BatchDispatcher>) -> BoxFuture<'static, usize> {
    Box::pin(async move { dispatcher.dispatch().await })
}

impl<F: Future> Future for DispatchDriver<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut empty_wave = false;
        loop {
            // If a dispatch wave is currently in flight, drive it to completion first.
            if let Some(dispatch_fut) = self.active_dispatch.as_mut() {
                match dispatch_fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(dispatched) => {
                        self.active_dispatch = None;
                        empty_wave = dispatched == 0;
                    }
                }
            }

            // Drive the GraphQL execution tree until it completes or reaches quiescence.
            match self.inner.as_mut().poll(cx) {
                Poll::Ready(output) => return Poll::Ready(output),
                Poll::Pending => {
                    if self.dispatcher.has_pending() {
                        if empty_wave {
                            // Guard against a misbehaving dispatcher reporting has_pending() == true
                            // while dispatching 0 keys: yield to the runtime (re-scheduling this
                            // task) instead of spinning here or parking with no waker registered.
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        self.active_dispatch = Some(dispatch_owned(Arc::clone(&self.dispatcher)));
                        continue;
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}
