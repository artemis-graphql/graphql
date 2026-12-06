//! The explicit lifecycles of a `graphql-transport-ws` connection
//! ([`Phase`], [`Event`], [`transition`]) and of each operation on it
//! ([`OpStage`], [`OpEvent`], [`op_transition`]), in the style of the HTTP
//! request lifecycle (`src/lifecycle.rs`): the connection driver
//! (`connection.rs`) reports what it observed and these tables decide what
//! happens next. A pair outside a table is a bug in the driver.
//!
//! The tables are written down row by row in `spec/WsConnection.tla` and
//! pinned by the tests at the bottom of this file; change both together.
//! "PROTOCOL.md" is `graphql-ws`'s protocol document
//! (<https://github.com/enisdenjo/graphql-ws/blob/master/PROTOCOL.md>).

/// Why the server closes a connection: the close code (PROTOCOL.md, RFC
/// 6455 §7.4.1, and `graphql-ws`'s `CloseCode` enum) and its fixed reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseKind {
    /// `1001 Going Away`: graceful server shutdown.
    GoingAway,
    /// `1009 Message Too Big` (RFC 6455): a message over the size limit.
    TooBig,
    /// `4400: <error-message>`: an invalid message (PROTOCOL.md "Invalid
    /// message"); the reason is the validation error.
    BadRequest,
    /// `4401 Unauthorized`: `subscribe` before `connection_ack`.
    Unauthorized,
    /// `4403 Forbidden`: the connection init hook rejected the connection.
    Forbidden,
    /// `4406 Subprotocol not acceptable`: the client did not offer
    /// `graphql-transport-ws` (`graphql-ws`'s `CloseCode`).
    SubprotocolNotAcceptable,
    /// `4408 Connection initialisation timeout`.
    InitTimeout,
    /// `4409 Subscriber for <id> already exists`.
    SubscriberExists,
    /// `4429 Too many initialisation requests`.
    TooManyInits,
    /// `4500 Internal server error` (`graphql-ws`'s `CloseCode`): the
    /// connection init hook panicked.
    Internal,
}

impl CloseKind {
    /// The close code.
    pub(crate) const fn code(self) -> u16 {
        match self {
            Self::GoingAway => 1001,
            Self::TooBig => 1009,
            Self::BadRequest => 4400,
            Self::Unauthorized => 4401,
            Self::Forbidden => 4403,
            Self::SubprotocolNotAcceptable => 4406,
            Self::InitTimeout => 4408,
            Self::SubscriberExists => 4409,
            Self::TooManyInits => 4429,
            Self::Internal => 4500,
        }
    }

    /// The reason sent with the code; `None` where the driver supplies it
    /// (the validation error of a `4400`, the id of a `4409`, the hook's
    /// own reason of a `4403`).
    pub(crate) const fn reason(self) -> Option<&'static str> {
        Some(match self {
            Self::GoingAway => "Server shutting down",
            Self::TooBig => "Message too big",
            Self::Unauthorized => "Unauthorized",
            Self::SubprotocolNotAcceptable => "Subprotocol not acceptable",
            Self::InitTimeout => "Connection initialisation timeout",
            Self::TooManyInits => "Too many initialisation requests",
            Self::Internal => "Internal server error",
            Self::BadRequest | Self::Forbidden | Self::SubscriberExists => return None,
        })
    }
}

/// Where a connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Upgraded; waiting for `connection_init` (the init timeout runs).
    AwaitingInit,
    /// `connection_init` received; the connection init hook is running.
    Initialising,
    /// Acknowledged: operations may run.
    Ready,
    /// The server is closing with this code: every operation is cancelled,
    /// what was queued before the close frame is flushed, incoming messages
    /// are ignored.
    Closing(CloseKind),
    /// The client sent a close frame first: every operation is cancelled,
    /// nothing more is written, and the socket's own reply to the close
    /// frame (RFC 6455 §5.5.1: "If an endpoint receives a Close frame and
    /// did not previously send a Close frame, the endpoint MUST send a
    /// Close frame in response"; axum's WebSocket queues it when it reads
    /// the frame) is flushed before the socket is released, within the
    /// close timeout.
    Answering,
    /// The socket is gone (closed by either side, or failed). Terminal.
    Closed,
}

