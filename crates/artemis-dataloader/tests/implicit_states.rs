//! Regression tests for the bugs found by model-checking the batch / waiter
//! lifecycle (`spec/asis/BatchWaitersAsIs.tla`). Each test drives the real
//! loader through the shortest counterexample trace the checker printed.

use std::collections::HashMap;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use artemis_dataloader::{BatchLoader, DataLoader, LoaderConfig, LoaderRegistry};

/// A waker that counts its wakes. `Arc::strong_count` on it tells whether a
/// batch still holds a clone.
#[derive(Default)]
struct CountingWake {
    wakes: AtomicUsize,
}

impl Wake for CountingWake {
    fn wake(self: Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

fn poll_once<F: Future + Unpin>(fut: &mut F, waker: &Waker) -> Poll<F::Output> {
    let mut cx = Context::from_waker(waker);
    Pin::new(fut).poll(&mut cx)
}

/// Returns `k * 10` for every key; key `1` blocks until `gate` opens, key `2`
/// fails. With `max_batch_size = 1` each key is its own chunk.
#[derive(Clone, Default)]
struct GatedLoader {
    gate: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<Waker>>>,
}

struct Gated {
    gate: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<Waker>>>,
    keys: Vec<u64>,
}

impl Future for Gated {
    type Output = Result<HashMap<u64, u64>, String>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.keys.contains(&2) {
            return Poll::Ready(Err("chunk with key 2 failed".to_string()));
        }
        if self.keys.contains(&1) && !self.gate.load(Ordering::SeqCst) {
            *self.waker.lock().unwrap() = Some(cx.waker().clone());
            return Poll::Pending;
        }
        Poll::Ready(Ok(self.keys.iter().map(|&k| (k, k * 10)).collect()))
    }
}

impl BatchLoader for GatedLoader {
    type Key = u64;
    type Value = u64;
    type Error = String;

    fn load(&self, keys: &[u64]) -> impl Future<Output = Result<HashMap<u64, u64>, String>> + Send {
        Gated {
            gate: Arc::clone(&self.gate),
            waker: Arc::clone(&self.waker),
            keys: keys.to_vec(),
        }
    }
}

fn chunked_loader() -> (DataLoader<GatedLoader>, GatedLoader) {
    let backend = GatedLoader::default();
    let loader =
        DataLoader::with_config(backend.clone(), LoaderConfig::new().with_max_batch_size(1));
    // A non-empty cache sends `load_many` down the `SingleIndexed` path.
    loader.prime(99, 990);
    (loader, backend)
}

/// BW-2 (`NoWakerRetainedAfterFinish`), `load_many`.
///
/// Trace: `load_many([1, 2])` parks on slot 0 (key 1). Dispatch: chunk 1 (key 2)
/// fails, chunk 0 (key 1) stays in flight. A poll sees the failure and the
/// future returns `Err`. It must not leave its waker registered on the
/// still-unresolved slot 0.
#[test]
fn load_many_finishing_early_on_an_error_releases_its_waker() {
    let (loader, backend) = chunked_loader();
    let wake = Arc::new(CountingWake::default());
    let waker = Waker::from(Arc::clone(&wake));
    let noop = Waker::noop();

    let mut fut = loader.load_many([1, 2]);
    assert!(poll_once(&mut fut, &waker).is_pending());

    let mut dispatch = Box::pin(loader.dispatch());
    assert!(
        dispatch
            .as_mut()
            .poll(&mut Context::from_waker(noop))
            .is_pending()
    );

    // Woken or not, the next poll observes chunk 1's error.
    match poll_once(&mut fut, &waker) {
        Poll::Ready(Err(e)) => assert_eq!(e, "chunk with key 2 failed"),
        Poll::Ready(Ok(v)) => panic!("expected the chunk error, got {v:?}"),
        Poll::Pending => panic!("expected the chunk error, still pending"),
    }
    drop(fut);
    assert_eq!(
        Arc::strong_count(&wake),
        2, // `wake` + `waker`
        "a finished load_many still holds a waker clone inside the batch"
    );

    backend.gate.store(true, Ordering::SeqCst);
    assert_eq!(
        dispatch.as_mut().poll(&mut Context::from_waker(noop)),
        Poll::Ready(2)
    );
    assert_eq!(
        wake.wakes.load(Ordering::SeqCst),
        0,
        "a finished future was woken"
    );
}

/// BW-2 (`NoWakerRetainedAfterFinish`), `load_many_ordered`.
#[test]
fn load_many_ordered_finishing_early_on_an_error_releases_its_waker() {
    let (loader, backend) = chunked_loader();
    let wake = Arc::new(CountingWake::default());
    let waker = Waker::from(Arc::clone(&wake));
    let noop = Waker::noop();

    // The primed key mixed in sends it down the `SingleIndexed` path.
    let mut fut = loader.load_many_ordered([99, 1, 2]);
    assert!(poll_once(&mut fut, &waker).is_pending());

    let mut dispatch = Box::pin(loader.dispatch());
    assert!(
        dispatch
            .as_mut()
            .poll(&mut Context::from_waker(noop))
            .is_pending()
    );

    assert!(matches!(poll_once(&mut fut, &waker), Poll::Ready(Err(_))));
    drop(fut);
    assert_eq!(
        Arc::strong_count(&wake),
        2,
        "a finished load_many_ordered still holds a waker clone inside the batch"
    );

    backend.gate.store(true, Ordering::SeqCst);
    assert_eq!(
        dispatch.as_mut().poll(&mut Context::from_waker(noop)),
        Poll::Ready(2)
    );
    assert_eq!(wake.wakes.load(Ordering::SeqCst), 0);
}

#[derive(Clone, Copy)]
struct Identity;

impl BatchLoader for Identity {
    type Key = u64;
    type Value = u64;
    type Error = String;

