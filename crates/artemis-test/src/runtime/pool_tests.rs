//! The per-thread Signal/Waker pool (PR #47; spec/BlockOn.tla, `Release`
//! and `PoolCheck`): a pair is reused only when nobody else holds a clone
//! of its waker, so a later frame never sees a stale waker's wake; a
//! pooled pair's stale `woken` flag is cleared before the first poll; the
//! pool is per thread, bounded, and works while thread-locals are torn
//! down.

use std::sync::Weak;
use std::sync::mpsc;

use super::*;

/// The pairs in this thread's pool: (strong count, woken, thread).
fn pooled() -> Vec<(usize, bool, thread::ThreadId)> {
    SIGNAL_POOL.with(|pool| {
        pool.borrow()
            .iter()
            .map(|(s, _)| {
                (
                    Arc::strong_count(s),
                    s.woken.load(Ordering::SeqCst),
                    s.thread.id(),
                )
            })
            .collect()
    })
}

fn pool_len() -> usize {
    SIGNAL_POOL.with(|pool| pool.borrow().len())
}

/// Run `f` on a new thread (a fresh, empty pool): its result, or `Err`
/// with the panic message; fails the test if it takes over 20 s (a hang).
fn bounded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
            p.downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_default()
        });
        let _ = tx.send(r);
    });
    rx.recv_timeout(Duration::from_secs(20))
        .expect("block_on hung")
}

fn stall_message() -> &'static str {
    "the future can never complete"
}

/// A future pending once, woken from another thread after `delay`.
fn woken_later(delay: Duration) -> impl Future<Output = ()> {
    let mut sent = false;
    std::future::poll_fn(move |cx| {
        if sent {
            return Poll::Ready(());
        }
        sent = true;
        let waker = cx.waker().clone();
        thread::spawn(move || {
            thread::sleep(delay);
            waker.wake();
        });
        Poll::Pending
    })
}

/// spec/BlockOn.tla's `Release`, row by row: whether a frame's pair goes
/// back to the pool, by (a clone of the waker is left, the pool is full).
#[test]
fn release_agrees_with_the_model_on_every_row() {
    for (clone_left, full, pooled_expected) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
        (true, true, false),
    ] {
        let row = bounded(move || {
            // Fill the pool: hold MAX_POOLED_SIGNALS fresh pairs, then
            // give them all back.
            if full {
                let guards: Vec<_> = (0..MAX_POOLED_SIGNALS)
                    .map(|_| PooledSignal::acquire())
                    .collect();
                drop(guards);
                assert_eq!(pool_len(), MAX_POOLED_SIGNALS);
            }
            // The frame under test takes a pair (from the pool when it is
            // full); make the pool full again behind its back.
            let guard = PooledSignal::acquire();
            if full {
                let extra = Arc::new(Signal {
                    thread: thread::current(),
                    woken: AtomicBool::new(false),
                });
                let waker = Waker::from(Arc::clone(&extra));
                SIGNAL_POOL.with(|pool| pool.borrow_mut().push((extra, waker)));
            }
            let before = pool_len();
            let (signal, waker) = guard.parts();
            let weak: Weak<Signal> = Arc::downgrade(signal);
            let clone = clone_left.then(|| waker.clone());
            drop(guard);
            let pooled_now = pool_len() == before + 1;
            let alive = weak.upgrade().is_some();
            drop(clone);
            (pooled_now, alive, weak.upgrade().is_some())
        })
        .unwrap();
        let (pooled_now, alive_at_drop, alive_after) = row;
        assert_eq!(
            pooled_now, pooled_expected,
            "clone {clone_left}, full {full}"
        );
        // A pair not pooled lives exactly as long as its clone.
        assert_eq!(
            alive_at_drop,
            pooled_expected || clone_left,
            "clone {clone_left}, full {full}"
        );
        assert_eq!(
            alive_after, pooled_expected,
            "clone {clone_left}, full {full}"
        );
    }
}