impl Phase {
    /// Open: messages are read and acted upon.
    pub(crate) const fn is_open(self) -> bool {
        matches!(self, Self::AwaitingInit | Self::Initialising | Self::Ready)
    }
}

/// What the driver observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    /// A `connection_init` message.
    Init,
    /// The connection init hook accepted the connection.
    HookAccepted,
    /// The connection init hook rejected it.
    HookRejected,
    /// The connection init hook panicked.
    HookPanicked,
    /// A `ping` message.
    Ping,
    /// A `pong` message.
    Pong,
    /// A `subscribe` message: whether an operation with its id is active,
    /// and whether the connection is at its operation limit.
    Subscribe { duplicate: bool, at_limit: bool },
    /// A `complete` message from the client.
    Complete,
    /// A message that does not decode or validate (`4400`).
    Invalid,
    /// A message over the size limit (`1009`).
    TooLarge,
    /// The init timeout expired (armed in `AwaitingInit` only: it is
    /// dropped when `connection_init` arrives).
    InitTimeout,
    /// The keep-alive interval elapsed (armed in `Ready` only), and whether
    /// the previous keep-alive `ping` is still queued, unsent.
    KeepAlive { ping_unsent: bool },
    /// Graceful server shutdown was signalled.
    Shutdown,
    /// The peer sent a close frame.
    CloseReceived,
    /// The peer is gone without a close frame (end of stream, or a read
    /// or write error).
    PeerClosed,
    /// Our close frame was written and flushed (or could not be).
    CloseSent,
}

/// What the driver does on a transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Nothing.
    None,
    /// Start the connection init hook with the message's payload.
    RunHook,
    /// Send `connection_ack` (with the hook's payload).
    Ack,
    /// Send `pong` (echoing the ping's payload).
    Pong,
    /// Send a keep-alive `ping`.
    Ping,
    /// Register and start the operation.
    Start,
    /// Answer the `subscribe` with an `error` message (too many
    /// operations); the connection stays open.
    Refuse,
    /// Cancel the operation the client completed (if active).
    Cancel,
    /// Cancel every operation and close with this code.
    Close(CloseKind),
    /// Cancel every operation and release the socket.
    Release,
    /// Cancel every operation, drop what is queued, and flush the socket's
    /// reply to the peer's close frame.
    Answer,
}

