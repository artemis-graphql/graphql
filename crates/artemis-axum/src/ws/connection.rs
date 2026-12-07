//! The connection driver: one task per connection runs the socket (reads,
//! writes, timers), the connection's state machine ([`lifecycle::transition`]),
//! and every active operation's [`ResponseStream`] ([`lifecycle::op_transition`]).
//!
//! Operations are polled directly in this task only after the socket reports
//! ready (`Sink::poll_ready`), so zero frames are buffered ahead per operation
//! when a client stops reading, and removing an operation on a client's
//! `complete` drops its stream at once with no in-flight frame race. Control
//! replies (`pong`, `connection_ack`, refusals, keep-alive `ping`) are written
//! before operation frames, and when several operations are active they are
//! polled round-robin from a ready queue driven by per-slot wakers so idle
//! operations are not scanned and no operation can starve another.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use artemis_core::{GraphQLError, OrderedMap, RequestData, Value};
use artemis_server::{
    Request, Response as GraphQLResponse, ResponseStream, persisted_query_not_supported_response,
};
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes};
use bytes::BytesMut;
use futures_core::Stream;
use futures_sink::Sink;
use http::request::Parts;
use tokio::time::{Instant, Interval, MissedTickBehavior, Sleep};

use super::lifecycle::{Action, CloseKind, Event, OpEvent, OpStage, Phase};
use super::message::{self, ClientMessage, Invalid, OperationFrames};
use super::{Config, ConnectionData, ConnectionInit, ConnectionRejected, InitHook};
use crate::params::Params;

/// Control replies (`pong`, `connection_ack`, refusals) queued before the
/// connection stops reading until the socket takes them.
const CONTROL_LIMIT: usize = 16;

/// Socket reads and writes handled in one poll before flushing and yielding
/// to the runtime.
const BUDGET: usize = 64;

/// How long a close frame may take to be written before the connection
/// gives up on the peer.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Active operations above which an `id -> slot` hash map is allocated; up to
/// this count a linear scan over the slot vec avoids hashing and allocation.
const ID_INDEX_THRESHOLD: usize = 8;

/// The outcome of the connection init hook.
enum HookOutcome {
    Accepted(ConnectionData),
    Rejected(ConnectionRejected),
    Panicked,
}

type HookFuture = Pin<Box<dyn Future<Output = HookOutcome> + Send>>;
type SubscribeFuture =
    Pin<Box<dyn Future<Output = Result<ResponseStream, GraphQLResponse>> + Send>>;

/// Shared wakeup state between the connection task, the socket's read waker,
/// and per-operation wakers (when more than one operation is active).
struct ConnWake {
    /// Whether the socket's read side has been woken since its last
    /// `Poll::Pending`, so outbound-frame polls do not re-enter
    /// `socket.poll_next` (tungstenite zeroes its read buffer before calling
    /// `read()` on every `poll_next`).
    readable: AtomicBool,
    /// Whether `ready_ops` has slots waiting to be drained into `Connection`.
    has_ready: AtomicBool,
    ready_ops: Mutex<VecDeque<usize>>,
    task: Mutex<Option<Waker>>,
}

impl ConnWake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            readable: AtomicBool::new(true),
            has_ready: AtomicBool::new(false),
            ready_ops: Mutex::new(VecDeque::new()),
            task: Mutex::new(None),
        })
    }

    fn set_task(&self, waker: Waker) {
        *self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker);
    }

    fn wake_task(&self) {
        if let Some(waker) = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            waker.wake_by_ref();
        }
    }

    fn push_ready(&self, slot: usize) {
        self.ready_ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(slot);
        self.has_ready.store(true, Ordering::Release);
        self.wake_task();
    }

    fn drain_ready(&self, dst: &mut VecDeque<usize>) {
        if self.has_ready.swap(false, Ordering::AcqRel) {
            let mut guard = self
                .ready_ops
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            dst.append(&mut *guard);
        }
    }

    fn clear_ready(&self) {
        self.has_ready.store(false, Ordering::Release);
        self.ready_ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

/// Waker passed to `socket.poll_next`: marks the socket readable and wakes the
/// connection task.
impl Wake for ConnWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.readable.store(true, Ordering::Release);
        self.wake_task();
    }
}

/// Per-operation waker used when a connection has more than one active
/// operation: marks its slot ready once and wakes the connection task.
struct OpWaker {
    slot: usize,
    queued: AtomicBool,
    conn: Arc<ConnWake>,
}

impl OpWaker {
    fn new(slot: usize, conn: Arc<ConnWake>) -> Arc<Self> {
        Arc::new(Self {
            slot,
            queued: AtomicBool::new(false),
            conn,
        })
    }

    /// Push `self.slot` into `local` unless it is already queued.
    fn enqueue_local(&self, local: &mut VecDeque<usize>) {
        if !self.queued.swap(true, Ordering::SeqCst) {
            local.push_back(self.slot);
        }
    }
}

impl Wake for OpWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.queued.swap(true, Ordering::SeqCst) {
            self.conn.push_ready(self.slot);
        }
    }
}

/// Where an operation's execution sits.
enum OpState {
    /// Context hook failed or panicked synchronously; send this error frame
    /// once the socket is ready.
    ImmediateError(Vec<GraphQLError>),
    /// Running `Server::subscribe(request)`; boxed so the large setup future
    /// is freed as soon as streaming begins.
    Subscribing(SubscribeFuture),
    /// Streaming responses directly inline.
    Streaming(ResponseStream),
}

/// One active operation owned by the connection.
struct OpSlot {
    id: Arc<str>,
    frames: OperationFrames,
    stage: OpStage,
    state: OpState,
    /// Present while more than one operation is active (lazily created on the
    /// 1 -> 2 transition); when only one operation is active it is polled with
    /// the connection's own `Context`.
    waker: Option<Arc<OpWaker>>,
}

