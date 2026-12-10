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

    fn load_batch(
        &self,
        keys: &[u64],
    ) -> impl Future<Output = Result<HashMap<u64, u64>, String>> + Send {
        Gated {
            gate: Arc::clone(&self.gate),
            waker: Arc::clone(&self.waker),
            keys: keys.to_vec(),
        }
    }
}

fn chunked_loader() -> (DataLoader<GatedLoader>, GatedLoader) {
    let backend = GatedLoader::default();
    let loader = DataLoader::with_config(backend.clone(), LoaderConfig::new().max_batch_size(1));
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

    fn load_batch(
        &self,
        keys: &[u64],
    ) -> impl Future<Output = Result<HashMap<u64, u64>, String>> + Send {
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
        let loader = DataLoader::with_config(Identity, LoaderConfig::new().caching(caching));
        let one_counter = Arc::new(CountingWake::default());
        let many_counter = Arc::new(CountingWake::default());
        let ordered_counter = Arc::new(CountingWake::default());
        let one_waker = Waker::from(Arc::clone(&one_counter));
        let many_waker = Waker::from(Arc::clone(&many_counter));
        let ordered_waker = Waker::from(Arc::clone(&ordered_counter));

        let mut parked = loader.load(1);
        let mut many = loader.load_many([2, 3]);
        let mut ordered = loader.load_many_ordered([3, 4]);
        let mut unpolled = loader.load(5);
        assert!(poll_once(&mut parked, &one_waker).is_pending());
        assert!(poll_once(&mut many, &many_waker).is_pending());
        assert!(poll_once(&mut ordered, &ordered_waker).is_pending());

        drop(loader);
        assert_eq!(
            one_counter.wakes.load(Ordering::SeqCst),
            1,
            "caching={caching}: parked LoadFuture was not woken when its loader was dropped"
        );
        assert_eq!(
            many_counter.wakes.load(Ordering::SeqCst),
            1,
            "caching={caching}: parked LoadManyFuture was not woken when its loader was dropped"
        );
        assert_eq!(
            ordered_counter.wakes.load(Ordering::SeqCst),
            1,
            "caching={caching}: parked LoadManyOrderedFuture was not woken when its loader was dropped"
        );
        expect_abort_panic(&mut parked, &one_waker);
        expect_abort_panic(&mut many, &many_waker);
        expect_abort_panic(&mut ordered, &ordered_waker);
        expect_abort_panic(&mut unpolled, &one_waker);
    }
}

#[test]
fn deduplicated_same_waker_wakes_once_and_survives_partial_drop() {
    for caching in [true, false] {
        let loader = DataLoader::with_config(Identity, LoaderConfig::new().caching(caching));
        let wake = Arc::new(CountingWake::default());
        let waker = Waker::from(Arc::clone(&wake));

        let mut a = loader.load(1);
        let mut b = loader.load(2);
        let mut c = loader.load(3);
        assert!(poll_once(&mut a, &waker).is_pending());
        assert!(poll_once(&mut b, &waker).is_pending());
        assert!(poll_once(&mut c, &waker).is_pending());

        // Dropping two of the three futures must keep the shared waker registered for `c`.
        drop(a);
        drop(b);
        drop(loader);
        assert_eq!(
            wake.wakes.load(Ordering::SeqCst),
            1,
            "caching={caching}: surviving waiter was not woken once"
        );
        expect_abort_panic(&mut c, &waker);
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

// ---------------------------------------------------------------------------
// Regression tests for chunked dispatch coordination (`ChunkedDispatchAsIs.tla`)
// and multi-field future states (`LoadManyFutureAsIs.tla`).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum ScriptedOutcome {
    Ok,
    Err,
    Pending,
    Panic,
}

/// Returns scripted per-key outcomes. With `max_batch_size = 1`, each key is
/// its own chunk in `dispatch_chunked`.
#[derive(Clone)]
struct ScriptedChunkLoader {
    outcomes: Arc<Vec<ScriptedOutcome>>,
}

struct ScriptedChunkFuture {
    key: u64,
    outcome: ScriptedOutcome,
}

impl Future for ScriptedChunkFuture {
    type Output = Result<HashMap<u64, u64>, String>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.outcome {
            ScriptedOutcome::Ok => Poll::Ready(Ok(HashMap::from([(self.key, self.key * 10)]))),
            ScriptedOutcome::Err => Poll::Ready(Err(format!("chunk {} err", self.key))),
            ScriptedOutcome::Pending => Poll::Pending,
            ScriptedOutcome::Panic => panic!("scripted panic in chunk {}", self.key),
        }
    }
}

impl BatchLoader for ScriptedChunkLoader {
    type Key = u64;
    type Value = u64;
    type Error = String;

