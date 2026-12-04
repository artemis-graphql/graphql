//! Minimal `std`-only concurrent `join_all` for pinned boxed futures.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Polls a collection of `Send` futures concurrently to completion and returns
/// their outputs in input order.
pub(crate) struct JoinAll<'a, T> {
    futures: Vec<Option<Pin<Box<dyn Future<Output = T> + Send + 'a>>>>,
    outputs: Vec<Option<T>>,
    remaining: usize,
}

impl<'a, T> JoinAll<'a, T> {
    pub(crate) fn new(futures: Vec<Pin<Box<dyn Future<Output = T> + Send + 'a>>>) -> Self {
        let len = futures.len();
        let mut outputs = Vec::with_capacity(len);
        outputs.resize_with(len, || None);
        Self {
            futures: futures.into_iter().map(Some).collect(),
            outputs,
            remaining: len,
        }
    }
}

impl<T> Future for JoinAll<'_, T>
where
    T: Unpin,
{
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        for i in 0..this.futures.len() {
            if let Some(fut) = this.futures[i].as_mut()
                && let Poll::Ready(val) = fut.as_mut().poll(cx)
            {
                this.futures[i] = None;
                this.outputs[i] = Some(val);
                this.remaining -= 1;
            }
        }

        if this.remaining == 0 {
            let results = this
                .outputs
                .iter_mut()
                .map(|slot| slot.take().expect("all outputs populated"))
                .collect();
            Poll::Ready(results)
        } else {
            Poll::Pending
        }
    }
}