/// What polling one operation produced.
enum OpOutput {
    Next(Utf8Bytes),
    Complete(Utf8Bytes),
    Error(Utf8Bytes),
    Pending,
}

impl OpSlot {
    fn poll(
        &mut self,
        cx: &mut Context<'_>,
        frame_buf: &mut BytesMut,
        frame_hint: &mut u32,
    ) -> OpOutput {
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            self.poll_inner(cx, frame_buf, frame_hint)
        }));
        if let Ok(output) = result {
            output
        } else {
            // Drop the panicked future/stream before building the error.
            drop_isolated(std::mem::replace(
                &mut self.state,
                OpState::ImmediateError(Vec::new()),
            ));
            OpOutput::Error(
                self.frames
                    .error(&[GraphQLError::new("Internal server error")]),
            )
        }
    }

    fn poll_inner(
        &mut self,
        cx: &mut Context<'_>,
        frame_buf: &mut BytesMut,
        frame_hint: &mut u32,
    ) -> OpOutput {
        if let OpState::ImmediateError(errors) = &mut self.state {
            let errors = std::mem::take(errors);
            return OpOutput::Error(self.frames.error(&errors));
        }
        if let OpState::Subscribing(fut) = &mut self.state {
            match fut.as_mut().poll(cx) {
                Poll::Pending => return OpOutput::Pending,
                Poll::Ready(Err(response)) => {
                    let errors = if response.errors.is_empty() {
                        vec![GraphQLError::new("The operation could not be executed")]
                    } else {
                        response.errors
                    };
                    return OpOutput::Error(self.frames.error(&errors));
                }
                Poll::Ready(Ok(stream)) => {
                    self.state = OpState::Streaming(stream);
                }
            }
        }
        let OpState::Streaming(stream) = &mut self.state else {
            unreachable!("state transitioned to Streaming above");
        };
        match Pin::new(stream).poll_next(cx) {
            Poll::Ready(Some(response)) => {
                OpOutput::Next(self.frames.next_into(&response, frame_buf, frame_hint))
            }
            Poll::Ready(None) => OpOutput::Complete(self.frames.complete_into(frame_buf)),
            Poll::Pending => OpOutput::Pending,
        }
    }
}

/// An operation's stream (or its subscribe future) is application code, and
/// so is its `Drop`. With a task per operation (PR #36) a panic there was
/// contained by tokio's task cancellation; polled inline it would unwind
/// through the connection task (no close frame, every other operation
/// lost), and two such drops in one `clear` would abort the process. Every
/// path that drops an operation (client `complete`, its last frame, a
/// panic, closing, the connection future dropped) goes through here.
impl Drop for OpSlot {
    fn drop(&mut self) {
        drop_isolated(std::mem::replace(
            &mut self.state,
            OpState::ImmediateError(Vec::new()),
        ));
    }
}

/// Drop `value`, containing a panic out of its destructor.
fn drop_isolated<T>(value: T) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(move || drop(value)));
}

/// Multi-operation storage, boxed lazily only when a connection runs 2+
/// operations at once.
struct MultiOps {
    slots: Vec<Option<OpSlot>>,
    free: Vec<usize>,
    active: usize,
    id_index: Option<HashMap<Arc<str>, usize>>,
    local_ready: VecDeque<usize>,
}

impl MultiOps {
    fn from_pair(mut first: OpSlot, mut second: OpSlot, wake: &Arc<ConnWake>) -> Box<Self> {
        let mut local_ready = VecDeque::with_capacity(4);
        let w0 = first
            .waker
            .get_or_insert_with(|| OpWaker::new(0, Arc::clone(wake)));
        w0.enqueue_local(&mut local_ready);
        let w1 = OpWaker::new(1, Arc::clone(wake));
        w1.enqueue_local(&mut local_ready);
        second.waker = Some(w1);
        Box::new(Self {
            slots: vec![Some(first), Some(second)],
            free: Vec::new(),
            active: 2,
            id_index: None,
            local_ready,
        })
    }

    fn contains_id(&self, id: &str) -> bool {
        if let Some(index) = &self.id_index {
            index.contains_key(id)
        } else {
            self.slots
                .iter()
                .any(|s| s.as_ref().is_some_and(|op| op.id.as_ref() == id))
        }
    }

    fn insert(&mut self, mut op: OpSlot, wake: &Arc<ConnWake>) {
        let slot = if let Some(free) = self.free.pop() {
            free
        } else {
            let idx = self.slots.len();
            self.slots.push(None);
            idx
        };
        let w = OpWaker::new(slot, Arc::clone(wake));
        w.enqueue_local(&mut self.local_ready);
        op.waker = Some(w);
        let id = Arc::clone(&op.id);
        self.slots[slot] = Some(op);
        self.active += 1;

        if let Some(index) = &mut self.id_index {
            index.insert(id, slot);
        } else if self.active > ID_INDEX_THRESHOLD {
            let mut map = HashMap::with_capacity(self.active * 2);
            for (idx, entry) in self.slots.iter().enumerate() {
                if let Some(entry_op) = entry {
                    map.insert(Arc::clone(&entry_op.id), idx);
                }
            }
            self.id_index = Some(map);
        }
    }

    fn remove_by_id(&mut self, id: &str) -> Option<OpSlot> {
        let slot = if let Some(index) = &self.id_index {
            *index.get(id)?
        } else {
            self.slots
                .iter()
                .position(|s| s.as_ref().is_some_and(|op| op.id.as_ref() == id))?
        };
        self.remove_slot(slot)
    }

    fn remove_slot(&mut self, slot: usize) -> Option<OpSlot> {
        let op = self.slots.get_mut(slot)?.take()?;
        self.active -= 1;
        self.free.push(slot);
        if let Some(index) = &mut self.id_index {
            index.remove(&op.id);
        }
        Some(op)
    }

    fn take_sole(&mut self) -> Option<OpSlot> {
        let idx = self.slots.iter().position(Option::is_some)?;
        let mut op = self.slots[idx].take()?;
        op.waker = None;
        Some(op)
    }
}

