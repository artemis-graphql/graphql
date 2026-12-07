//! Executor-driven batch dispatch hooks for `artemis-dataloader` and concurrent
//! future combinators (runtime-agnostic, zero external dependencies).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::resolver::BoxFuture;
use crate::timeout::Cancellation;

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

    /// Return `true` if this dispatcher may still receive batches.
    ///
    /// Defaults to `true`. After `CreateSourceEventStream` completes, a
    /// subscription's response stream only drives the request's dispatcher
    /// while waiting on the source if `is_active()` is `true`; returning
    /// `false` lets lazy loader scopes avoid wrapping every source poll in a
    /// `DispatchDriver` and release unused subscription-level scope state when
    /// the subscribe resolver took no loader.
    #[inline]
    fn is_active(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// JoinAll: explicit two-phase concurrent fan-out combinator
// ---------------------------------------------------------------------------

/// Polls a vector of boxed futures concurrently and collects their outputs in
/// original input order.
///
/// On every poll, all unfinished children are polled before returning
/// [`Poll::Pending`], guaranteeing that every concurrent GraphQL resolver at
/// the current execution depth has had a chance to enqueue its `DataLoader` keys
/// before [`DispatchDriver`] triggers a batch dispatch wave.
pub(crate) struct JoinAll<F: Future + ?Sized> {
    state: JoinAllState<F>,
}

enum JoinAllState<F: Future + ?Sized> {
    /// One or more child futures have not yet been collected.
    ///
    /// Invariant: `remaining == slots.iter().filter(|s| matches!(s, JoinSlot::Pending(_))).count()`.
    Polling {
        slots: Vec<JoinSlot<F>>,
        remaining: usize,
    },
    /// Outputs have been extracted and returned from [`Future::poll`].
    Done,
}

enum JoinSlot<F: Future + ?Sized> {
    Pending(Pin<Box<F>>),
    Ready(F::Output),
}

impl<F: Future + ?Sized> Unpin for JoinAll<F> {}

impl<F: Future + ?Sized> JoinAll<F> {
    pub(crate) fn new(futures: Vec<Pin<Box<F>>>) -> Self {
        let remaining = futures.len();
        let slots = futures.into_iter().map(JoinSlot::Pending).collect();
        Self {
            state: JoinAllState::Polling { slots, remaining },
        }
    }
}

impl<F: Future + ?Sized> Future for JoinAll<F> {
    type Output = Vec<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().poll_with(cx, |_, _| {})
    }
}

impl<F: Future + ?Sized> JoinAll<F> {
    /// [`Future::poll`], also calling `on_ready(index, &output)` for each
    /// child in the poll that completes it (so per-child work, such as a
    /// field's `on_field_end`, happens when that child finishes, not when the
    /// last one does).
    pub(crate) fn poll_with(
        &mut self,
        cx: &mut Context<'_>,
        mut on_ready: impl FnMut(usize, &F::Output),
    ) -> Poll<Vec<F::Output>> {
        match &mut self.state {
            JoinAllState::Done => panic!("JoinAll polled after completion"),
            JoinAllState::Polling { slots, remaining } => {
                if *remaining > 0 {
                    for (i, slot) in slots.iter_mut().enumerate() {
                        if let JoinSlot::Pending(fut) = slot
                            && let Poll::Ready(val) = fut.as_mut().poll(cx)
                        {
                            on_ready(i, &val);
                            *slot = JoinSlot::Ready(val);
                            *remaining -= 1;
                        }
                    }
                }

                if *remaining > 0 {
                    return Poll::Pending;
                }
            }
        }

        // All slots are Ready: transition to Done and consume the slots vec by value.
        match std::mem::replace(&mut self.state, JoinAllState::Done) {
            JoinAllState::Polling { slots, remaining } => {
                debug_assert_eq!(remaining, 0);
                let out = slots
                    .into_iter()
                    .map(|slot| match slot {
                        JoinSlot::Ready(v) => v,
                        JoinSlot::Pending(_) => {
                            unreachable!("all slots are Ready when remaining == 0")
                        }
                    })
                    .collect();
                Poll::Ready(out)
            }
            JoinAllState::Done => unreachable!("checked above"),
        }
    }
}

// ---------------------------------------------------------------------------
// DispatchDriver: explicit state machine (model-checked in spec/DispatchDriver.tla)
// ---------------------------------------------------------------------------