    fn load_batch(
        &self,
        keys: &[u64],
    ) -> impl Future<Output = Result<HashMap<u64, u64>, String>> + Send {
        let key = keys[0];
        let outcome = self.outcomes[usize::try_from(key).unwrap()];
        ScriptedChunkFuture { key, outcome }
    }
}

/// CD-2 / CD-3 (`PrefixFlushedBeforeLaterChunkPublished`,
/// `NoSucceededPrefixAbortedAfterLaterChunkPublished`):
///
/// With `num_chunks = 7` (`max_batch_size = 1`, group 0 = chunks 0..4,
/// group 1 = chunks 4..7):
/// - Group 0 (chunks 0..4) succeeds synchronously (`AllOk` -> buffered in `unified`).
/// - Group 1 chunk 4 succeeds synchronously (buffered in `maps[0]`), chunk 5
///   returns `Poll::Pending` (switching to chunked mode and publishing chunk 4),
///   and chunk 6 panics inside `poll_group_slots`.
///
/// Chunks 0..4 succeeded before chunk 4 was published and must remain resolved
/// (`Ok(Some(k * 10))`), not be aborted by `DispatchGuard::drop`.
#[test]
fn chunked_dispatch_group1_pending_then_panic_preserves_succeeded_group0() {
    use ScriptedOutcome::{Ok as SOk, Panic, Pending};

    let backend = ScriptedChunkLoader {
        outcomes: Arc::new(vec![SOk, SOk, SOk, SOk, SOk, Pending, Panic]),
    };
    let loader = DataLoader::with_config(backend, LoaderConfig::new().max_batch_size(1));
    let noop = Waker::noop();

    let mut futs: Vec<_> = (0..7).map(|k| loader.load(k)).collect();
    let mut dispatch = Box::pin(loader.dispatch());

    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _ = dispatch.as_mut().poll(&mut Context::from_waker(noop));
    }));
    assert!(panicked.is_err(), "chunk 6 should panic");
    drop(dispatch);

    // Chunk 4 was flushed before chunk 6 panicked.
    assert_eq!(poll_once(&mut futs[4], noop), Poll::Ready(Ok(Some(40))));
    // Group 0 (chunks 0..4) succeeded BEFORE group 1 started and must also be
    // resolved, not aborted.
    for (k, fut) in futs[0..4].iter_mut().enumerate() {
        assert_eq!(
            poll_once(fut, noop),
            Poll::Ready(Ok(Some(k as u64 * 10))),
            "chunk {k} succeeded in group 0 and must not be aborted"
        );
    }
    // Unresolved chunks 5 and 6 were aborted.
    expect_abort_panic(&mut futs[5], noop);
    expect_abort_panic(&mut futs[6], noop);
}

/// CD-2 / CD-3 shortest counterexample trace (`ChunkedDispatchAsIs.tla`, 9 states):
///
/// Group 0 (chunks 0..4) succeeds synchronously; group 1 chunk 4 returns `Err`
/// (publishing chunk 4), then chunk 5 panics inside `poll_group_slots`.
/// Chunks 0..4 must remain resolved (`Ok(Some(k * 10))`), not aborted.
#[test]
fn chunked_dispatch_group1_err_then_panic_preserves_succeeded_group0() {
    use ScriptedOutcome::{Err as SErr, Ok as SOk, Panic};

    let backend = ScriptedChunkLoader {
        outcomes: Arc::new(vec![SOk, SOk, SOk, SOk, SErr, Panic]),
    };
    let loader = DataLoader::with_config(backend, LoaderConfig::new().max_batch_size(1));
    let noop = Waker::noop();

    let mut futs: Vec<_> = (0..6).map(|k| loader.load(k)).collect();
    let mut dispatch = Box::pin(loader.dispatch());

    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _ = dispatch.as_mut().poll(&mut Context::from_waker(noop));
    }));
    assert!(panicked.is_err(), "chunk 5 should panic");
    drop(dispatch);

    assert_eq!(
        poll_once(&mut futs[4], noop),
        Poll::Ready(Err("chunk 4 err".to_string()))
    );
    for (k, fut) in futs[0..4].iter_mut().enumerate() {
        assert_eq!(
            poll_once(fut, noop),
            Poll::Ready(Ok(Some(k as u64 * 10))),
            "chunk {k} succeeded in group 0 and must not be aborted"
        );
    }
    expect_abort_panic(&mut futs[5], noop);
}