/// Active operations on a connection: 0 or 1 operations live inline with zero
/// table allocations; 2+ operations box [`MultiOps`].
enum OpTable {
    Empty,
    One(OpSlot),
    Many(Box<MultiOps>),
}

impl OpTable {
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Many(m) => m.active,
        }
    }

    const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    fn contains_id(&self, id: &str) -> bool {
        match self {
            Self::Empty => false,
            Self::One(op) => op.id.as_ref() == id,
            Self::Many(m) => m.contains_id(id),
        }
    }

    fn insert(&mut self, id: Arc<str>, state: OpState, wake: &Arc<ConnWake>) {
        let frames = OperationFrames::new(&id);
        let op = OpSlot {
            id,
            frames,
            stage: OpStage::Registered,
            state,
            waker: None,
        };
        match std::mem::replace(self, Self::Empty) {
            Self::Empty => *self = Self::One(op),
            Self::One(first) => *self = Self::Many(MultiOps::from_pair(first, op, wake)),
            Self::Many(mut multi) => {
                multi.insert(op, wake);
                *self = Self::Many(multi);
            }
        }
    }

    fn remove_by_id(&mut self, id: &str, wake: &ConnWake) -> Option<OpSlot> {
        match self {
            Self::Empty => None,
            Self::One(op) => {
                if op.id.as_ref() == id {
                    let Self::One(op) = std::mem::replace(self, Self::Empty) else {
                        unreachable!()
                    };
                    Some(op)
                } else {
                    None
                }
            }
            Self::Many(multi) => {
                let removed = multi.remove_by_id(id)?;
                self.collapse_if_small(wake);
                Some(removed)
            }
        }
    }

    fn collapse_if_small(&mut self, wake: &ConnWake) {
        if let Self::Many(multi) = self {
            if multi.active == 0 {
                *self = Self::Empty;
                wake.clear_ready();
            } else if multi.active == 1 {
                let sole = multi.take_sole().expect("active == 1");
                *self = Self::One(sole);
                wake.clear_ready();
            }
        }
    }

    fn clear(&mut self, wake: &ConnWake) {
        match std::mem::replace(self, Self::Empty) {
            Self::Empty => {}
            Self::One(op) => {
                let _ = op.stage.on(OpEvent::ConnectionClosed);
            }
            Self::Many(multi) => {
                for op in multi.slots.into_iter().flatten() {
                    let _ = op.stage.on(OpEvent::ConnectionClosed);
                }
            }
        }
        wake.clear_ready();
    }
}

/// Control reply queue with 1 inline slot (`connection_ack`, single `pong` or
/// keep-alive `ping` never allocates a `VecDeque` buffer on the heap).
enum ControlQueue {
    Empty,
    One(Utf8Bytes),
    Many(VecDeque<Utf8Bytes>),
}

impl ControlQueue {
    const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Many(q) => q.len(),
        }
    }

    fn push_back(&mut self, item: Utf8Bytes) {
        match std::mem::replace(self, Self::Empty) {
            Self::Empty => *self = Self::One(item),
            Self::One(first) => {
                let mut q = VecDeque::with_capacity(4);
                q.push_back(first);
                q.push_back(item);
                *self = Self::Many(q);
            }
            Self::Many(mut q) => {
                q.push_back(item);
                *self = Self::Many(q);
            }
        }
    }

    fn pop_front(&mut self) -> Option<Utf8Bytes> {
        match std::mem::replace(self, Self::Empty) {
            Self::Empty => None,
            Self::One(item) => Some(item),
            Self::Many(mut q) => {
                let item = q.pop_front();
                if q.len() == 1 {
                    *self = Self::One(q.pop_front().expect("len == 1"));
                } else if !q.is_empty() {
                    *self = Self::Many(q);
                }
                item
            }
        }
    }

    fn clear(&mut self) {
        *self = Self::Empty;
    }
}

/// Cold state held only while closing or answering a peer's close frame.
struct CloseState {
    frame: Option<CloseFrame>,
    timer: Option<Pin<Box<Sleep>>>,
    written: bool,
}

/// Mutually exclusive per-phase state (keeps cold init/hook/close fields out
/// of an idle `Phase::Ready` connection).
enum PhaseState {
    AwaitingInit(Option<Pin<Box<Sleep>>>),
    Initialising(Option<HookFuture>),
    Ready,
    Closing(Box<CloseState>),
}

/// Run one connection until the socket closes. `negotiated`: whether the
/// client offered `graphql-transport-ws` (if not, the connection is closed
/// with `4406` straight away).
pub(super) fn run<S, E>(
    config: Arc<Config>,
    parts: Option<Arc<Parts>>,
    socket: S,
    negotiated: bool,
) -> Connection<S, E>
where
    S: Stream<Item = Result<Message, E>> + Sink<Message> + Unpin + Send + 'static,
{
    let mut connection = Connection::new(config, parts, socket);
    if !negotiated {
        connection.close(CloseKind::SubprotocolNotAcceptable, None);
    } else if connection
        .config
        .shutdown
        .as_ref()
        .is_some_and(super::Shutdown::is_triggered)
    {
        connection.on(Event::Shutdown);
    }
    connection
}

pub(super) struct Connection<S, E> {
    socket: S,
    wake: Arc<ConnWake>,
    last_waker: Option<Waker>,
    config: Arc<Config>,
    parts: Option<Arc<Parts>>,
    phase: Phase,
    phase_state: PhaseState,
    keep_alive: Option<Box<Interval>>,
    shutdown: Option<Box<crate::shutdown::ShutdownWait>>,
    /// The data the init hook attached to every operation.
    data: RequestData,
    ops: OpTable,
    /// Control replies, written before operation frames.
    control: ControlQueue,
    /// Reusable slab for encoding operation frames without per-frame heap
    /// allocation; starts empty so idle connections allocate nothing.
    frame_buf: BytesMut,
    /// Largest frame written so far; packs with flags and avoids re-walking
    /// `json_size_hint` per frame.
    frame_hint: u32,
    needs_flush: bool,
    /// A keep-alive `ping` is in `control`, not written yet.
    ping_unsent: bool,
    _error: PhantomData<fn() -> E>,
}

