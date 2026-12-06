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
use std::future::{Future, poll_fn};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use artemis_core::{GraphQLError, OrderedMap, RequestData, Value};
use artemis_server::{Response as GraphQLResponse, ResponseStream};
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
    fn poll(&mut self, cx: &mut Context<'_>, frame_buf: &mut BytesMut) -> OpOutput {
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| self.poll_inner(cx, frame_buf)));
        if let Ok(output) = result {
            output
        } else {
            // Drop the panicked future/stream before building the error.
            self.state = OpState::ImmediateError(Vec::new());
            OpOutput::Error(
                self.frames
                    .error(&[GraphQLError::new("Internal server error")]),
            )
        }
    }

    fn poll_inner(&mut self, cx: &mut Context<'_>, frame_buf: &mut BytesMut) -> OpOutput {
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
                OpOutput::Next(self.frames.next_into(&response, frame_buf))
            }
            Poll::Ready(None) => OpOutput::Complete(self.frames.complete_into(frame_buf)),
            Poll::Pending => OpOutput::Pending,
        }
    }
}

/// Active operations on a connection: compact slot storage, zero-allocation
/// single-operation fast path, and a lazy `id -> slot` index above
/// [`ID_INDEX_THRESHOLD`].
struct OpTable {
    slots: Vec<Option<OpSlot>>,
    free: Vec<usize>,
    active: usize,
    /// When `active == 1`, the sole live slot index.
    single: Option<usize>,
    id_index: Option<HashMap<Arc<str>, usize>>,
    local_ready: VecDeque<usize>,
}

