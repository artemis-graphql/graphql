//! Minimal `std`-only concurrent join combinator for pinned boxed futures.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

pub(crate) type BoxedDispatchFuture<'a> = Pin<Box<dyn Future<Output = usize> + Send + 'a>>;

/// Inline capacity for [`JoinAllSum`] before spilling to a heap `Vec`.
pub(crate) const INLINE_JOIN_CAP: usize = 4;

/// Polls a collection of `Send` `usize`-returning futures concurrently to
/// completion and sums their outputs without allocating output vectors.
///
/// Up to [`INLINE_JOIN_CAP`] futures are stored inline on the stack (avoiding a
/// `Vec` allocation for the common 2–4 concurrent loader wave).
pub(crate) enum JoinAllSum<'a> {
    Inline {
        pending: [Option<BoxedDispatchFuture<'a>>; INLINE_JOIN_CAP],
        total: usize,
    },
    Spilled {
        pending: Vec<BoxedDispatchFuture<'a>>,
        total: usize,
    },
    Completed,
}

impl<'a> JoinAllSum<'a> {
    pub(crate) fn inline(pending: [Option<BoxedDispatchFuture<'a>>; INLINE_JOIN_CAP]) -> Self {
        Self::Inline { pending, total: 0 }
    }

    pub(crate) fn spilled(pending: Vec<BoxedDispatchFuture<'a>>) -> Self {
        Self::Spilled { pending, total: 0 }
    }
}

impl Future for JoinAllSum<'_> {
    type Output = usize;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this {
            Self::Inline { pending, total } => {
                let mut any_pending = false;
                for slot in pending.iter_mut() {
                    if let Some(fut) = slot {
                        if let Poll::Ready(n) = fut.as_mut().poll(cx) {
                            *total += n;
                            *slot = None;
                        } else {
                            any_pending = true;
                        }
                    }
                }
                if any_pending {
                    Poll::Pending
                } else {
                    let out = *total;
                    *this = Self::Completed;
                    Poll::Ready(out)
                }
            }
            Self::Spilled { pending, total } => {
                let mut i = 0;
                while i < pending.len() {
                    if let Poll::Ready(n) = pending[i].as_mut().poll(cx) {
                        *total += n;
                        drop(pending.swap_remove(i));
                    } else {
                        i += 1;
                    }
                }

                if pending.is_empty() {
                    let out = *total;
                    *this = Self::Completed;
                    Poll::Ready(out)
                } else {
                    Poll::Pending
                }
            }
            Self::Completed => panic!("JoinAllSum polled after completion"),
        }
    }
}