impl<S, E> Future for Connection<S, E>
where
    S: Stream<Item = Result<Message, E>> + Sink<Message> + Unpin + Send + 'static,
{
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.get_mut().poll_conn(cx)
    }
}

impl<S, E> Connection<S, E>
where
    S: Stream<Item = Result<Message, E>> + Sink<Message> + Unpin + Send + 'static,
{
    fn new(config: Arc<Config>, parts: Option<Arc<Parts>>, socket: S) -> Self {
        let init_timer = Box::pin(tokio::time::sleep(config.init_timeout));
        let shutdown = config.shutdown.as_ref().map(|s| Box::new(s.wait()));
        Self {
            socket,
            wake: ConnWake::new(),
            last_waker: None,
            config,
            parts,
            phase: Phase::AwaitingInit,
            phase_state: PhaseState::AwaitingInit(Some(init_timer)),
            keep_alive: None,
            shutdown,
            data: RequestData::new(),
            ops: OpTable::Empty,
            control: ControlQueue::Empty,
            frame_buf: BytesMut::new(),
            frame_hint: 0,
            needs_flush: false,
            ping_unsent: false,
            _error: PhantomData,
        }
    }

    // -----------------------------------------------------------------------
    // The state machine.

    /// Apply `event` and carry out the actions that need nothing but the
    /// connection; return the action for the caller to finish the rest.
    fn on(&mut self, event: Event) -> Action {
        let (phase, action) = self.phase.on(event);
        self.phase = phase;
        match action {
            Action::Close(kind) => self.begin_close(kind, None),
            Action::Release => {
                self.cancel_all();
                self.phase_state = PhaseState::Ready;
            }
            Action::Answer => {
                // Nothing more is written (axum's WebSocket refuses writes
                // once it read a close frame); flushing sends the reply it
                // queued.
                self.cancel_all();
                self.control.clear();
                self.needs_flush = true;
                self.phase_state = PhaseState::Closing(Box::new(CloseState {
                    frame: None,
                    timer: Some(Box::pin(tokio::time::sleep(CLOSE_TIMEOUT))),
                    written: false,
                }));
            }
            _ => {}
        }
        action
    }

    /// Close with `kind` outside the table (`4406` before the connection
    /// started), or with a reason the table leaves to the driver.
    fn close(&mut self, kind: CloseKind, reason: Option<String>) {
        if kind == CloseKind::SubprotocolNotAcceptable {
            self.phase = Phase::Closing(kind);
        }
        self.begin_close(kind, reason);
    }

    fn begin_close(&mut self, kind: CloseKind, reason: Option<String>) {
        self.cancel_all();
        let reason = reason
            .or_else(|| kind.reason().map(str::to_owned))
            .unwrap_or_default();
        self.phase_state = PhaseState::Closing(Box::new(CloseState {
            frame: Some(CloseFrame {
                code: kind.code(),
                reason: Utf8Bytes::from(truncate_reason(reason)),
            }),
            timer: Some(Box::pin(tokio::time::sleep(CLOSE_TIMEOUT))),
            written: false,
        }));
    }

    fn set_close_frame(&mut self, code: u16, reason: String) {
        if let PhaseState::Closing(state) = &mut self.phase_state {
            state.frame = Some(CloseFrame {
                code,
                reason: Utf8Bytes::from(truncate_reason(reason)),
            });
        }
    }

    /// Cancel every operation (dropping its response stream) and every
    /// timer and hook.
    fn cancel_all(&mut self) {
        self.ops.clear(&self.wake);
        self.keep_alive = None;
        self.shutdown = None;
        self.parts = None;
    }

    // -----------------------------------------------------------------------
    // Polling.

    fn poll_conn(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if !self
            .last_waker
            .as_ref()
            .is_some_and(|w| w.will_wake(cx.waker()))
        {
            let waker = cx.waker().clone();
            self.wake.set_task(waker.clone());
            self.last_waker = Some(waker);
        }
        let mut budget = BUDGET;
        let mut hit_budget = false;
        while budget > 0 {
            if self.phase == Phase::Closed {
                return Poll::Ready(());
            }
            let mut progress = self.poll_signals(cx);
            while budget > 0
                && self.phase.is_open()
                && self.control.len() < CONTROL_LIMIT
                && self.wake.readable.swap(false, Ordering::AcqRel)
            {
                let read_waker = Waker::from(Arc::clone(&self.wake));
                let mut read_cx = Context::from_waker(&read_waker);
                match Pin::new(&mut self.socket).poll_next(&mut read_cx) {
                    Poll::Ready(Some(Ok(message))) => {
                        self.wake.readable.store(true, Ordering::Release);
                        self.on_message(&message);
                        budget -= 1;
                        progress = true;
                    }
                    Poll::Ready(Some(Err(_)) | None) => {
                        self.on(Event::PeerClosed);
                        progress = true;
                        break;
                    }
                    Poll::Pending => break,
                }
            }
            if self.phase != Phase::Closed {
                let (wrote, yielded) = self.poll_write(cx, &mut budget);
                progress |= wrote;
                if yielded {
                    hit_budget = true;
                    break;
                }
            }
            if !progress {
                return Poll::Pending;
            }
        }
        if self.phase == Phase::Closed {
            return Poll::Ready(());
        }
        if hit_budget || budget == 0 {
            // Yield to other tasks; there is more work to do (unless the
            // socket's write side is backpressured and no reads are waiting).
            let read_pending = self.phase.is_open()
                && self.control.len() < CONTROL_LIMIT
                && self.wake.readable.load(Ordering::Acquire);
            if !self.needs_flush || read_pending {
                cx.waker().wake_by_ref();
            }
        }
        Poll::Pending
    }

    /// Shutdown, timers and the init hook.
    fn poll_signals(&mut self, cx: &mut Context<'_>) -> bool {
        let mut progress = false;
        if let Some(shutdown) = &mut self.shutdown
            && Pin::new(&mut **shutdown).poll(cx).is_ready()
        {
            self.shutdown = None;
            if self.phase.is_open() {
                self.on(Event::Shutdown);
            }
            progress = true;
        }
        match (&self.phase, &mut self.phase_state) {
            (Phase::AwaitingInit, PhaseState::AwaitingInit(timer)) => {
                if timer
                    .as_mut()
                    .is_some_and(|t| t.as_mut().poll(cx).is_ready())
                {
                    *timer = None;
                    self.on(Event::InitTimeout);
                    progress = true;
                }
            }
            (Phase::Initialising, PhaseState::Initialising(hook)) => {
                if let Some(fut) = hook.as_mut()
                    && let Poll::Ready(outcome) = fut.as_mut().poll(cx)
                {
                    *hook = None;
                    self.on_hook(outcome);
                    progress = true;
                }
            }
            (Phase::Closing(_) | Phase::Answering, PhaseState::Closing(state)) => {
                if state
                    .timer
                    .as_mut()
                    .is_some_and(|t| t.as_mut().poll(cx).is_ready())
                {
                    // The peer does not take our close frame: give up on it.
                    state.timer = None;
                    self.on(Event::CloseSent);
                    progress = true;
                }
            }
            _ => {}
        }
        if self.phase == Phase::Ready
            && let Some(keep_alive) = &mut self.keep_alive
            && keep_alive.poll_tick(cx).is_ready()
        {
            let event = Event::KeepAlive {
                ping_unsent: self.ping_unsent,
            };
            if self.on(event) == Action::Ping {
                self.control.push_back(message::ping());
                self.ping_unsent = true;
            }
            progress = true;
        }
        progress
    }

    /// Send `message` on the socket once ready. Returns `Poll::Pending` when
    /// the socket is backpressured, `Poll::Ready(Ok(()))` once sent, or
    /// `Poll::Ready(Err(()))` after transitioning on socket failure.
    fn try_send(
        &mut self,
        cx: &mut Context<'_>,
        message: impl FnOnce(&mut Self) -> Message,
    ) -> Poll<Result<(), ()>> {
        match Pin::new(&mut self.socket).poll_ready(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(_)) => {
                self.socket_failed();
                return Poll::Ready(Err(()));
            }
            Poll::Ready(Ok(())) => {}
        }
        let message = message(self);
        if Pin::new(&mut self.socket).start_send(message).is_err() {
            self.socket_failed();
            return Poll::Ready(Err(()));
        }
        self.needs_flush = true;
        Poll::Ready(Ok(()))
    }

    /// Write what is queued: control replies, then ready operation frames
    /// (pulled only once the socket is ready), then (when closing) the close
    /// frame; flush when idle or when `budget` is exhausted. Returns
    /// `(made_progress, hit_budget)`.
    fn poll_write(&mut self, cx: &mut Context<'_>, budget: &mut usize) -> (bool, bool) {
        if self.phase == Phase::Answering {
            // Only the socket's reply to the peer's close frame goes out.
            return match Pin::new(&mut self.socket).poll_flush(cx) {
                Poll::Ready(_) => {
                    self.on(Event::CloseSent);
                    (true, false)
                }
                Poll::Pending => (false, false),
            };
        }
        let mut progress = false;
        let mut hit_budget = false;

        while *budget > 0 {
            if !self.control.is_empty() {
                match self.try_send(cx, |this| {
                    let text = this.control.pop_front().expect("checked non-empty");
                    if this.ping_unsent && text.as_str() == message::PING {
                        this.ping_unsent = false;
                    }
                    Message::Text(text)
                }) {
                    Poll::Pending => break,
                    Poll::Ready(Err(())) => return (true, false),
                    Poll::Ready(Ok(())) => {
                        *budget -= 1;
                        progress = true;
                        continue;
                    }
                }
            }
            if matches!(self.phase, Phase::Closing(_)) {
                let has_close = matches!(
                    &self.phase_state,
                    PhaseState::Closing(s) if s.frame.is_some() && !s.written
                );
                if has_close {
                    match self.try_send(cx, |this| {
                        let PhaseState::Closing(state) = &mut this.phase_state else {
                            unreachable!();
                        };
                        state.written = true;
                        Message::Close(state.frame.take())
                    }) {
                        Poll::Pending => break,
                        Poll::Ready(Err(())) => return (true, false),
                        Poll::Ready(Ok(())) => {
                            *budget -= 1;
                            progress = true;
                        }
                    }
                }
                break;
            }
            if self.phase != Phase::Ready || self.ops.is_empty() {
                break;
            }
            if let OpTable::Many(multi) = &mut self.ops {
                self.wake.drain_ready(&mut multi.local_ready);
                if multi.local_ready.is_empty() {
                    break;
                }
            }
            match Pin::new(&mut self.socket).poll_ready(cx) {
                Poll::Pending => break,
                Poll::Ready(Err(_)) => return (self.socket_failed(), false),
                Poll::Ready(Ok(())) => {}
            }
            let Some(text) = self.poll_next_op(cx) else {
                break;
            };
            if Pin::new(&mut self.socket)
                .start_send(Message::Text(text))
                .is_err()
            {
                return (self.socket_failed(), false);
            }
            self.needs_flush = true;
            *budget -= 1;
            progress = true;
            if *budget == 0 {
                hit_budget = true;
                break;
            }
            // Notice incoming client messages (`complete`, `ping`, `close`)
            // promptly even during a burst of outbound frames.
            if self.control.len() < CONTROL_LIMIT && self.wake.readable.load(Ordering::Acquire) {
                break;
            }
        }

        if self.needs_flush {
            progress |= self.flush_socket(cx);
        }
        (progress, hit_budget)
    }

    fn flush_socket(&mut self, cx: &mut Context<'_>) -> bool {
        match Pin::new(&mut self.socket).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                self.needs_flush = false;
                let close_written =
                    matches!(&self.phase_state, PhaseState::Closing(s) if s.written);
                if close_written && matches!(self.phase, Phase::Closing(_)) {
                    self.on(Event::CloseSent);
                }
                true
            }
            Poll::Ready(Err(_)) => self.socket_failed(),
            Poll::Pending => false,
        }
    }

    /// Poll ready operations until one yields a frame or none are ready.
    /// Applies `op_transition` at the moment the frame is produced.
    fn poll_next_op(&mut self, cx: &mut Context<'_>) -> Option<Utf8Bytes> {
        match &mut self.ops {
            OpTable::Empty => None,
            OpTable::One(op) => {
                debug_assert!(op.stage.may_send());
                match op.poll(cx, &mut self.frame_buf, &mut self.frame_hint) {
                    OpOutput::Next(text) => {
                        op.stage = op.stage.on(OpEvent::Next);
                        Some(text)
                    }
                    OpOutput::Complete(text) => {
                        op.stage = op.stage.on(OpEvent::Complete);
                        self.ops = OpTable::Empty;
                        Some(text)
                    }
                    OpOutput::Error(text) => {
                        op.stage = op.stage.on(OpEvent::Error);
                        self.ops = OpTable::Empty;
                        Some(text)
                    }
                    OpOutput::Pending => None,
                }
            }
            OpTable::Many(multi) => {
                let mut finished = false;
                let out = loop {
                    let Some(slot) = multi.local_ready.pop_front() else {
                        self.wake.drain_ready(&mut multi.local_ready);
                        if multi.local_ready.is_empty() {
                            break None;
                        }
                        continue;
                    };
                    let Some(op) = multi.slots.get_mut(slot).and_then(Option::as_mut) else {
                        continue;
                    };
                    debug_assert!(op.stage.may_send());
                    let waker_arc = Arc::clone(op.waker.as_ref().expect("multi-op slot has waker"));
                    // Clear `queued` BEFORE polling so any wakeup arriving
                    // during `op.poll` re-enqueues this slot.
                    waker_arc.queued.store(false, Ordering::SeqCst);
                    let op_waker = Waker::from(Arc::clone(&waker_arc));
                    let mut op_cx = Context::from_waker(&op_waker);
                    match op.poll(&mut op_cx, &mut self.frame_buf, &mut self.frame_hint) {
                        OpOutput::Next(text) => {
                            op.stage = op.stage.on(OpEvent::Next);
                            // Round-robin: move this slot to the back of the
                            // ready queue so other ready operations get a turn.
                            waker_arc.enqueue_local(&mut multi.local_ready);
                            break Some(text);
                        }
                        OpOutput::Complete(text) => {
                            op.stage = op.stage.on(OpEvent::Complete);
                            multi.remove_slot(slot);
                            finished = true;
                            break Some(text);
                        }
                        OpOutput::Error(text) => {
                            op.stage = op.stage.on(OpEvent::Error);
                            multi.remove_slot(slot);
                            finished = true;
                            break Some(text);
                        }
                        OpOutput::Pending => {}
                    }
                };
                if finished {
                    self.ops.collapse_if_small(&self.wake);
                }
                out
            }
        }
    }

    /// The socket failed while writing: the peer is gone (or, when
    /// closing, our close frame cannot go out).
    fn socket_failed(&mut self) -> bool {
        let event = if self.phase.is_open() {
            Event::PeerClosed
        } else {
            Event::CloseSent
        };
        if self.phase != Phase::Closed {
            self.on(event);
        }
        true
    }

    // -----------------------------------------------------------------------
    // Incoming messages.

    fn on_message(&mut self, message: &Message) {
        let bytes = match message {
            Message::Text(text) => text.as_bytes(),
            Message::Binary(bytes) => bytes,
            // WebSocket-level pings are answered by the socket itself.
            Message::Ping(_) | Message::Pong(_) => return,
            Message::Close(_) => {
                self.on(Event::CloseReceived);
                return;
            }
        };
        if bytes.len() > self.config.max_message_size {
            self.on(Event::TooLarge);
            return;
        }
        match message::decode(bytes) {
            Err(Invalid(reason)) => {
                if self.on(Event::Invalid) == Action::Close(CloseKind::BadRequest) {
                    self.set_close_frame(CloseKind::BadRequest.code(), reason);
                }
            }
            Ok(ClientMessage::ConnectionInit(payload)) => {
                if self.on(Event::Init) == Action::RunHook {
                    // The init timeout is over (PROTOCOL.md "ConnectionInit").
                    self.phase_state = PhaseState::Initialising(None);
                    self.run_hook(payload);
                }
            }
            Ok(ClientMessage::Ping(payload)) => {
                if self.on(Event::Ping) == Action::Pong {
                    self.control.push_back(message::pong(payload.as_ref()));
                }
            }
            Ok(ClientMessage::Pong) => {
                self.on(Event::Pong);
            }
            Ok(ClientMessage::Subscribe { id, params }) => self.on_subscribe(id, params),
            Ok(ClientMessage::Complete { id }) => {
                if self.on(Event::Complete) == Action::Cancel
                    && let Some(operation) = self.ops.remove_by_id(id.as_ref(), &self.wake)
                {
                    let _ = operation.stage.on(OpEvent::ClientComplete);
                }
            }
        }
    }

    fn on_subscribe(&mut self, id: Arc<str>, params: Params) {
        let event = Event::Subscribe {
            duplicate: self.ops.contains_id(&id),
            at_limit: self.ops.len() >= self.config.max_operations,
        };
        match self.on(event) {
            Action::Start => self.start(id, params),
            Action::Refuse => {
                let error = GraphQLError::new(format!(
                    "Too many operations on this connection (the limit is {})",
                    self.config.max_operations
                ));
                self.control
                    .push_back(OperationFrames::new(&id).error(&[error]));
            }
            Action::Close(CloseKind::SubscriberExists) => {
                self.set_close_frame(
                    CloseKind::SubscriberExists.code(),
                    format!("Subscriber for {id} already exists"),
                );
            }
            _ => {}
        }
    }

    fn run_hook(&mut self, payload: Option<OrderedMap<String, Value>>) {
        match &self.config.init {
            None => self.on_hook(HookOutcome::Accepted(ConnectionData::default())),
            Some(InitHook::Sync(hook)) => {
                let init = ConnectionInit {
                    parts: Arc::clone(self.parts.as_ref().expect("parts kept for init hook")),
                    payload,
                };
                let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| hook(&init)))
                    .map_or(HookOutcome::Panicked, outcome_of);
                self.on_hook(outcome);
            }
            Some(InitHook::Async(hook)) => {
                let init = ConnectionInit {
                    parts: Arc::clone(self.parts.as_ref().expect("parts kept for init hook")),
                    payload,
                };
                let hook = Arc::clone(hook);
                self.phase_state = PhaseState::Initialising(Some(Box::pin(async move {
                    // The hook itself may panic before returning its future.
                    let Ok(future) = std::panic::catch_unwind(AssertUnwindSafe(|| hook(init)))
                    else {
                        return HookOutcome::Panicked;
                    };
                    CatchUnwind(future)
                        .await
                        .map_or(HookOutcome::Panicked, outcome_of)
                })));
            }
        }
    }

    fn on_hook(&mut self, outcome: HookOutcome) {
        match outcome {
            HookOutcome::Accepted(ConnectionData { data, ack }) => {
                if self.on(Event::HookAccepted) == Action::Ack {
                    self.phase_state = PhaseState::Ready;
                    if self.config.context.is_none() {
                        // No per-operation context hook: release upgrade parts now.
                        self.parts = None;
                    }
                    self.data = data;
                    self.control
                        .push_back(message::connection_ack(ack.as_ref()));
                    if let Some(period) = self.config.keep_alive {
                        let mut interval =
                            tokio::time::interval_at(Instant::now() + period, period);
                        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
                        self.keep_alive = Some(Box::new(interval));
                    }
                }
            }
            HookOutcome::Rejected(rejected) => {
                if self.on(Event::HookRejected) == Action::Close(CloseKind::Forbidden) {
                    self.set_close_frame(CloseKind::Forbidden.code(), rejected.reason);
                }
            }
            HookOutcome::Panicked => {
                self.on(Event::HookPanicked);
            }
        }
    }

    /// Register the operation in this connection's slot table.
    fn start(&mut self, id: Arc<str>, params: Params) {
        let mut request = params.into_request();
        request.data = self.data.clone();
        let state = if let Some(hook) = &self.config.context {
            let parts = self.parts.as_ref().expect("parts kept for context hook");
            match std::panic::catch_unwind(AssertUnwindSafe(|| hook(parts, request))) {
                Ok(Ok(hooked)) => self.subscribe(hooked),
                Ok(Err(mut errors)) => {
                    if errors.is_empty() {
                        errors.push(GraphQLError::new("The operation was refused"));
                    }
                    OpState::ImmediateError(errors)
                }
                Err(_) => OpState::ImmediateError(vec![GraphQLError::new("Internal server error")]),
            }
        } else {
            self.subscribe(request)
        };
        self.ops.insert(id, state, &self.wake);
    }

    /// Subscribe `request` (after the context hook): a persisted request
    /// the server cannot resolve is answered with
    /// `PERSISTED_QUERY_NOT_SUPPORTED`, as over HTTP
    /// (`params::unsupported_persisted`).
    fn subscribe(&self, mut request: Request) -> OpState {
        if crate::params::unsupported_persisted(&request, &self.config.server) {
            return OpState::ImmediateError(persisted_query_not_supported_response().errors);
        }
        if request.timer.is_none()
            && self.config.server.timer().is_none()
            && (request.timeout.is_some()
                || request.deadline.is_some()
                || self.config.server.timeout().is_some())
        {
            request.timer = crate::timer::transport_timer();
        }
        let server = self.config.server.clone();
        OpState::Subscribing(Box::pin(async move { server.subscribe(request).await }))
    }
}