/// Explicit lifecycle phase of [`DispatchDriver`].
///
/// The pure transition table [`driver_transition`] is model-checked by
/// `crates/artemis-core/spec/DispatchDriver.tla` and pinned to it by
/// [`tests::driver_transition_agrees_with_spec_on_every_pair`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriverPhase {
    /// Ready to poll the inner execution tree (no dispatch wave in flight).
    PollingInner,
    /// A `dispatcher.dispatch()` wave future is currently in flight and must
    /// finish before the inner execution tree is polled again.
    Dispatching,
    /// A dispatch wave completed with `0` keys during the current `poll()`
    /// call. If the inner tree remains `Pending` while `has_pending()` is still
    /// `true`, the driver yields and re-schedules itself via `wake_by_ref()`
    /// rather than spinning or parking without a waker.
    PollingAfterEmptyWave,
    /// Execution finished (`inner` returned `Poll::Ready`).
    Done,
}

/// Events observed by [`DispatchDriver::poll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriverEvent {
    /// A fresh `Future::poll()` call began (resets any per-poll empty-wave guard).
    PollEntered,
    /// The active dispatch wave returned `Poll::Pending`.
    DispatchPending,
    /// The active dispatch wave returned `Poll::Ready(n)` with `n > 0`.
    DispatchReadyNonEmpty,
    /// The active dispatch wave returned `Poll::Ready(0)`.
    DispatchReadyEmpty,
    /// The inner execution future returned `Poll::Ready(output)`.
    InnerReady,
    /// The inner execution future returned `Poll::Pending` with `has_pending() == true`.
    InnerPendingWithQueuedKeys,
    /// The inner execution future returned `Poll::Pending` with `has_pending() == false`.
    InnerPendingIdle,
}

/// Effect performed by [`DispatchDriver::poll`] after a transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriverAction {
    /// Poll the active dispatch future.
    PollDispatch,
    /// Poll the inner execution future.
    PollInner,
    /// Create and poll a new `dispatcher.dispatch()` future.
    StartDispatch,
    /// Call `cx.waker().wake_by_ref()` and return `Poll::Pending`.
    YieldAndWake,
    /// Return `Poll::Pending` (task relies on armed wakers).
    ReturnPending,
    /// Return `Poll::Ready(output)`.
    ReturnReady,
}