/// A future that woke its own waker and then completed leaves the pooled
/// pair's flag set (`ProbeStaleFlag`); the next frame clears it before its
/// first poll, so a future that can never complete still stalls.
#[test]
fn a_stale_flag_on_a_pooled_pair_does_not_hide_a_stall() {
    let r = bounded(|| {
        block_on(std::future::poll_fn(|cx| {
            cx.waker().wake_by_ref();
            Poll::Ready(())
        }));
        let pool = pooled();
        assert_eq!(pool.len(), 1);
        assert!(pool[0].1, "the pooled pair's flag is stale");
        block_on(std::future::pending::<()>());
    });
    assert!(r.unwrap_err().contains(stall_message()));
}

/// Clones handed to other threads, which wake and drop them at any moment
/// (also while `block_on` returns and reads the count): a pooled pair
/// never has a clone (its count stays 2), belongs to this thread, and
/// later frames still wait for their own wake-ups and still notice
/// stalls.
#[test]
fn clones_woken_and_dropped_on_other_threads_never_reach_a_later_frame() {
    bounded(|| {
        let mut workers = Vec::new();
        for i in 0..2000_u32 {
            let (tx, rx) = mpsc::channel::<Waker>();
            workers.push(thread::spawn(move || {
                let waker = rx.recv().unwrap();
                for _ in 0..(i % 7) * 50 {
                    std::hint::spin_loop();
                }
                if i % 2 == 0 {
                    waker.wake_by_ref();
                }
                drop(waker);
            }));
            block_on(std::future::poll_fn(|cx| {
                tx.send(cx.waker().clone()).unwrap();
                Poll::Ready(())
            }));
            for (count, _, owner) in pooled() {
                assert_eq!(count, 2, "a pooled pair has a clone (iteration {i})");
                assert_eq!(owner, thread::current().id());
            }
            if i % 100 == 0 {
                block_on(woken_later(Duration::from_millis(1)));
            }
            if workers.len() > 32 {
                for w in workers.drain(..) {
                    w.join().unwrap();
                }
            }
        }
        for w in workers {
            w.join().unwrap();
        }
    })
    .unwrap();
    let r = bounded(|| {
        for _ in 0..50 {
            let (tx, rx) = mpsc::channel::<Waker>();
            let dropper = thread::spawn(move || drop(rx.recv().unwrap()));
            block_on(std::future::poll_fn(|cx| {
                tx.send(cx.waker().clone()).unwrap();
                Poll::Ready(())
            }));
            dropper.join().unwrap();
        }
        block_on(std::future::pending::<()>());
    });
    assert!(r.unwrap_err().contains(stall_message()));
}

/// Nested frames never share a pair (Exclusive), at any depth, and B-1
/// still holds when the pairs come from the pool: the outer frame's wake
/// is not consumed by the inner one.
#[test]
fn nested_frames_take_distinct_pairs() {
    fn nest(depth: usize, seen: &mut Vec<*const ()>) {
        block_on(std::future::poll_fn(|cx| {
            seen.push(cx.waker().data());
            if depth > 0 {
                nest(depth - 1, seen);
            }
            Poll::Ready(())
        }));
    }
    bounded(|| {
        for round in 0..3 {
            let mut seen = Vec::new();
            nest(5, &mut seen);
            let mut distinct = seen.clone();
            distinct.sort();
            distinct.dedup();
            assert_eq!(distinct.len(), seen.len(), "round {round}: {seen:?}");
        }
        // B-1 with pooled pairs: the outer future is woken while the inner
        // block_on runs; the outer frame must still be polled again.
        for _ in 0..20 {
            let mut polls = 0;
            block_on(std::future::poll_fn(|cx| {
                polls += 1;
                if polls > 1 {
                    return Poll::Ready(());
                }
                let outer = cx.waker().clone();
                block_on(std::future::poll_fn(|inner| {
                    outer.wake_by_ref();
                    inner.waker().wake_by_ref();
                    Poll::Ready(())
                }));
                drop(outer);
                Poll::Pending
            }));
        }
    })
    .unwrap();
}

