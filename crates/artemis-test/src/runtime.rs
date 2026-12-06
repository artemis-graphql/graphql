//! A dependency-free executor for synchronous tests.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

/// The waker of one [`block_on`] call: records that it was woken, then
/// unparks the thread.
struct Signal {
    thread: Thread,
    woken: AtomicBool,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::SeqCst);
        self.thread.unpark();
    }
}

impl Signal {
    /// What a pending future's frame knows: whether its waker was woken
    /// since the last poll, and whether anyone besides `block_on` (which
    /// holds this `Arc` and the `Waker`) still holds a clone of it.
    ///
    /// The count is read first: a waker that fired and was dropped stored
    /// `woken` before its (release) decrement, which the acquire fence
    /// makes visible here (spec/BlockOn.tla, `Fire` is one step).
    fn check(self: &Arc<Self>) -> BlockEvent {
        let held = Arc::strong_count(self) > 2;
        fence(Ordering::Acquire);
        BlockEvent::Checked {
            woken: self.woken.load(Ordering::SeqCst),
            held,
        }
    }
}

/// One [`block_on`] call (spec/BlockOn.tla).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockState {
    /// Poll the future (again).
    Polling,
    /// Wait for the waker (with a periodic check, see [`RECHECK`]).
    Parked,
    /// The future completed.
    Done,
    /// The future is pending, was not woken, and nobody holds its waker:
    /// it can never complete.
    Stalled,
}

/// What a [`block_on`] frame observes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockEvent {
    /// The poll returned `Ready`.
    Ready,
    /// After a pending poll, or on waking from `park`: the frame's own
    /// `woken` flag and whether its waker is held elsewhere.
    Checked { woken: bool, held: bool },
}

/// The only place a frame's state changes. A woken frame is polled again
/// (its own flag, not the thread's unpark token, which a nested
/// `block_on` on the same thread may consume: B-1); an unwoken frame
/// parks only while someone holds its waker (else it would park for ever:
/// B-2).
pub(crate) fn transition(state: BlockState, event: BlockEvent) -> BlockState {
    match (state, event) {
        (BlockState::Polling, BlockEvent::Ready) => BlockState::Done,
        (BlockState::Polling | BlockState::Parked, BlockEvent::Checked { woken, held }) => {
            if woken {
                BlockState::Polling
            } else if held {
                BlockState::Parked
            } else {
                BlockState::Stalled
            }
        }
        // Only a poll completes the future; finished frames stay finished.
        (BlockState::Parked, BlockEvent::Ready) => BlockState::Parked,
        (BlockState::Done | BlockState::Stalled, _) => state,
    }
}

/// How often a parked frame checks whether its waker is still held. A
/// waker dropped while the thread is parked does not unpark it; this is
/// how such a stall is noticed. It never polls the future and never ends
/// the wait for a future whose waker is held: it is not a timeout.
const RECHECK: Duration = Duration::from_millis(50);

/// Run `future` to completion on the current thread, parking the thread
/// while it is pending.
///
/// `artemis-core`, `artemis-dataloader` and `artemis-server` need no async
/// runtime, so a plain `#[test]` can execute requests with this: resolvers,
/// dataloader batches, subscription and incremental streams all make
/// progress by being polled. There are no timers and no I/O reactor: a
/// future that waits on `tokio::time` or a tokio socket never completes
/// here (use `#[tokio::test]` and `.await` for those, such as the
/// `artemis-axum` transports).
///
/// Calls may nest (a future polled by `block_on` may itself call
/// `block_on`): each call waits for its own waker.
///
/// Do not call it from inside an async runtime's worker thread (it blocks
/// that thread); `.await` the future there instead.
///
/// ```
/// use artemis_server::{Request, Server};
///
/// let server = Server::builder()
///     .sdl("type Query { answer: Int! }")
///     .query("answer", |_| Ok(42))
///     .build()
///     .unwrap();
/// let response = artemis_test::block_on(server.execute(Request::new("{ answer }")));
/// assert_eq!(response.to_json_string(), r#"{"data":{"answer":42}}"#);
/// ```
///
/// # Panics
///
/// If the future is pending, was not woken, and nothing holds its waker
/// any more (it registered it nowhere, or whatever held it dropped it
/// without waking it): such a future can never complete, so instead of
/// waiting for ever the call fails ("the future can never complete").
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let signal = Arc::new(Signal {
        thread: thread::current(),
        woken: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&signal));
    let mut cx = Context::from_waker(&waker);
    let mut state = BlockState::Polling;
    loop {
        match state {
            BlockState::Polling => {
                signal.woken.store(false, Ordering::SeqCst);
                if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                    debug_assert_eq!(transition(state, BlockEvent::Ready), BlockState::Done);
                    return output;
                }
                state = transition(state, signal.check());
            }
            BlockState::Parked => {
                // Returns on an unpark (ours, a nested frame's, spurious)
                // or after `RECHECK`; either way the frame checks again.
                thread::park_timeout(RECHECK);
                state = transition(state, signal.check());
            }
            BlockState::Stalled => panic!(
                "block_on: the future is pending, was not woken, and nothing holds its waker \
                 any more: the future can never complete (a source that never produces, or a \
                 waker dropped without waking it)"
            ),
            BlockState::Done => unreachable!("block_on returns when the future is ready"),
        }
    }
}