/// CD-1 (`InitChunksAtMostOnce`):
///
/// With 3 groups (`num_chunks = 9`, `max_batch_size = 1`): group 0 returns
/// `AllOk`, group 1 hits `Err` on chunk 4 (transitioning `Unified -> Chunked`),
/// and group 2 runs directly in `Chunked` mode. `Batch::init_chunks` must be
/// called exactly once (asserted in debug builds) and every chunk must resolve
/// with its expected outcome.
#[test]
fn chunked_dispatch_three_groups_transitions_once_without_reinit() {
    use ScriptedOutcome::{Err as SErr, Ok as SOk};

    let backend = ScriptedChunkLoader {
        outcomes: Arc::new(vec![SOk, SOk, SOk, SOk, SErr, SOk, SOk, SOk, SOk]),
    };
    let loader = DataLoader::with_config(backend, LoaderConfig::new().max_batch_size(1));
    let noop = Waker::noop();

    let mut futs: Vec<_> = (0..9).map(|k| loader.load(k)).collect();
    let mut dispatch = Box::pin(loader.dispatch());
    assert_eq!(
        dispatch.as_mut().poll(&mut Context::from_waker(noop)),
        Poll::Ready(9)
    );

    for (k, fut) in futs.iter_mut().enumerate() {
        if k == 4 {
            assert_eq!(
                poll_once(fut, noop),
                Poll::Ready(Err("chunk 4 err".to_string()))
            );
        } else {
            assert_eq!(poll_once(fut, noop), Poll::Ready(Ok(Some(k as u64 * 10))));
        }
    }
}

/// Loader whose value type is `Arc<()>` so tests can check `Arc::strong_count`
/// to verify futures do not retain cached values alongside an immediate error
/// or after an aborted poll unwinds.
#[derive(Clone, Default)]
struct TrackedLoader {
    fail_key: u64,
    gate: Arc<AtomicBool>,
}

struct TrackedFuture {
    keys: Vec<u64>,
    fail_key: u64,
    gate: Arc<AtomicBool>,
}

impl Future for TrackedFuture {
    type Output = Result<HashMap<u64, Arc<()>>, String>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.keys.contains(&self.fail_key) {
            return Poll::Ready(Err("cached failure".to_string()));
        }
        if !self.gate.load(Ordering::SeqCst) {
            return Poll::Pending;
        }
        Poll::Ready(Ok(self.keys.iter().map(|&k| (k, Arc::new(()))).collect()))
    }
}

impl BatchLoader for TrackedLoader {
    type Key = u64;
    type Value = Arc<()>;
    type Error = String;

    fn load_batch(
        &self,
        keys: &[u64],
    ) -> impl Future<Output = Result<HashMap<u64, Arc<()>>, String>> + Send {
        TrackedFuture {
            keys: keys.to_vec(),
            fail_key: self.fail_key,
            gate: Arc::clone(&self.gate),
        }
    }
}

/// LM-1 (`ImmediateErrorExclusive`), `LoadManyFuture` and `LoadManyOrderedFuture`:
///
/// When `load_many` / `load_many_ordered` sees a primed/cached value (key 10),
/// a cache miss (key 11), and then a cached error (key 20), the constructed
/// future must collapse immediately into its ready-error state instead of
/// retaining `results` and `pending` alongside `immediate_error`.
#[test]
fn load_many_and_ordered_cached_error_drops_prior_hits_immediately() {
    let backend = TrackedLoader {
        fail_key: 20,
        gate: Arc::new(AtomicBool::new(true)),
    };
    let loader = DataLoader::with_config(backend, LoaderConfig::new().cache_errors(true));
    let noop = Waker::noop();

    // Populate a cached error for key 20.
    let mut err_fut = loader.load(20);
    let mut d = Box::pin(loader.dispatch());
    assert_eq!(
        d.as_mut().poll(&mut Context::from_waker(noop)),
        Poll::Ready(1)
    );
    assert_eq!(
        poll_once(&mut err_fut, noop),
        Poll::Ready(Err("cached failure".to_string()))
    );

    // 1. LoadManyFuture: primed value (10), cache miss (11), cached error (20).
    let val_many = Arc::new(());
    loader.prime(10, Arc::clone(&val_many));
    let mut fut_many = loader.load_many([10, 11, 20]);
    loader.clear(&10);
    assert_eq!(
        Arc::strong_count(&val_many),
        1,
        "LoadManyFuture must not retain cached results alongside an immediate error"
    );
    assert_eq!(
        poll_once(&mut fut_many, noop),
        Poll::Ready(Err("cached failure".to_string()))
    );

    // 2. LoadManyOrderedFuture: primed value (10), cache miss (12), cached error (20).
    let val_ord = Arc::new(());
    loader.prime(10, Arc::clone(&val_ord));
    let mut fut_ord = loader.load_many_ordered([10, 12, 20]);
    loader.clear(&10);
    assert_eq!(
        Arc::strong_count(&val_ord),
        1,
        "LoadManyOrderedFuture must not retain cached results alongside an immediate error"
    );
    assert_eq!(
        poll_once(&mut fut_ord, noop),
        Poll::Ready(Err("cached failure".to_string()))
    );
}