    fn load(&self, keys: &[u64]) -> impl Future<Output = Result<HashMap<u64, u64>, String>> + Send {
        std::future::ready(Ok(keys.iter().map(|&k| (k, k)).collect()))
    }
}

fn expect_abort_panic<F: Future + Unpin>(fut: &mut F, waker: &Waker) {
    let panic = catch_unwind(AssertUnwindSafe(|| {
        let _ = poll_once(fut, waker);
    }))
    .expect_err("a load whose DataLoader is gone must not stay pending forever");
    let msg = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or_default();
    assert!(
        msg.contains("artemis-dataloader"),
        "unexpected panic: {msg}"
    );
}

/// BW-1 (`EveryFutureFinishes`).
///
/// Trace: `load(k)` parks; every handle to the loader is dropped while k is
/// still queued. Nothing can dispatch the batch any more, so the future must
/// be woken and abort (as for a cancelled dispatch) instead of hanging.
#[test]
fn dropping_a_loader_with_queued_keys_aborts_its_waiters() {
    for caching in [true, false] {
        let loader = DataLoader::with_config(Identity, LoaderConfig::new().with_caching(caching));
        let wake = Arc::new(CountingWake::default());
        let waker = Waker::from(Arc::clone(&wake));

        let mut parked = loader.load(1);
        let mut many = loader.load_many([2, 3]);
        let mut ordered = loader.load_many_ordered([3, 4]);
        let mut unpolled = loader.load(5);
        assert!(poll_once(&mut parked, &waker).is_pending());
        assert!(poll_once(&mut many, &waker).is_pending());
        assert!(poll_once(&mut ordered, &waker).is_pending());

        drop(loader);
        assert_eq!(
            wake.wakes.load(Ordering::SeqCst),
            3,
            "caching={caching}: parked loads were not woken when their loader was dropped"
        );
        expect_abort_panic(&mut parked, &waker);
        expect_abort_panic(&mut many, &waker);
        expect_abort_panic(&mut ordered, &waker);
        expect_abort_panic(&mut unpolled, &waker);
    }
}

/// BW-1 through the registry: replacing a registered loader that still has
/// queued keys drops it.
#[test]
fn replacing_a_registered_loader_with_queued_keys_aborts_its_waiters() {
    let mut registry = LoaderRegistry::new();
    registry.register(DataLoader::new(Identity));
    let wake = Arc::new(CountingWake::default());
    let waker = Waker::from(Arc::clone(&wake));

    let mut fut = registry.get::<Identity>().unwrap().load(7);
    assert!(poll_once(&mut fut, &waker).is_pending());

    registry.register(DataLoader::new(Identity));
    assert_eq!(wake.wakes.load(Ordering::SeqCst), 1);
    expect_abort_panic(&mut fut, &waker);
}

/// Dropping a loader whose queue is empty, or whose last batch was already
/// dispatched, changes nothing for futures that already have their value.
#[test]
fn dropping_a_loader_after_dispatch_keeps_results() {
    let loader = DataLoader::new(Identity);
    let wake = Arc::new(CountingWake::default());
    let waker = Waker::from(Arc::clone(&wake));
    let mut fut = loader.load(3);
    assert!(poll_once(&mut fut, &waker).is_pending());
    let mut dispatch = Box::pin(loader.dispatch());
    assert_eq!(
        dispatch
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(1)
    );
    drop(dispatch);
    drop(loader);
    assert_eq!(poll_once(&mut fut, &waker), Poll::Ready(Ok(Some(3))));
}