impl OpTable {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            active: 0,
            single: None,
            id_index: None,
            local_ready: VecDeque::new(),
        }
    }

    const fn len(&self) -> usize {
        self.active
    }

    const fn is_empty(&self) -> bool {
        self.active == 0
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

    fn insert(&mut self, id: Arc<str>, state: OpState, wake: &Arc<ConnWake>) {
        let frames = OperationFrames::new(&id);
        let slot = if let Some(free) = self.free.pop() {
            free
        } else {
            let idx = self.slots.len();
            self.slots.push(None);
            idx
        };
        self.active += 1;

        let waker = if self.active == 1 {
            self.single = Some(slot);
            None
        } else {
            if self.active == 2
                && let Some(prev) = self.single.take()
                && let Some(prev_op) = self.slots[prev].as_mut()
            {
                // The existing single op may have been polled with the
                // connection's raw waker; ensure it has an `OpWaker` and
                // re-poll it so its stream registers the per-slot waker.
                let prev_waker = prev_op
                    .waker
                    .get_or_insert_with(|| OpWaker::new(prev, Arc::clone(wake)));
                prev_waker.enqueue_local(&mut self.local_ready);
            }
            let w = OpWaker::new(slot, Arc::clone(wake));
            w.enqueue_local(&mut self.local_ready);
            Some(w)
        };

        self.slots[slot] = Some(OpSlot {
            id: Arc::clone(&id),
            frames,
            stage: OpStage::Registered,
            state,
            waker,
        });

        if let Some(index) = &mut self.id_index {
            index.insert(id, slot);
        } else if self.active > ID_INDEX_THRESHOLD {
            let mut map = HashMap::with_capacity(self.active * 2);
            for (idx, entry) in self.slots.iter().enumerate() {
                if let Some(op) = entry {
                    map.insert(Arc::clone(&op.id), idx);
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
        if self.active == 0 {
            self.single = None;
            self.local_ready.clear();
        } else if self.active == 1 {
            self.single = self.slots.iter().position(Option::is_some);
            self.local_ready.clear();
        }
        Some(op)
    }

    fn clear(&mut self, wake: &ConnWake) {
        for op in self.slots.drain(..).flatten() {
            let _ = op.stage.on(OpEvent::ConnectionClosed);
        }
        self.free.clear();
        self.active = 0;
        self.single = None;
        self.id_index = None;
        self.local_ready.clear();
        wake.clear_ready();
    }
}

/// Run one connection until the socket closes. `negotiated`: whether the
/// client offered `graphql-transport-ws` (if not, the connection is closed
/// with `4406` straight away).
pub(super) async fn run<S, E>(config: Arc<Config>, parts: Arc<Parts>, socket: S, negotiated: bool)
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
    poll_fn(|cx| connection.poll(cx)).await;
}

struct Connection<S> {
    socket: S,
    wake: Arc<ConnWake>,
    last_waker: Option<Waker>,
    config: Arc<Config>,
    parts: Arc<Parts>,
    phase: Phase,
    init_timer: Option<Pin<Box<Sleep>>>,
    keep_alive: Option<Box<Interval>>,
    shutdown: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    hook: Option<HookFuture>,
    /// The data the init hook attached to every operation.
    data: RequestData,
    ops: OpTable,
    /// Control replies, written before operation frames.
    control: VecDeque<Utf8Bytes>,
    /// Reusable slab for encoding operation frames without per-frame heap
    /// allocation; starts empty so idle connections allocate nothing.
    frame_buf: BytesMut,
    /// The close frame to write once `control` is out.
    close: Option<CloseFrame>,
    close_timer: Option<Pin<Box<Sleep>>>,
    close_written: bool,
    needs_flush: bool,
    /// A keep-alive `ping` is in `control`, not written yet.
    ping_unsent: bool,
}

impl<S, E> Connection<S>
where
    S: Stream<Item = Result<Message, E>> + Sink<Message> + Unpin + Send + 'static,
{
    fn new(config: Arc<Config>, parts: Arc<Parts>, socket: S) -> Self {
        Self {
            socket,
            wake: ConnWake::new(),
            last_waker: None,
            init_timer: Some(Box::pin(tokio::time::sleep(config.init_timeout))),
            shutdown: config.shutdown.as_ref().map(super::Shutdown::wait),
            config,
            parts,
            phase: Phase::AwaitingInit,
            keep_alive: None,
            hook: None,
            data: RequestData::new(),
            ops: OpTable::new(),
            control: VecDeque::new(),
            frame_buf: BytesMut::new(),
            close: None,
            close_timer: None,
            close_written: false,
            needs_flush: false,
            ping_unsent: false,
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
            Action::Release => self.cancel_all(),
            Action::Answer => {
                // Nothing more is written (axum's WebSocket refuses writes
                // once it read a close frame); flushing sends the reply it
                // queued.
                self.cancel_all();
                self.control.clear();
                self.close = None;
                self.needs_flush = true;
                self.close_timer = Some(Box::pin(tokio::time::sleep(CLOSE_TIMEOUT)));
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
        self.close = Some(CloseFrame {
            code: kind.code(),
            reason: Utf8Bytes::from(truncate_reason(reason)),
        });
        self.close_timer = Some(Box::pin(tokio::time::sleep(CLOSE_TIMEOUT)));
    }

    /// Cancel every operation (dropping its response stream) and every
    /// timer and hook.
    fn cancel_all(&mut self) {
        self.ops.clear(&self.wake);
        self.init_timer = None;
        self.keep_alive = None;
        self.hook = None;
        self.shutdown = None;
    }

    // -----------------------------------------------------------------------
    // Polling.

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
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
            && shutdown.as_mut().poll(cx).is_ready()
        {
            self.shutdown = None;
            if self.phase.is_open() {
                self.on(Event::Shutdown);
            }
            progress = true;
        }
        if self.phase == Phase::AwaitingInit
            && let Some(timer) = &mut self.init_timer
            && timer.as_mut().poll(cx).is_ready()
        {
            self.init_timer = None;
            self.on(Event::InitTimeout);
            progress = true;
        }
        if self.phase == Phase::Initialising
            && let Some(hook) = &mut self.hook
            && let Poll::Ready(outcome) = hook.as_mut().poll(cx)
        {
            self.hook = None;
            self.on_hook(outcome);
            progress = true;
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
        if matches!(self.phase, Phase::Closing(_) | Phase::Answering)
            && let Some(timer) = &mut self.close_timer
            && timer.as_mut().poll(cx).is_ready()
        {
            // The peer does not take our close frame: give up on it.
            self.close_timer = None;
            self.on(Event::CloseSent);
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
                if self.close.is_some() && !self.close_written {
                    match self.try_send(cx, |this| {
                        this.close_written = true;
                        Message::Close(this.close.take())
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
            if self.ops.len() > 1 {
                self.wake.drain_ready(&mut self.ops.local_ready);
                if self.ops.local_ready.is_empty() {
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
            match Pin::new(&mut self.socket).poll_flush(cx) {
                Poll::Ready(Ok(())) => {
                    self.needs_flush = false;
                    if self.close_written && matches!(self.phase, Phase::Closing(_)) {
                        self.on(Event::CloseSent);
                    }
                    progress = true;
                }
                Poll::Ready(Err(_)) => return (self.socket_failed(), false),
                Poll::Pending => {}
            }
        }
        (progress, hit_budget)
    }

    /// Poll ready operations until one yields a frame or none are ready.
    /// Applies `op_transition` at the moment the frame is produced.
    fn poll_next_op(&mut self, cx: &mut Context<'_>) -> Option<Utf8Bytes> {
        if let Some(slot) = self.ops.single {
            let op = self.ops.slots[slot].as_mut()?;
            debug_assert!(op.stage.may_send());
            return match op.poll(cx, &mut self.frame_buf) {
                OpOutput::Next(text) => {
                    op.stage = op.stage.on(OpEvent::Next);
                    Some(text)
                }
                OpOutput::Complete(text) => {
                    op.stage = op.stage.on(OpEvent::Complete);
                    self.ops.remove_slot(slot);
                    Some(text)
                }
                OpOutput::Error(text) => {
                    op.stage = op.stage.on(OpEvent::Error);
                    self.ops.remove_slot(slot);
                    Some(text)
                }
                OpOutput::Pending => None,
            };
        }

        loop {
            let Some(slot) = self.ops.local_ready.pop_front() else {
                self.wake.drain_ready(&mut self.ops.local_ready);
                if self.ops.local_ready.is_empty() {
                    return None;
                }
                continue;
            };
            let Some(op) = self.ops.slots.get_mut(slot).and_then(Option::as_mut) else {
                continue;
            };
            debug_assert!(op.stage.may_send());
            let waker_arc = Arc::clone(op.waker.as_ref().expect("multi-op slot has waker"));
            // Clear `queued` BEFORE polling so any wakeup arriving during
            // `op.poll` re-enqueues this slot.
            waker_arc.queued.store(false, Ordering::SeqCst);
            let op_waker = Waker::from(Arc::clone(&waker_arc));
            let mut op_cx = Context::from_waker(&op_waker);
            match op.poll(&mut op_cx, &mut self.frame_buf) {
                OpOutput::Next(text) => {
                    op.stage = op.stage.on(OpEvent::Next);
                    // Round-robin: move this slot to the back of the ready
                    // queue so other ready operations get a turn first.
                    waker_arc.enqueue_local(&mut self.ops.local_ready);
                    return Some(text);
                }
                OpOutput::Complete(text) => {
                    op.stage = op.stage.on(OpEvent::Complete);
                    self.ops.remove_slot(slot);
                    return Some(text);
                }
                OpOutput::Error(text) => {
                    op.stage = op.stage.on(OpEvent::Error);
                    self.ops.remove_slot(slot);
                    return Some(text);
                }
                OpOutput::Pending => {}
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
                    self.close = Some(CloseFrame {
                        code: CloseKind::BadRequest.code(),
                        reason: Utf8Bytes::from(truncate_reason(reason)),
                    });
                }
            }
            Ok(ClientMessage::ConnectionInit(payload)) => {
                if self.on(Event::Init) == Action::RunHook {
                    // The init timeout is over (PROTOCOL.md "ConnectionInit").
                    self.init_timer = None;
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
                    && let Some(operation) = self.ops.remove_by_id(id.as_str())
                {
                    let _ = operation.stage.on(OpEvent::ClientComplete);
                }
            }
        }
    }

    fn on_subscribe(&mut self, id: String, params: Params) {
        let event = Event::Subscribe {
            duplicate: self.ops.contains_id(id.as_str()),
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
                self.close = Some(CloseFrame {
                    code: CloseKind::SubscriberExists.code(),
                    reason: Utf8Bytes::from(truncate_reason(format!(
                        "Subscriber for {id} already exists"
                    ))),
                });
            }
            _ => {}
        }
    }

    fn run_hook(&mut self, payload: Option<OrderedMap<String, Value>>) {
        let init = ConnectionInit {
            parts: Arc::clone(&self.parts),
            payload,
        };
        match &self.config.init {
            None => self.on_hook(HookOutcome::Accepted(ConnectionData::default())),
            Some(InitHook::Sync(hook)) => {
                let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| hook(&init)))
                    .map_or(HookOutcome::Panicked, outcome_of);
                self.on_hook(outcome);
            }
            Some(InitHook::Async(hook)) => {
                let hook = Arc::clone(hook);
                self.hook = Some(Box::pin(async move {
                    // The hook itself may panic before returning its future.
                    let Ok(future) = std::panic::catch_unwind(AssertUnwindSafe(|| hook(init)))
                    else {
                        return HookOutcome::Panicked;
                    };
                    CatchUnwind(future)
                        .await
                        .map_or(HookOutcome::Panicked, outcome_of)
                }));
            }
        }
    }

    fn on_hook(&mut self, outcome: HookOutcome) {
        match outcome {
            HookOutcome::Accepted(ConnectionData { data, ack }) => {
                if self.on(Event::HookAccepted) == Action::Ack {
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
                    self.close = Some(CloseFrame {
                        code: CloseKind::Forbidden.code(),
                        reason: Utf8Bytes::from(truncate_reason(rejected.reason)),
                    });
                }
            }
            HookOutcome::Panicked => {
                self.on(Event::HookPanicked);
            }
        }
    }

    /// Register the operation in this connection's slot table.
    fn start(&mut self, id: String, params: Params) {
        let id: Arc<str> = Arc::from(id);
        let mut request = params.into_request();
        request.data = self.data.clone();
        let state = if let Some(hook) = &self.config.context {
            match std::panic::catch_unwind(AssertUnwindSafe(|| hook(&self.parts, request))) {
                Ok(Ok(hooked)) => {
                    let server = self.config.server.clone();
                    OpState::Subscribing(Box::pin(async move { server.subscribe(hooked).await }))
                }
                Ok(Err(mut errors)) => {
                    if errors.is_empty() {
                        errors.push(GraphQLError::new("The operation was refused"));
                    }
                    OpState::ImmediateError(errors)
                }
                Err(_) => OpState::ImmediateError(vec![GraphQLError::new("Internal server error")]),
            }
        } else {
            let server = self.config.server.clone();
            OpState::Subscribing(Box::pin(async move { server.subscribe(request).await }))
        };
        self.ops.insert(id, state, &self.wake);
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
