//! Minimal `std`-only concurrent join combinators for pinned boxed futures.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Polls a collection of `Send` unit futures concurrently to completion.
///
/// Completed futures are removed via `swap_remove` so subsequent polls only
/// visit still-pending futures without allocating auxiliary output buffers.
pub(crate) struct JoinAllUnit<'a> {
    pending: Vec<Pin<Box<dyn Future<Output = ()> + Send + 'a>>>,
}

impl<'a> JoinAllUnit<'a> {
    pub(crate) fn new(pending: Vec<Pin<Box<dyn Future<Output = ()> + Send + 'a>>>) -> Self {
        Self { pending }
    }
}

impl Future for JoinAllUnit<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut i = 0;
        while i < this.pending.len() {
            if this.pending[i].as_mut().poll(cx).is_ready() {
                drop(this.pending.swap_remove(i));
            } else {
                i += 1;
            }
        }

        if this.pending.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// Polls a collection of `Send` `usize`-returning futures concurrently to
/// completion and sums their outputs without allocating output vectors.
pub(crate) struct JoinAllSum<'a> {
    pending: Vec<Pin<Box<dyn Future<Output = usize> + Send + 'a>>>,
    total: usize,
}

impl<'a> JoinAllSum<'a> {
    pub(crate) fn new(pending: Vec<Pin<Box<dyn Future<Output = usize> + Send + 'a>>>) -> Self {
        Self { pending, total: 0 }
    }
}

impl Future for JoinAllSum<'_> {
    type Output = usize;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut i = 0;
        while i < this.pending.len() {
            if let Poll::Ready(n) = this.pending[i].as_mut().poll(cx) {
                this.total += n;
                drop(this.pending.swap_remove(i));
            } else {
                i += 1;
            }
        }

        if this.pending.is_empty() {
            Poll::Ready(this.total)
        } else {
            Poll::Pending
        }
    }
}