/// Pure transition function for [`DispatchDriver`].
///
/// Returns `None` for `(phase, event)` pairs that cannot occur under normal
/// execution (for example, polling after `Done`, or receiving a dispatch result
/// when no dispatch wave is active).
pub(crate) const fn driver_transition(
    phase: DriverPhase,
    event: DriverEvent,
) -> Option<(DriverPhase, DriverAction)> {
    use DriverAction as A;
    use DriverEvent as E;
    use DriverPhase as P;

    match (phase, event) {
        // Fresh poll() entry: dispatch in flight takes priority; otherwise poll inner
        // with a clean empty-wave guard.
        (P::PollingInner | P::PollingAfterEmptyWave, E::PollEntered) => {
            Some((P::PollingInner, A::PollInner))
        }
        (P::Dispatching, E::PollEntered) => Some((P::Dispatching, A::PollDispatch)),

        // Outcomes of polling the active dispatch future.
        (P::Dispatching, E::DispatchPending) => Some((P::Dispatching, A::ReturnPending)),
        (P::Dispatching, E::DispatchReadyNonEmpty) => Some((P::PollingInner, A::PollInner)),
        (P::Dispatching, E::DispatchReadyEmpty) => Some((P::PollingAfterEmptyWave, A::PollInner)),

        // Outcomes of polling the inner execution future.
        (P::PollingInner | P::PollingAfterEmptyWave, E::InnerReady) => {
            Some((P::Done, A::ReturnReady))
        }
        (P::PollingInner, E::InnerPendingWithQueuedKeys) => {
            Some((P::Dispatching, A::StartDispatch))
        }
        (P::PollingAfterEmptyWave, E::InnerPendingWithQueuedKeys) => {
            Some((P::PollingInner, A::YieldAndWake))
        }
        (P::PollingInner | P::PollingAfterEmptyWave, E::InnerPendingIdle) => {
            Some((P::PollingInner, A::ReturnPending))
        }

        // Impossible / invalid transitions (e.g. events in Done, or mismatched polls).
        (P::Done, _)
        | (
            P::PollingInner | P::PollingAfterEmptyWave,
            E::DispatchPending | E::DispatchReadyNonEmpty | E::DispatchReadyEmpty,
        )
        | (P::Dispatching, E::InnerReady | E::InnerPendingWithQueuedKeys | E::InnerPendingIdle) => {
            None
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
    dispatcher: Arc<dyn BatchDispatcher>,
    cancellation: Option<Cancellation>,
    storage: DriverStorage<F>,
}

enum DriverStorage<F> {
    PollingInner {
        inner: F,
        after_empty_wave: bool,
    },
    Dispatching {
        inner: F,
        active_dispatch: BoxFuture<'static, usize>,
    },
    Done,
}

impl<F> DriverStorage<F> {
    const fn phase(&self) -> DriverPhase {
        match self {
            Self::PollingInner {
                after_empty_wave: false,
                ..
            } => DriverPhase::PollingInner,
            Self::PollingInner {
                after_empty_wave: true,
                ..
            } => DriverPhase::PollingAfterEmptyWave,
            Self::Dispatching { .. } => DriverPhase::Dispatching,
            Self::Done => DriverPhase::Done,
        }
    }
}

impl<F> Unpin for DispatchDriver<F> {}

impl<F: Future + Unpin> DispatchDriver<F> {
    pub(crate) fn new(inner: F, dispatcher: Arc<dyn BatchDispatcher>) -> Self {
        Self {
            dispatcher,
            cancellation: None,
            storage: DriverStorage::PollingInner {
                inner,
                after_empty_wave: false,
            },
        }
    }

    pub(crate) fn with_cancellation(mut self, cancellation: Option<Cancellation>) -> Self {
        self.cancellation = cancellation;
        self
    }
}

fn dispatch_owned(dispatcher: Arc<dyn BatchDispatcher>) -> BoxFuture<'static, usize> {
    Box::pin(async move { dispatcher.dispatch().await })
}

impl<F: Future + Unpin> Future for DispatchDriver<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        let (next_phase, mut action) =
            driver_transition(this.storage.phase(), DriverEvent::PollEntered)
                .expect("DispatchDriver polled after completion");
        if let DriverStorage::PollingInner {
            after_empty_wave, ..
        } = &mut this.storage
        {
            *after_empty_wave = next_phase == DriverPhase::PollingAfterEmptyWave;
        }

        loop {
            match action {
                DriverAction::PollDispatch => {
                    let event = match &mut this.storage {
                        DriverStorage::Dispatching {
                            active_dispatch, ..
                        } => match active_dispatch.as_mut().poll(cx) {
                            Poll::Pending => DriverEvent::DispatchPending,
                            Poll::Ready(0) => DriverEvent::DispatchReadyEmpty,
                            Poll::Ready(_) => DriverEvent::DispatchReadyNonEmpty,
                        },
                        _ => unreachable!("PollDispatch only valid in Dispatching state"),
                    };

                    let (next_phase, next_action) = driver_transition(this.storage.phase(), event)
                        .expect("valid Dispatching transition");
                    if next_phase != DriverPhase::Dispatching {
                        let DriverStorage::Dispatching { inner, .. } =
                            std::mem::replace(&mut this.storage, DriverStorage::Done)
                        else {
                            unreachable!("checked Dispatching above");
                        };
                        this.storage = DriverStorage::PollingInner {
                            inner,
                            after_empty_wave: next_phase == DriverPhase::PollingAfterEmptyWave,
                        };
                    }
                    action = next_action;
                }

                DriverAction::PollInner => {
                    let poll_res = match &mut this.storage {
                        DriverStorage::PollingInner { inner, .. } => Pin::new(inner).poll(cx),
                        _ => unreachable!("PollInner only valid in PollingInner state"),
                    };

                    match poll_res {
                        Poll::Ready(output) => {
                            let (next_phase, next_action) =
                                driver_transition(this.storage.phase(), DriverEvent::InnerReady)
                                    .expect("valid InnerReady transition");
                            debug_assert_eq!(next_phase, DriverPhase::Done);
                            debug_assert_eq!(next_action, DriverAction::ReturnReady);
                            this.storage = DriverStorage::Done;
                            return Poll::Ready(output);
                        }
                        Poll::Pending => {
                            let cancelled = this
                                .cancellation
                                .as_ref()
                                .is_some_and(Cancellation::is_cancelled);
                            let event = if !cancelled && this.dispatcher.has_pending() {
                                DriverEvent::InnerPendingWithQueuedKeys
                            } else {
                                DriverEvent::InnerPendingIdle
                            };
                            let (next_phase, next_action) =
                                driver_transition(this.storage.phase(), event)
                                    .expect("valid InnerPending transition");
                            if let DriverStorage::PollingInner {
                                after_empty_wave, ..
                            } = &mut this.storage
                            {
                                *after_empty_wave =
                                    next_phase == DriverPhase::PollingAfterEmptyWave;
                            }
                            action = next_action;
                        }
                    }
                }

                DriverAction::StartDispatch => {
                    let DriverStorage::PollingInner { inner, .. } =
                        std::mem::replace(&mut this.storage, DriverStorage::Done)
                    else {
                        unreachable!("StartDispatch only valid from PollingInner");
                    };
                    this.storage = DriverStorage::Dispatching {
                        inner,
                        active_dispatch: dispatch_owned(Arc::clone(&this.dispatcher)),
                    };
                    action = DriverAction::PollDispatch;
                }

                DriverAction::YieldAndWake => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }

                DriverAction::ReturnPending => return Poll::Pending,

                DriverAction::ReturnReady => {
                    unreachable!("ReturnReady handled directly on Poll::Ready(output)")
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins [`driver_transition`] to the exact transition table verified by
    /// `crates/artemis-core/spec/DispatchDriver.tla` across all 28
    /// `(DriverPhase, DriverEvent)` pairs.
    #[test]
    #[allow(clippy::match_same_arms)]
    fn driver_transition_agrees_with_spec_on_every_pair() {
        use DriverAction as A;
        use DriverEvent as E;
        use DriverPhase as P;

        let all_phases = [
            P::PollingInner,
            P::Dispatching,
            P::PollingAfterEmptyWave,
            P::Done,
        ];
        let all_events = [
            E::PollEntered,
            E::DispatchPending,
            E::DispatchReadyNonEmpty,
            E::DispatchReadyEmpty,
            E::InnerReady,
            E::InnerPendingWithQueuedKeys,
            E::InnerPendingIdle,
        ];

        for phase in all_phases {
            for event in all_events {
                let expected = match (phase, event) {
                    (P::PollingInner | P::PollingAfterEmptyWave, E::PollEntered) => {
                        Some((P::PollingInner, A::PollInner))
                    }
                    (P::Dispatching, E::PollEntered) => Some((P::Dispatching, A::PollDispatch)),
                    (P::Dispatching, E::DispatchPending) => {
                        Some((P::Dispatching, A::ReturnPending))
                    }
                    (P::Dispatching, E::DispatchReadyNonEmpty) => {
                        Some((P::PollingInner, A::PollInner))
                    }
                    (P::Dispatching, E::DispatchReadyEmpty) => {
                        Some((P::PollingAfterEmptyWave, A::PollInner))
                    }
                    (P::PollingInner | P::PollingAfterEmptyWave, E::InnerReady) => {
                        Some((P::Done, A::ReturnReady))
                    }
                    (P::PollingInner, E::InnerPendingWithQueuedKeys) => {
                        Some((P::Dispatching, A::StartDispatch))
                    }
                    (P::PollingAfterEmptyWave, E::InnerPendingWithQueuedKeys) => {
                        Some((P::PollingInner, A::YieldAndWake))
                    }
                    (P::PollingInner | P::PollingAfterEmptyWave, E::InnerPendingIdle) => {
                        Some((P::PollingInner, A::ReturnPending))
                    }
                    _ => None,
                };
                assert_eq!(
                    driver_transition(phase, event),
                    expected,
                    "mismatch for ({phase:?}, {event:?})"
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "JoinAll polled after completion")]
    fn empty_join_all_panics_if_polled_after_completion() {
        let mut join: JoinAll<std::future::Ready<usize>> = JoinAll::new(Vec::new());
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert_eq!(Pin::new(&mut join).poll(&mut cx), Poll::Ready(Vec::new()));
        // Second poll after completion must panic consistently (even for empty JoinAll).
        let _ = Pin::new(&mut join).poll(&mut cx);
    }

    #[test]
    #[should_panic(expected = "DispatchDriver polled after completion")]
    fn dispatch_driver_panics_if_polled_after_completion() {
        struct NoopDispatcher;
        impl BatchDispatcher for NoopDispatcher {
            fn has_pending(&self) -> bool {
                false
            }
            fn dispatch(&self) -> BoxFuture<'_, usize> {
                Box::pin(async { 0 })
            }
        }

        let mut driver = DispatchDriver::new(std::future::ready(42usize), Arc::new(NoopDispatcher));
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert_eq!(Pin::new(&mut driver).poll(&mut cx), Poll::Ready(42));
        let _ = Pin::new(&mut driver).poll(&mut cx);
    }
}