fn expect_polled_after_completion_panic<F: Future + Unpin>(fut: &mut F, waker: &Waker) {
    let panic = catch_unwind(AssertUnwindSafe(|| {
        let _ = poll_once(fut, waker);
    }))
    .expect_err("re-polling a completed future must panic");
    let msg = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or_default();
    assert!(
        msg.contains("polled after completion"),
        "expected 'polled after completion' panic, got: {msg}"
    );
}

/// LM-2 (`AbortedUnwindMarksCompleted`):
///
/// When `LoadFuture`, `LoadManyFuture`, or `LoadManyOrderedFuture` unwinds via
/// `aborted()`, it must transition to `Completed` and release any held cached
/// values and pending batch wakers BEFORE panicking.
#[test]
fn aborted_poll_unwind_completes_futures_and_releases_values_and_wakers() {
    let noop = Waker::noop();

    // 1. Single-batch LoadFuture, LoadManyFuture, LoadManyOrderedFuture.
    {
        let backend = TrackedLoader {
            fail_key: 999,
            gate: Arc::new(AtomicBool::new(false)),
        };
        let loader = DataLoader::new(backend);
        let val_many = Arc::new(());
        let val_ord = Arc::new(());
        loader.prime(10, Arc::clone(&val_many));
        loader.prime(11, Arc::clone(&val_ord));

        let mut single = loader.load(1);
        let mut many = loader.load_many([10, 2]);
        let mut ordered = loader.load_many_ordered([11, 3]);
        loader.clear(&10);
        loader.clear(&11);

        // Drop loader while keys 1..3 are queued -> batch is aborted.
        drop(loader);

        expect_abort_panic(&mut single, noop);
        expect_abort_panic(&mut many, noop);
        expect_abort_panic(&mut ordered, noop);

        // Without dropping the futures: cached values must already be released,
        // and re-polling must report "polled after completion".
        assert_eq!(
            Arc::strong_count(&val_many),
            1,
            "LoadManyFuture must release cached results before abort unwind"
        );
        assert_eq!(
            Arc::strong_count(&val_ord),
            1,
            "LoadManyOrderedFuture must release cached results before abort unwind"
        );
        expect_polled_after_completion_panic(&mut single, noop);
        expect_polled_after_completion_panic(&mut many, noop);
        expect_polled_after_completion_panic(&mut ordered, noop);
    }

    // 2. Multi-batch LoadManyFuture and LoadManyOrderedFuture:
    // Batch A stays pending (in flight), Batch B is aborted (loader dropped).
    // Polling hits A (parks waker) then B (panics via aborted()).
    // Without dropping the future, Batch A must NOT retain the waker.
    {
        let backend = TrackedLoader {
            fail_key: 999,
            gate: Arc::new(AtomicBool::new(false)),
        };
        let loader = DataLoader::new(backend);

        // Enqueue key 1 in Batch A and start dispatching it (stays Pending).
        let _keep_a = loader.load(1);
        let mut dispatch_a = Box::pin(loader.dispatch());
        assert!(
            dispatch_a
                .as_mut()
                .poll(&mut Context::from_waker(noop))
                .is_pending()
        );

        // Now load_many([1, 2]) and load_many_ordered([1, 3]) span Batch A
        // (in-flight) and Batch B (queued).
        let mut many_multi = loader.load_many([1, 2]);
        let mut ord_multi = loader.load_many_ordered([1, 3]);

        // Cancel Batch B by starting dispatch_b and dropping it before completion.
        let mut dispatch_b = Box::pin(loader.dispatch());
        assert!(
            dispatch_b
                .as_mut()
                .poll(&mut Context::from_waker(noop))
                .is_pending()
        );
        drop(dispatch_b);

        let many_counter = Arc::new(CountingWake::default());
        let many_waker = Waker::from(Arc::clone(&many_counter));
        expect_abort_panic(&mut many_multi, &many_waker);
        assert_eq!(
            Arc::strong_count(&many_counter),
            2,
            "LoadManyFuture::Multi must drop pending sibling LoadFutures before abort unwind"
        );
        expect_polled_after_completion_panic(&mut many_multi, &many_waker);

        let ord_counter = Arc::new(CountingWake::default());
        let ord_waker = Waker::from(Arc::clone(&ord_counter));
        expect_abort_panic(&mut ord_multi, &ord_waker);
        assert_eq!(
            Arc::strong_count(&ord_counter),
            2,
            "LoadManyOrderedFuture::Multi must drop pending sibling LoadFutures before abort unwind"
        );
        expect_polled_after_completion_panic(&mut ord_multi, &ord_waker);
    }
}