fn outcome_of(result: Result<ConnectionData, ConnectionRejected>) -> HookOutcome {
    match result {
        Ok(data) => HookOutcome::Accepted(data),
        Err(rejected) => HookOutcome::Rejected(rejected),
    }
}

/// A close reason fits in a control frame: at most 123 bytes (RFC 6455
/// §5.5), cut at a character boundary.
fn truncate_reason(mut reason: String) -> String {
    const MAX: usize = 123;
    if reason.len() > MAX {
        let mut end = MAX;
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        reason.truncate(end);
    }
    reason
}

/// Catch a panic out of `poll` (`futures`' `catch_unwind`, without the
/// dependency).
struct CatchUnwind<F: ?Sized>(Pin<Box<F>>);

impl<F: Future + ?Sized> Future for CatchUnwind<F> {
    type Output = Result<F::Output, ()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = self.0.as_mut();
        match std::panic::catch_unwind(AssertUnwindSafe(|| inner.poll(cx))) {
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(_) => Poll::Ready(Err(())),
        }
    }
}

#[cfg(test)]
mod tests {
    //! The invariants of `spec/WsOpTable.tla`, checked on the real
    //! `OpTable` / `MultiOps` / `OpWaker` along a long pseudo-random walk
    //! that crosses `ID_INDEX_THRESHOLD` both ways, collapses to one
    //! operation and grows again, reuses freed slots and fires stale wakers
    //! (the model checks the same with a threshold of 2).
    use super::*;

