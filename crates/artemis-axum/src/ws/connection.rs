//! The connection driver: one task per connection runs the socket (reads,
//! writes, timers) and the connection's state machine
//! ([`lifecycle::transition`]); each operation runs in a task of its own and
//! hands its frames back to the connection, which writes them in order and
//! decides, at the moment of writing, whether the operation may still send
//! ([`lifecycle::op_transition`]).

use std::collections::{HashMap, VecDeque};
use std::future::{Future, poll_fn};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use artemis_core::{GraphQLError, OrderedMap, RequestData, Value};
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes};
use futures_core::Stream;
use futures_sink::Sink;
use http::request::Parts;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::AbortHandle;
use tokio::time::{Instant, Interval, MissedTickBehavior, Sleep};

use super::lifecycle::{Action, CloseKind, Event, OpEvent, OpStage, Phase};
use super::message::{self, ClientMessage, Invalid, OperationFrames};
use super::{Config, ConnectionData, ConnectionInit, ConnectionRejected, InitHook};
use crate::params::Params;

/// Control replies (`pong`, `connection_ack`, refusals) queued before the
/// connection stops reading until the socket takes them.
const CONTROL_LIMIT: usize = 16;

/// Socket events handled in one poll before yielding to the runtime.
const BUDGET: usize = 64;

/// How long a close frame may take to be written before the connection
/// gives up on the peer.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// A frame produced by an operation's task.
struct Frame {
    id: Arc<str>,
    serial: u64,
    kind: OpEvent,
    text: String,
}

/// An operation as the connection sees it.
struct Operation {
    serial: u64,
    stage: OpStage,
    task: AbortHandle,
    /// Signalled when the socket accepted the operation's `next` frame:
    /// the task pulls its next event only then.
    accepted: Arc<Notify>,
}

/// The outcome of the connection init hook.
enum HookOutcome {
    Accepted(ConnectionData),
    Rejected(ConnectionRejected),
    Panicked,
}

type HookFuture = Pin<Box<dyn Future<Output = HookOutcome> + Send>>;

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

/// Tracks whether the socket's read side has been woken since its last
/// `Poll::Pending`, so outbound-frame polls do not re-enter
/// `socket.poll_next` (tungstenite zeroes its read buffer before calling
/// `read()` on every `poll_next`).
struct ReadSignal {
    readable: AtomicBool,
    task: Mutex<Option<Waker>>,
}

impl ReadSignal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            readable: AtomicBool::new(true),
            task: Mutex::new(None),
        })
    }

    fn set_task(&self, waker: Waker) {
        *self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker);
    }
}

impl Wake for ReadSignal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.readable.store(true, Ordering::Release);
        if let Some(waker) = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            waker.wake_by_ref();
        }
    }
}

