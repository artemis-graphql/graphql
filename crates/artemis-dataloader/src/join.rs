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
        remaining: usize,
        total: usize,
    },
    Spilled {
        pending: Vec<BoxedDispatchFuture<'a>>,
        total: usize,
    },
}

impl<'a> JoinAllSum<'a> {
    pub(crate) fn inline(
        pending: [Option<BoxedDispatchFuture<'a>>; INLINE_JOIN_CAP],
        count: usize,
    ) -> Self {
        Self::Inline {
            pending,
            remaining: count,
            total: 0,
        }
    }

    pub(crate) fn spilled(pending: Vec<BoxedDispatchFuture<'a>>) -> Self {
        Self::Spilled { pending, total: 0 }
    }
}

impl Future for JoinAllSum<'_> {
    type Output = usize;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut() {
            Self::Inline {
                pending,
                remaining,
                total,
            } => {
                for slot in pending.iter_mut() {
                    if let Some(fut) = slot
                        && let Poll::Ready(n) = fut.as_mut().poll(cx)
                    {
                        *total += n;
                        *slot = None;
                        *remaining -= 1;
                    }
                }
                if *remaining == 0 {
                    Poll::Ready(*total)
                } else {
                    Poll::Pending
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
                    Poll::Ready(*total)
                } else {
                    Poll::Pending
                }
            }
        }
    }
}