    /// `Accounting`, `FreeListExact`, `IndexConsistent`, `QueuedHasEntry`.
    fn check(table: &OpTable, wake: &ConnWake, live: &[Arc<str>]) {
        assert_eq!(table.len(), live.len());
        for id in live {
            assert!(table.contains_id(id), "{id} lost");
        }
        match table {
            OpTable::Empty => assert_eq!(live, &[] as &[Arc<str>]),
            OpTable::One(op) => assert_eq!(live, [Arc::clone(&op.id)]),
            OpTable::Many(multi) => {
                assert!(multi.active >= 2);
                let occupied: Vec<usize> = (0..multi.slots.len())
                    .filter(|&k| multi.slots[k].is_some())
                    .collect();
                assert_eq!(occupied.len(), multi.active);
                let mut free = multi.free.clone();
                free.sort_unstable();
                let vacant: Vec<usize> = (0..multi.slots.len())
                    .filter(|&k| multi.slots[k].is_none())
                    .collect();
                assert_eq!(free, vacant, "free list is exactly the vacant slots");
                if let Some(index) = &multi.id_index {
                    assert_eq!(index.len(), multi.active);
                    for (id, &slot) in index {
                        assert_eq!(multi.slots[slot].as_ref().map(|op| &op.id), Some(id));
                    }
                }
                let shared = wake
                    .ready_ops
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                for &k in &occupied {
                    let waker = multi.slots[k].as_ref().unwrap().waker.as_ref().unwrap();
                    assert_eq!(waker.slot, k);
                    if waker.queued.load(Ordering::SeqCst) {
                        assert!(
                            multi.local_ready.contains(&k) || shared.contains(&k),
                            "slot {k} is queued but in no queue: its wake-ups are lost"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn op_table_walk_keeps_the_model_invariants() {
        let wake = ConnWake::new();
        let mut table = OpTable::Empty;
        let mut live: Vec<Arc<str>> = Vec::new();
        let mut stale: Vec<Arc<OpWaker>> = Vec::new();
        let mut crossed = (false, false, false);
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % (n as u64)).unwrap()
        };
        for _ in 0..200_000 {
            match next(6) {
                // subscribe (more often than complete, so the table grows
                // past the threshold before it shrinks).
                0 | 1 => {
                    let id: Arc<str> = Arc::from(next(14).to_string());
                    if !table.contains_id(&id) && table.len() < 12 {
                        table.insert(Arc::clone(&id), OpState::ImmediateError(Vec::new()), &wake);
                        live.push(id);
                    }
                }
                // client complete (remove_by_id), keeping its waker as stale.
                2 => {
                    if !live.is_empty() {
                        let id = live.remove(next(live.len()));
                        let op = table.remove_by_id(&id, &wake).expect("live id");
                        stale.extend(op.waker.clone());
                    }
                }
                // the operation's last frame (poll_next_op's removal).
                3 => {
                    if let OpTable::Many(multi) = &mut table {
                        let occupied: Vec<usize> = (0..multi.slots.len())
                            .filter(|&k| multi.slots[k].is_some())
                            .collect();
                        let k = occupied[next(occupied.len())];
                        let op = multi.remove_slot(k).unwrap();
                        live.retain(|id| *id != op.id);
                        stale.extend(op.waker.clone());
                        table.collapse_if_small(&wake);
                    }
                }
                // a source fires its waker, or a stale one fires.
                4 => {
                    if let OpTable::Many(multi) = &table
                        && next(2) == 0
                    {
                        let occupied: Vec<usize> = (0..multi.slots.len())
                            .filter(|&k| multi.slots[k].is_some())
                            .collect();
                        let k = occupied[next(occupied.len())];
                        let waker = multi.slots[k].as_ref().unwrap().waker.as_ref().unwrap();
                        Waker::from(Arc::clone(waker)).wake_by_ref();
                    } else if !stale.is_empty() {
                        Waker::from(stale.swap_remove(next(stale.len()))).wake_by_ref();
                    }
                }
                // the task pops one entry and polls it (Pending): what
                // poll_next_op does before `op.poll`.
                _ => {
                    if let OpTable::Many(multi) = &mut table {
                        wake.drain_ready(&mut multi.local_ready);
                        if let Some(k) = multi.local_ready.pop_front()
                            && let Some(op) = multi.slots.get(k).and_then(Option::as_ref)
                        {
                            let waker = op.waker.as_ref().unwrap();
                            waker.queued.store(false, Ordering::SeqCst);
                        }
                    }
                }
            }
            if let OpTable::Many(multi) = &table {
                crossed.0 |= multi.id_index.is_some();
                crossed.1 |= multi.id_index.is_some() && multi.active <= ID_INDEX_THRESHOLD;
            }
            crossed.2 |= crossed.0 && matches!(table, OpTable::One(_));
            check(&table, &wake, &live);
        }
        assert_eq!(
            crossed,
            (true, true, true),
            "the walk covers the threshold both ways"
        );
    }

    /// P-1: operations dropped with a source that panics in `Drop`, one by
    /// a client `complete` and two at once by a close, and the connection
    /// goes on (`impl Drop for OpSlot`). Before the fix the first drop
    /// unwound out of `remove_by_id` and two in one `clear` aborted the
    /// process.
    #[test]
    fn dropping_operations_contains_panicking_sources() {
        struct Boom;
        impl Drop for Boom {
            fn drop(&mut self) {
                panic!("boom");
            }
        }
        let wake = ConnWake::new();
        let mut table = OpTable::Empty;
        for id in ["a", "b", "c"] {
            let boom = Boom;
            let state = OpState::Subscribing(Box::pin(async move {
                let _boom = boom;
                std::future::pending().await
            }));
            table.insert(Arc::from(id), state, &wake);
        }
        drop(table.remove_by_id("b", &wake));
        table.clear(&wake);
        assert!(table.is_empty());
    }
}