struct Connection<S> {
    socket: S,
    read_signal: Arc<ReadSignal>,
    last_waker: Option<Waker>,
    config: Arc<Config>,
    parts: Arc<Parts>,
    phase: Phase,
    init_timer: Option<Pin<Box<Sleep>>>,
    keep_alive: Option<Interval>,
    shutdown: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    hook: Option<HookFuture>,
    /// The data the init hook attached to every operation.
    data: RequestData,
    operations: HashMap<Arc<str>, Operation>,
    next_serial: u64,
    frames_tx: UnboundedSender<Frame>,
    frames_rx: UnboundedReceiver<Frame>,
    /// An operation frame taken from the channel, waiting for the socket.
    pending: Option<Frame>,
    /// Control replies, written before operation frames.
    control: VecDeque<String>,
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
        let (frames_tx, frames_rx) = unbounded_channel();
        let read_signal = ReadSignal::new();
        Self {
            socket,
            read_signal,
            last_waker: None,
            init_timer: Some(Box::pin(tokio::time::sleep(config.init_timeout))),
            shutdown: config.shutdown.as_ref().map(super::Shutdown::wait),
            config,
            parts,
            phase: Phase::AwaitingInit,
            keep_alive: None,
            hook: None,
            data: RequestData::new(),
            operations: HashMap::new(),
            next_serial: 0,
            frames_tx,
            frames_rx,
            pending: None,
            control: VecDeque::new(),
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
    /// timer and hook; frames already produced are discarded.
    fn cancel_all(&mut self) {
        for (_, operation) in self.operations.drain() {
            let _ = operation.stage.on(OpEvent::ConnectionClosed);
            operation.task.abort();
        }
        self.pending = None;
        while self.frames_rx.try_recv().is_ok() {}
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
            self.read_signal.set_task(waker.clone());
            self.last_waker = Some(waker);
        }
        for _ in 0..BUDGET {
            if self.phase == Phase::Closed {
                return Poll::Ready(());
            }
            let mut progress = self.poll_signals(cx);
            if self.phase.is_open()
                && self.control.len() < CONTROL_LIMIT
                && self.read_signal.readable.swap(false, Ordering::AcqRel)
            {
                let read_waker = Waker::from(Arc::clone(&self.read_signal));
                let mut read_cx = Context::from_waker(&read_waker);
                match Pin::new(&mut self.socket).poll_next(&mut read_cx) {
                    Poll::Ready(Some(Ok(message))) => {
                        self.read_signal.readable.store(true, Ordering::Release);
                        self.on_message(&message);
                        progress = true;
                    }
                    Poll::Ready(Some(Err(_)) | None) => {
                        self.on(Event::PeerClosed);
                        progress = true;
                    }
                    Poll::Pending => {}
                }
            }
            if self.phase != Phase::Closed {
                progress |= self.poll_write(cx);
            }
            if !progress {
                return Poll::Pending;
            }
        }
        // Yield to other tasks; there is more to do.
        cx.waker().wake_by_ref();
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
                self.control.push_back(message::PING.to_owned());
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

    /// Write what is queued: control replies, then operation frames, then
    /// (when closing) the close frame; flush when idle.
    fn poll_write(&mut self, cx: &mut Context<'_>) -> bool {
        if self.phase == Phase::Answering {
            // Only the socket's reply to the peer's close frame goes out.
            return match Pin::new(&mut self.socket).poll_flush(cx) {
                Poll::Ready(_) => {
                    self.on(Event::CloseSent);
                    true
                }
                Poll::Pending => false,
            };
        }
        let mut progress = false;
        loop {
            let closing = matches!(self.phase, Phase::Closing(_));
            if self.control.is_empty() && self.pending.is_none() && !closing {
                match self.frames_rx.poll_recv(cx) {
                    Poll::Ready(Some(frame)) => self.pending = Some(frame),
                    Poll::Ready(None) | Poll::Pending => {}
                }
            }
            let has_close = closing && self.close.is_some() && !self.close_written;
            if self.control.is_empty() && self.pending.is_none() && !has_close {
                break;
            }
            match Pin::new(&mut self.socket).poll_ready(cx) {
                Poll::Pending => break,
                Poll::Ready(Err(_)) => return self.socket_failed(),
                Poll::Ready(Ok(())) => {}
            }
            let message = if let Some(text) = self.control.pop_front() {
                if self.ping_unsent && text == message::PING {
                    self.ping_unsent = false;
                }
                Message::Text(text.into())
            } else if let Some(frame) = self.pending.take() {
                if let Some(text) = self.accept_frame(frame) {
                    Message::Text(text.into())
                } else {
                    progress = true;
                    continue; // its operation is gone: dropped
                }
            } else {
                self.close_written = true;
                Message::Close(self.close.take())
            };
            if Pin::new(&mut self.socket).start_send(message).is_err() {
                return self.socket_failed();
            }
            self.needs_flush = true;
            progress = true;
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
                Poll::Ready(Err(_)) => return self.socket_failed(),
                Poll::Pending => {}
            }
        }
        progress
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

    /// Decide whether an operation's frame is still sent: only if the
    /// operation that produced it (same id, same serial) is registered or
    /// streaming. Applies the operation's transition; a `next` lets its
    /// task pull the next event, an `error` or `complete` frees the id.
    fn accept_frame(&mut self, frame: Frame) -> Option<String> {
        let operation = self.operations.get_mut(&frame.id)?;
        if operation.serial != frame.serial || !operation.stage.may_send() {
            return None;
        }
        operation.stage = operation.stage.on(frame.kind);
        if operation.stage == OpStage::Done {
            self.operations.remove(&frame.id);
        } else {
            operation.accepted.notify_one();
        }
        Some(frame.text)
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
                    && let Some(operation) = self.operations.remove(id.as_str())
                {
                    let _ = operation.stage.on(OpEvent::ClientComplete);
                    operation.task.abort();
                }
            }
        }
    }

    fn on_subscribe(&mut self, id: String, params: Params) {
        let event = Event::Subscribe {
            duplicate: self.operations.contains_key(id.as_str()),
            at_limit: self.operations.len() >= self.config.max_operations,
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
                        self.keep_alive = Some(interval);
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

    /// Register the operation and spawn its task.
    fn start(&mut self, id: String, params: Params) {
        let id: Arc<str> = Arc::from(id);
        let serial = self.next_serial;
        self.next_serial += 1;
        let accepted = Arc::new(Notify::new());
        let task = OperationTask {
            config: Arc::clone(&self.config),
            parts: Arc::clone(&self.parts),
            data: self.data.clone(),
            params,
            frames: OperationFrames::new(&id),
            id: Arc::clone(&id),
            serial,
            tx: self.frames_tx.clone(),
            accepted: Arc::clone(&accepted),
        };
        let handle = tokio::spawn(task.run());
        self.operations.insert(
            id,
            Operation {
                serial,
                stage: OpStage::Registered,
                task: handle.abort_handle(),
                accepted,
            },
        );
    }
}

impl<S> Drop for Connection<S> {
    /// However the connection ends (closed, failed, or its task dropped),
    /// every operation is cancelled.
    fn drop(&mut self) {
        for (_, operation) in self.operations.drain() {
            operation.task.abort();
        }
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

/// One operation's task: the context hook, `Server::subscribe`, then one
/// frame per response, each pulled only after the socket accepted the
/// previous one.
struct OperationTask {
    config: Arc<Config>,
    parts: Arc<Parts>,
    data: RequestData,
    params: Params,
    frames: OperationFrames,
    id: Arc<str>,
    serial: u64,
    tx: UnboundedSender<Frame>,
    accepted: Arc<Notify>,
}

impl OperationTask {
    fn send(&self, kind: OpEvent, text: String) -> bool {
        self.tx
            .send(Frame {
                id: Arc::clone(&self.id),
                serial: self.serial,
                kind,
                text,
            })
            .is_ok()
    }

    async fn run(mut self) {
        let params = std::mem::take(&mut self.params);
        let task = &self;
        let outcome = CatchUnwind(Box::pin(async move { task.execute(params).await })).await;
        if outcome.is_err() {
            // A resolver, source stream or hook panicked: the operation
            // ends with an error the client can see.
            self.send(
                OpEvent::Error,
                self.frames
                    .error(&[GraphQLError::new("Internal server error")]),
            );
        }
    }

    async fn execute(&self, params: Params) {
        let mut request = params.into_request();
        request.data = self.data.clone();
        if let Some(hook) = &self.config.context {
            match hook(&self.parts, request) {
                Ok(hooked) => request = hooked,
                Err(mut errors) => {
                    if errors.is_empty() {
                        errors.push(GraphQLError::new("The operation was refused"));
                    }
                    self.send(OpEvent::Error, self.frames.error(&errors));
                    return;
                }
            }
        }
        match self.config.server.subscribe(request).await {
            Err(response) => {
                let errors = if response.errors.is_empty() {
                    vec![GraphQLError::new("The operation could not be executed")]
                } else {
                    response.errors
                };
                self.send(OpEvent::Error, self.frames.error(&errors));
            }
            Ok(mut stream) => {
                while let Some(response) = stream.next().await {
                    if !self.send(OpEvent::Next, self.frames.next(&response)) {
                        return;
                    }
                    self.accepted.notified().await;
                }
                self.send(OpEvent::Complete, self.frames.complete());
            }
        }
    }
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