/// The connection's transition table. `None` for pairs that cannot happen
/// (the driver never sends them; it treats one as a bug).
///
/// Every open phase answers `ping`, ignores `pong`, and closes on an
/// invalid or oversized message, on shutdown and when the peer goes (a
/// close frame from the peer is answered: `Answering`). Before
/// acknowledgement a `subscribe` is `4401` (PROTOCOL.md "Subscribe":
/// "the server MUST close the socket with 4401: Unauthorized"), a second
/// `connection_init` is `4429` whether or not the first was acknowledged,
/// a `complete` is ignored (no operation can be active), and the init
/// timeout only runs until `connection_init` arrives, not while the init
/// hook runs (PROTOCOL.md "ConnectionInit": the timeout is for the
/// `ConnectionInit` message; the reference server's timer checks
/// `ctx.connectionInitReceived`, `src/server.ts`). A keep-alive `ping` is not queued while the
/// previous one is unsent (a client that does not read cannot grow the
/// queue). Once closing or answering, every message is ignored until our
/// close frame (or the socket's reply) is out.
#[allow(clippy::match_same_arms)] // one row per protocol rule
pub(crate) const fn transition(phase: Phase, event: Event) -> Option<(Phase, Action)> {
    use Action as A;
    use Event as E;
    use Phase as P;
    const fn close(kind: CloseKind) -> (Phase, Action) {
        (Phase::Closing(kind), Action::Close(kind))
    }
    Some(match (phase, event) {
        // Common to every open phase.
        (p, E::Ping) if p.is_open() => (p, A::Pong),
        (p, E::Pong) if p.is_open() => (p, A::None),
        (p, E::Invalid) if p.is_open() => close(CloseKind::BadRequest),
        (p, E::TooLarge) if p.is_open() => close(CloseKind::TooBig),
        (p, E::Shutdown) if p.is_open() => close(CloseKind::GoingAway),
        (p, E::PeerClosed) if p.is_open() => (P::Closed, A::Release),
        (p, E::CloseReceived) if p.is_open() => (P::Answering, A::Answer),
        // Awaiting `connection_init`.
        (P::AwaitingInit, E::Init) => (P::Initialising, A::RunHook),
        (P::AwaitingInit | P::Initialising, E::Subscribe { .. }) => close(CloseKind::Unauthorized),
        (P::AwaitingInit | P::Initialising, E::Complete) => (phase, A::None),
        (P::AwaitingInit, E::InitTimeout) => close(CloseKind::InitTimeout),
        // The hook is running.
        (P::Initialising | P::Ready, E::Init) => close(CloseKind::TooManyInits),
        (P::Initialising, E::HookAccepted) => (P::Ready, A::Ack),
        (P::Initialising, E::HookRejected) => close(CloseKind::Forbidden),
        (P::Initialising, E::HookPanicked) => close(CloseKind::Internal),
        // Acknowledged.
        (
            P::Ready,
            E::Subscribe {
                duplicate: true, ..
            },
        ) => close(CloseKind::SubscriberExists),
        (
            P::Ready,
            E::Subscribe {
                duplicate: false,
                at_limit: true,
            },
        ) => (P::Ready, A::Refuse),
        (
            P::Ready,
            E::Subscribe {
                duplicate: false,
                at_limit: false,
            },
        ) => (P::Ready, A::Start),
        (P::Ready, E::Complete) => (P::Ready, A::Cancel),
        (P::Ready, E::KeepAlive { ping_unsent: false }) => (P::Ready, A::Ping),
        (P::Ready, E::KeepAlive { ping_unsent: true }) => (P::Ready, A::None),
        // Closing (or answering the peer's close): wait for the close frame
        // to go out.
        (
            P::Closing(_) | P::Answering,
            E::Init
            | E::Ping
            | E::Pong
            | E::Subscribe { .. }
            | E::Complete
            | E::Invalid
            | E::TooLarge
            | E::Shutdown
            | E::CloseReceived,
        ) => (phase, A::None),
        (P::Closing(_) | P::Answering, E::CloseSent | E::PeerClosed) => (P::Closed, A::Release),
        _ => return None,
    })
}

/// Where one operation is, as seen by the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpStage {
    /// Registered under its id: the context hook and `Server::subscribe`
    /// run; nothing sent yet.
    Registered,
    /// At least one `next` sent.
    Streaming,
    /// Its last frame (`complete` or `error`) was sent; the id is free.
    /// Terminal.
    Done,
    /// Cancelled before its last frame (the client's `complete`, or the
    /// connection closing): its response stream is dropped and no frame of
    /// it is sent any more; the id is free. Terminal.
    Cancelled,
}

/// What happened to an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpEvent {
    /// Its task produced a `next` frame and the socket is writing it.
    Next,
    /// Its task produced its `error` frame (a request error, or a panic)
    /// and the socket is writing it.
    Error,
    /// Its stream ended and the socket is writing `complete`.
    Complete,
    /// The client sent `complete` for it.
    ClientComplete,
    /// The connection is closing or closed.
    ConnectionClosed,
}

/// The operation's transition table.
///
/// The race PROTOCOL.md "Complete" asks about ("No further events,
/// relevant to the original subscription, should be sent through") is
/// decided here: a frame is written only while its operation is
/// `Registered` or `Streaming`, and the driver applies `Next` / `Error` /
/// `Complete` at the moment it hands the frame to the socket, in the same
/// task that handles the client's `complete`. A frame still queued when the
/// operation was cancelled finds it `Cancelled` (or its id reused by a newer
/// operation, which the driver tells apart by a serial number) and is
/// dropped.
pub(crate) const fn op_transition(stage: OpStage, event: OpEvent) -> Option<OpStage> {
    use OpEvent as E;
    use OpStage as S;
    Some(match (stage, event) {
        (S::Registered | S::Streaming, E::Next) => S::Streaming,
        (S::Registered | S::Streaming, E::Error | E::Complete) => S::Done,
        (S::Registered | S::Streaming, E::ClientComplete | E::ConnectionClosed) => S::Cancelled,
        _ => return None,
    })
}