/// Poll `future` once with a waker that does nothing: `Some` if it is
/// already complete. For asserting that something is ready *now* (or not
/// yet) without waiting.
///
/// ```
/// assert_eq!(artemis_test::poll_once(std::future::ready(1)), Some(1));
/// assert_eq!(artemis_test::poll_once(std::future::pending::<()>()), None);
/// ```
pub fn poll_once<F: Future>(future: F) -> Option<F::Output> {
    let future = pin!(future);
    match future.poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// spec/BlockOn.tla's `After` / `Park` / `PollStep`, row by row: every
    /// (state, event) pair.
    #[test]
    fn transition_agrees_with_the_model_on_every_pair() {
        use BlockEvent::{Checked, Ready};
        use BlockState::{Done, Parked, Polling, Stalled};
        let c = |woken, held| Checked { woken, held };
        let rows = [
            (Polling, Ready, Done),
            (Polling, c(true, true), Polling),
            (Polling, c(true, false), Polling),
            (Polling, c(false, true), Parked),
            (Polling, c(false, false), Stalled),
            (Parked, Ready, Parked),
            (Parked, c(true, true), Polling),
            (Parked, c(true, false), Polling),
            (Parked, c(false, true), Parked),
            (Parked, c(false, false), Stalled),
            (Done, Ready, Done),
            (Done, c(true, true), Done),
            (Done, c(true, false), Done),
            (Done, c(false, true), Done),
            (Done, c(false, false), Done),
            (Stalled, Ready, Stalled),
            (Stalled, c(true, true), Stalled),
            (Stalled, c(true, false), Stalled),
            (Stalled, c(false, true), Stalled),
            (Stalled, c(false, false), Stalled),
        ];
        for (state, event, expected) in rows {
            assert_eq!(transition(state, event), expected, "{state:?} x {event:?}");
        }
    }

    #[test]
    fn a_waker_held_elsewhere_counts() {
        let signal = Arc::new(Signal {
            thread: thread::current(),
            woken: AtomicBool::new(false),
        });
        let waker = Waker::from(Arc::clone(&signal));
        assert_eq!(
            signal.check(),
            BlockEvent::Checked {
                woken: false,
                held: false
            }
        );
        let clone = waker.clone();
        assert_eq!(
            signal.check(),
            BlockEvent::Checked {
                woken: false,
                held: true
            }
        );
        clone.wake();
        assert_eq!(
            signal.check(),
            BlockEvent::Checked {
                woken: true,
                held: false
            }
        );
    }

    #[test]
    fn a_waker_dropped_while_parked_is_noticed() {
        let (tx, rx) = std::sync::mpsc::channel::<Waker>();
        let dropper = thread::spawn(move || {
            let waker = rx.recv().unwrap();
            thread::sleep(Duration::from_millis(20));
            drop(waker);
        });
        let mut tx = Some(tx);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            block_on(std::future::poll_fn(|cx| {
                if let Some(tx) = tx.take() {
                    tx.send(cx.waker().clone()).unwrap();
                }
                Poll::<()>::Pending
            }));
        }));
        dropper.join().unwrap();
        assert!(r.is_err());
    }
}