/// More frames at once than the pool keeps: the extra pairs are dropped,
/// the pool stays at its bound, and every later frame still works.
#[test]
fn more_frames_than_the_pool_keeps() {
    fn nest(depth: usize) {
        block_on(async move {
            if depth > 0 {
                nest(depth - 1);
            }
        });
    }
    bounded(|| {
        nest(MAX_POOLED_SIGNALS * 2);
        assert_eq!(pool_len(), MAX_POOLED_SIGNALS);
        assert!(pooled().iter().all(|(count, _, _)| *count == 2));
        nest(MAX_POOLED_SIGNALS * 2);
        assert_eq!(pool_len(), MAX_POOLED_SIGNALS);
        block_on(woken_later(Duration::from_millis(1)));
    })
    .unwrap();
}

/// A future that panics: its pair goes back to the pool unless the
/// future itself still holds a clone (the future is dropped after the
/// pair); either way the next frames work.
#[test]
fn a_panicking_future_leaves_the_pool_usable() {
    bounded(|| {
        let r = std::panic::catch_unwind(|| {
            block_on(std::future::poll_fn(|_| -> Poll<()> { panic!("boom") }));
        });
        assert!(r.is_err());
        assert_eq!(pooled().len(), 1);
        assert_eq!(pooled()[0].0, 2);
        // The future keeps a clone of its waker in itself when it panics.
        let r = std::panic::catch_unwind(|| {
            let mut kept: Vec<Waker> = Vec::new();
            block_on(std::future::poll_fn(move |cx| -> Poll<()> {
                kept.push(cx.waker().clone());
                panic!("boom")
            }));
        });
        assert!(r.is_err());
        assert!(pooled().iter().all(|(count, _, _)| *count == 2));
        block_on(woken_later(Duration::from_millis(1)));
    })
    .unwrap();
    let r = bounded(|| {
        let _ = std::panic::catch_unwind(|| {
            block_on(std::future::poll_fn(|_| -> Poll<()> { panic!("boom") }));
        });
        block_on(std::future::pending::<()>());
    });
    assert!(r.unwrap_err().contains(stall_message()));
}

/// `block_on` in a thread-local's destructor, while the thread's
/// thread-locals (the pool among them) are being torn down: it falls back
/// to a fresh pair (`try_with`) and still waits for its wake-up.
#[test]
fn block_on_works_while_thread_locals_are_torn_down() {
    struct OnExit(Option<mpsc::Sender<u32>>);
    impl Drop for OnExit {
        fn drop(&mut self) {
            // Use the pool first so its destructor may already have run.
            let n = block_on(async {
                woken_later(Duration::from_millis(5)).await;
                7
            });
            let _ = self.0.take().unwrap().send(n);
        }
    }
    thread_local! {
        static ON_EXIT: RefCell<Option<OnExit>> = const { RefCell::new(None) };
    }
    for pool_first in [false, true] {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            if pool_first {
                // The pool is created (and registered for destruction)
                // before ON_EXIT, so it is destroyed after it, or the
                // other way round: both orders are covered.
                block_on(async {});
            }
            ON_EXIT.with(|slot| *slot.borrow_mut() = Some(OnExit(Some(tx))));
            if !pool_first {
                block_on(async {});
            }
        })
        .join()
        .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(20)),
            Ok(7),
            "pool first: {pool_first}"
        );
    }
}

/// A pair never moves to another thread: each thread's pool holds pairs
/// that unpark that thread, whichever threads woke them.
#[test]
fn pairs_stay_on_their_thread() {
    let threads: Vec<_> = (0..4)
        .map(|_| {
            thread::spawn(|| {
                for _ in 0..20 {
                    block_on(woken_later(Duration::from_micros(200)));
                    block_on(async { block_on(woken_later(Duration::from_micros(100))) });
                }
                let me = thread::current().id();
                let pool = pooled();
                assert_ne!(pool.len(), 0);
                assert!(
                    pool.iter()
                        .all(|(count, _, owner)| *count == 2 && *owner == me)
                );
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}