impl OpStage {
    /// Whether a frame of this operation may still be sent.
    pub(crate) const fn may_send(self) -> bool {
        matches!(self, Self::Registered | Self::Streaming)
    }

    /// Apply `event`; a pair outside the table is a bug in the driver.
    #[track_caller]
    pub(crate) fn on(self, event: OpEvent) -> Self {
        match op_transition(self, event) {
            Some(next) => next,
            None => unreachable!("no operation transition from {self:?} on {event:?}"),
        }
    }
}

impl Phase {
    /// Apply `event`; a pair outside the table is a bug in the driver.
    #[track_caller]
    pub(crate) fn on(self, event: Event) -> (Self, Action) {
        match transition(self, event) {
            Some(next) => next,
            None => unreachable!("no connection transition from {self:?} on {event:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds() -> [CloseKind; 10] {
        use CloseKind as K;
        [
            K::GoingAway,
            K::TooBig,
            K::BadRequest,
            K::Unauthorized,
            K::Forbidden,
            K::SubprotocolNotAcceptable,
            K::InitTimeout,
            K::SubscriberExists,
            K::TooManyInits,
            K::Internal,
        ]
    }

    fn phases() -> Vec<Phase> {
        let mut p = vec![
            Phase::AwaitingInit,
            Phase::Initialising,
            Phase::Ready,
            Phase::Answering,
            Phase::Closed,
        ];
        p.extend(kinds().map(Phase::Closing));
        p
    }

    fn events() -> Vec<Event> {
        let mut e = vec![
            Event::Init,
            Event::HookAccepted,
            Event::HookRejected,
            Event::HookPanicked,
            Event::Ping,
            Event::Pong,
            Event::Complete,
            Event::Invalid,
            Event::TooLarge,
            Event::InitTimeout,
            Event::KeepAlive { ping_unsent: false },
            Event::KeepAlive { ping_unsent: true },
            Event::Shutdown,
            Event::CloseReceived,
            Event::PeerClosed,
            Event::CloseSent,
        ];
        for duplicate in [false, true] {
            for at_limit in [false, true] {
                e.push(Event::Subscribe {
                    duplicate,
                    at_limit,
                });
            }
        }
        e
    }

    /// The actions of `spec/WsConnection.tla`, restated as a table for
    /// every `(Phase, Event)` pair.
    #[test]
    #[allow(clippy::match_same_arms)]
    fn transition_agrees_with_the_model_on_every_pair() {
        use Action as A;
        use CloseKind as K;
        use Event as E;
        use Phase as P;
        let spec = |p: Phase, e: Event| -> Option<(Phase, Action)> {
            let close = |k| Some((P::Closing(k), A::Close(k)));
            let open = matches!(p, P::AwaitingInit | P::Initialising | P::Ready);
            let acked = p == P::Ready;
            let ending = matches!(p, P::Closing(_) | P::Answering);
            match e {
                // Any open phase.
                E::Ping if open => Some((p, A::Pong)),
                E::Pong if open => Some((p, A::None)),
                E::Invalid if open => close(K::BadRequest),
                E::TooLarge if open => close(K::TooBig),
                E::Shutdown if open => close(K::GoingAway),
                E::PeerClosed if open => Some((P::Closed, A::Release)),
                E::CloseReceived if open => Some((P::Answering, A::Answer)),
                // ConnectionInit
                E::Init if p == P::AwaitingInit => Some((P::Initialising, A::RunHook)),
                E::Init if open => close(K::TooManyInits),
                // The hook's verdict
                E::HookAccepted if p == P::Initialising => Some((P::Ready, A::Ack)),
                E::HookRejected if p == P::Initialising => close(K::Forbidden),
                E::HookPanicked if p == P::Initialising => close(K::Internal),
                // Subscribe
                E::Subscribe { .. } if open && !acked => close(K::Unauthorized),
                E::Subscribe {
                    duplicate: true, ..
                } if acked => close(K::SubscriberExists),
                E::Subscribe { at_limit: true, .. } if acked => Some((p, A::Refuse)),
                E::Subscribe { .. } if acked => Some((p, A::Start)),
                // Complete
                E::Complete if acked => Some((p, A::Cancel)),
                E::Complete if open => Some((p, A::None)),
                // Timers
                E::InitTimeout if p == P::AwaitingInit => close(K::InitTimeout),
                E::KeepAlive { ping_unsent: false } if acked => Some((p, A::Ping)),
                E::KeepAlive { ping_unsent: true } if acked => Some((p, A::None)),
                // Closing, answering
                E::CloseSent | E::PeerClosed if ending => Some((P::Closed, A::Release)),
                E::Init
                | E::Ping
                | E::Pong
                | E::Subscribe { .. }
                | E::Complete
                | E::Invalid
                | E::TooLarge
                | E::Shutdown
                | E::CloseReceived
                    if ending =>
                {
                    Some((p, A::None))
                }
                _ => None,
            }
        };
        let mut defined = 0;
        for p in phases() {
            for e in events() {
                assert_eq!(transition(p, e), spec(p, e), "{p:?} {e:?}");
                defined += usize::from(spec(p, e).is_some());
            }
        }
        assert_eq!(phases().len(), 15);
        assert_eq!(events().len(), 20);
        // AwaitingInit: 7 common + Init + 4 Subscribe + Complete + InitTimeout;
        // Initialising: 7 + Init + 3 hook + 4 Subscribe + Complete;
        // Ready: 7 + Init + 4 Subscribe + Complete + 2 KeepAlive;
        // Closing(k) and Answering: 12 ignored (Subscribe ×4) + CloseSent +
        // PeerClosed.
        assert_eq!(defined, 14 + 16 + 15 + 11 * 14);
    }

    /// Nothing leaves `Closed`, every `Closing` ends in `Closed`, and the
    /// close codes are the protocol's.
    #[test]
    fn closing_and_closed() {
        for e in events() {
            assert_eq!(transition(Phase::Closed, e), None, "{e:?}");
        }
        let codes: Vec<(u16, Option<&str>)> =
            kinds().iter().map(|k| (k.code(), k.reason())).collect();
        assert_eq!(
            codes,
            [
                (1001, Some("Server shutting down")),
                (1009, Some("Message too big")),
                (4400, None),
                (4401, Some("Unauthorized")),
                (4403, None),
                (4406, Some("Subprotocol not acceptable")),
                (4408, Some("Connection initialisation timeout")),
                (4409, None),
                (4429, Some("Too many initialisation requests")),
                (4500, Some("Internal server error")),
            ]
        );
    }

    #[test]
    fn op_transition_agrees_with_the_model_on_every_pair() {
        use OpEvent as E;
        use OpStage as S;
        let stages = [S::Registered, S::Streaming, S::Done, S::Cancelled];
        let events = [
            E::Next,
            E::Error,
            E::Complete,
            E::ClientComplete,
            E::ConnectionClosed,
        ];
        let spec = |s: OpStage, e: OpEvent| -> Option<OpStage> {
            if !matches!(s, S::Registered | S::Streaming) {
                return None; // terminal: frames of it are dropped
            }
            Some(match e {
                E::Next => S::Streaming,
                E::Error | E::Complete => S::Done,
                E::ClientComplete | E::ConnectionClosed => S::Cancelled,
            })
        };
        let mut defined = 0;
        for s in stages {
            assert_eq!(s.may_send(), matches!(s, S::Registered | S::Streaming));
            for e in events {
                assert_eq!(op_transition(s, e), spec(s, e), "{s:?} {e:?}");
                defined += usize::from(spec(s, e).is_some());
            }
        }
        assert_eq!(defined, 10);
    }
}
