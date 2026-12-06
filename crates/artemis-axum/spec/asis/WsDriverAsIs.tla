------------------------------ MODULE WsDriverAsIs ------------------------------
\* WsDriver.tla for the driver as PR #36 wrote it (kept as evidence). Two
\* differences, both rows of the connection table:
\*   - a peer's close frame was Event::PeerClosed: Closed and the socket
\*     released at once, so the close reply tungstenite queued was never
\*     flushed (PeerCloseAnswered fails: the client sees no close frame,
\*     tungstenite reports ResetWithoutClosingHandshake, a browser 1006);
\*   - every keep-alive tick queued a ping, also while the previous one was
\*     unsent (ControlBounded fails: a client that stops reading grows the
\*     control queue by one ping per interval, forever).
\* Reproduced by tests/ws_loopback.rs a_client_close_frame_is_answered and
\* tests/ws.rs keep_alive_queues_one_ping_for_a_client_that_does_not_read.
EXTENDS Naturals, Sequences

CONSTANTS Limit, MaxMsgs, MaxTicks

Msgs == {"init", "ping", "pong", "subscribe", "complete", "invalid", "close"}
Phases == {"awaitingInit", "initialising", "ready", "closing", "answering", "closed"}

VARIABLES
    phase,       \* Phase
    control,     \* the control queue (pong, ack, ping)
    closeQueued, \* our close frame is queued, not handed to the socket
    closes,      \* close frames of ours handed to the socket
    afterClose,  \* something was handed to the socket after our close
    flushed,     \* everything handed to the socket was flushed
    closeOut,    \* our close frame was flushed
    sinkReady,   \* the client reads (the socket takes frames)
    gone,        \* the peer vanished (EOF, write errors)
    inbound,     \* client messages not read yet
    sent,        \* client messages sent so far (bound)
    clientClosed,\* the client sent its close frame
    peerClosed,  \* we read the client's close frame
    owed,        \* tungstenite's reply to it is queued, unflushed
    replyOut,    \* that reply was flushed
    gaveUp,      \* the close timeout gave up on the peer
    hook,        \* "none" | "pending": the async init hook
    timer,       \* the init timer is armed (and polled)
    ka,          \* the keep-alive interval is armed
    ticks,       \* keep-alive ticks so far (bound)
    pingUnsent,  \* a keep-alive ping is queued, unsent
    op,          \* "none" | "running" | "cancelled" | "done"
    opFrame      \* "none" | "next" | "last": the operation's frame waiting

vars == <<phase, control, closeQueued, closes, afterClose, flushed, closeOut, sinkReady, gone,
          inbound, sent, clientClosed, peerClosed, owed, replyOut, gaveUp, hook, timer, ka,
          ticks, pingUnsent, op, opFrame>>

TypeOK ==
    /\ phase \in Phases
    /\ control \in Seq({"pong", "ack", "ping"})
    /\ closeQueued \in BOOLEAN /\ closes \in 0..2 /\ afterClose \in BOOLEAN
    /\ flushed \in BOOLEAN /\ closeOut \in BOOLEAN /\ sinkReady \in BOOLEAN /\ gone \in BOOLEAN
    /\ inbound \in Seq(Msgs) /\ sent \in 0..MaxMsgs /\ clientClosed \in BOOLEAN
    /\ peerClosed \in BOOLEAN /\ owed \in BOOLEAN /\ replyOut \in BOOLEAN /\ gaveUp \in BOOLEAN
    /\ hook \in {"none", "pending"} /\ timer \in BOOLEAN /\ ka \in BOOLEAN
    /\ ticks \in 0..MaxTicks /\ pingUnsent \in BOOLEAN
    /\ op \in {"none", "running", "cancelled", "done"} /\ opFrame \in {"none", "next", "last"}

Init ==
    /\ phase = "awaitingInit" /\ control = << >> /\ closeQueued = FALSE /\ closes = 0
    /\ afterClose = FALSE /\ flushed = TRUE /\ closeOut = FALSE /\ sinkReady = TRUE
    /\ gone = FALSE /\ inbound = << >> /\ sent = 0 /\ clientClosed = FALSE
    /\ peerClosed = FALSE /\ owed = FALSE /\ replyOut = FALSE /\ gaveUp = FALSE
    /\ hook = "none" /\ timer = TRUE /\ ka = FALSE /\ ticks = 0 /\ pingUnsent = FALSE
    /\ op = "none" /\ opFrame = "none"

Open == phase \in {"awaitingInit", "initialising", "ready"}

\* cancel_all: operations cancelled (their queued frames dropped), timers
\* and the hook dropped.
CancelAll ==
    /\ op' = IF op = "running" THEN "cancelled" ELSE op
    /\ opFrame' = "none"
    /\ hook' = "none" /\ timer' = FALSE /\ ka' = FALSE

\* Action::Close: what is queued in `control` still goes first.
BeginClose ==
    /\ phase' = "closing" /\ closeQueued' = TRUE
    /\ CancelAll

Env == <<sinkReady, gone, sent, clientClosed>>

-----------------------------------------------------------------------------
\* The client.

ClientSend(m) ==
    /\ sent < MaxMsgs /\ ~clientClosed /\ ~gone
    /\ inbound' = Append(inbound, m) /\ sent' = sent + 1
    /\ clientClosed' = (m = "close")
    /\ UNCHANGED <<phase, control, closeQueued, closes, afterClose, flushed, closeOut, sinkReady,
                   gone, peerClosed, owed, replyOut, gaveUp, hook, timer, ka, ticks, pingUnsent,
                   op, opFrame>>

StopReading_ ==
    /\ sinkReady /\ sinkReady' = FALSE
    /\ UNCHANGED <<phase, control, closeQueued, closes, afterClose, flushed, closeOut, gone,
                   inbound, sent, clientClosed, peerClosed, owed, replyOut, gaveUp, hook, timer,
                   ka, ticks, pingUnsent, op, opFrame>>
StartReading ==
    /\ ~sinkReady /\ sinkReady' = TRUE
    /\ UNCHANGED <<phase, control, closeQueued, closes, afterClose, flushed, closeOut, gone,
                   inbound, sent, clientClosed, peerClosed, owed, replyOut, gaveUp, hook, timer,
                   ka, ticks, pingUnsent, op, opFrame>>
Vanish ==
    /\ ~gone /\ gone' = TRUE
    /\ UNCHANGED <<phase, control, closeQueued, closes, afterClose, flushed, closeOut, sinkReady,
                   inbound, sent, clientClosed, peerClosed, owed, replyOut, gaveUp, hook, timer,
                   ka, ticks, pingUnsent, op, opFrame>>

-----------------------------------------------------------------------------
\* The connection task.

\* Connection::poll reads only while open and `control` is below the limit.
Read ==
    /\ Open /\ Len(control) < Limit /\ inbound /= << >>
    /\ LET m == Head(inbound) IN
       /\ inbound' = Tail(inbound)
       /\ CASE m = "close" ->
                \* Event::CloseReceived -> Answering (Action::Answer):
                \* nothing more is written, the socket's reply is flushed.
                \* AS-IS: Event::PeerClosed, Action::Release: the socket is
                \* dropped with tungstenite's reply still queued.
                /\ phase' = "closed"
                /\ peerClosed' = TRUE /\ owed' = TRUE
                /\ CancelAll
                /\ UNCHANGED <<control, flushed, pingUnsent, closeQueued, closes, afterClose, closeOut, replyOut, gaveUp, ticks>>
            [] m = "init" /\ phase = "awaitingInit" ->
                \* RunHook; the init timer is dropped (PROTOCOL.md).
                /\ phase' = "initialising" /\ hook' = "pending" /\ timer' = FALSE
                /\ UNCHANGED <<control, closeQueued, closes, afterClose, flushed, closeOut,
                               peerClosed, owed, replyOut, gaveUp, ka, ticks, pingUnsent, op, opFrame>>
            [] m = "ping" ->
                /\ control' = Append(control, "pong")
                /\ UNCHANGED <<phase, closeQueued, closes, afterClose, flushed, closeOut, peerClosed,
                               owed, replyOut, gaveUp, hook, timer, ka, ticks, pingUnsent, op, opFrame>>
            [] m = "subscribe" /\ phase = "ready" /\ op /= "running" ->
                /\ op' = "running" /\ opFrame' = "none"
                /\ UNCHANGED <<phase, control, closeQueued, closes, afterClose, flushed, closeOut,
                               peerClosed, owed, replyOut, gaveUp, hook, timer, ka, ticks, pingUnsent>>
            [] m = "complete" /\ phase = "ready" /\ op = "running" ->
                \* Action::Cancel: removed from the table; a frame already
                \* taken from the channel stays in `pending` (dropped when
                \* written, accept_frame).
                /\ op' = "cancelled"
                /\ UNCHANGED <<phase, control, closeQueued, closes, afterClose, flushed, closeOut,
                               peerClosed, owed, replyOut, gaveUp, hook, timer, ka, ticks, pingUnsent, opFrame>>
            [] m \in {"pong", "complete"} ->
                UNCHANGED <<phase, control, closeQueued, closes, afterClose, flushed, closeOut,
                            peerClosed, owed, replyOut, gaveUp, hook, timer, ka, ticks, pingUnsent, op, opFrame>>
            [] OTHER ->
                \* invalid (4400), init again (4429), subscribe before the
                \* ack (4401) or with an active id (4409).
                /\ BeginClose
                /\ UNCHANGED <<control, closes, afterClose, flushed, closeOut, peerClosed, owed,
                               replyOut, gaveUp, ticks, pingUnsent>>
    /\ UNCHANGED Env

\* End of stream (or a read error): Event::PeerClosed, Action::Release.
ReadEnd ==
    /\ Open /\ Len(control) < Limit /\ inbound = << >> /\ gone
    /\ phase' = "closed" /\ CancelAll
    /\ UNCHANGED <<control, closeQueued, closes, afterClose, flushed, closeOut, inbound, peerClosed,
                   owed, replyOut, gaveUp, ticks, pingUnsent>>
    /\ UNCHANGED Env

InitTimeout ==
    /\ phase = "awaitingInit" /\ timer
    /\ BeginClose
    /\ UNCHANGED <<control, closes, afterClose, flushed, closeOut, inbound, peerClosed, owed,
                   replyOut, gaveUp, ticks, pingUnsent>>
    /\ UNCHANGED Env

HookDone(accepted) ==
    /\ phase = "initialising" /\ hook = "pending"
    /\ IF accepted
       THEN /\ phase' = "ready" /\ control' = Append(control, "ack") /\ ka' = TRUE /\ hook' = "none"
            /\ UNCHANGED <<closeQueued, timer, op, opFrame>>
       ELSE /\ BeginClose /\ UNCHANGED control
    /\ UNCHANGED <<closes, afterClose, flushed, closeOut, inbound, peerClosed, owed, replyOut,
                   gaveUp, ticks, pingUnsent>>
    /\ UNCHANGED Env

\* Event::KeepAlive { ping_unsent }: no second ping while one is unsent.
KeepAlive ==
    /\ phase = "ready" /\ ka /\ ticks < MaxTicks
    /\ ticks' = ticks + 1
    \* AS-IS: a ping on every tick.
    /\ control' = Append(control, "ping") /\ pingUnsent' = TRUE
    /\ UNCHANGED <<phase, closeQueued, closes, afterClose, flushed, closeOut, inbound, peerClosed,
                   owed, replyOut, gaveUp, hook, timer, ka, op, opFrame>>
    /\ UNCHANGED Env

\* The operation's task queues its next frame (or its last) once the
\* previous one was accepted.
OpStep ==
    /\ phase = "ready" /\ op = "running" /\ opFrame = "none"
    /\ \E f \in {"next", "last"} : opFrame' = f
    /\ UNCHANGED <<phase, control, closeQueued, closes, afterClose, flushed, closeOut, inbound,
                   peerClosed, owed, replyOut, gaveUp, hook, timer, ka, ticks, pingUnsent, op>>
    /\ UNCHANGED Env

\* poll_write, one start_send: control first, then the operation's frame
\* (dropped unless its operation still runs), then our close frame.
Write ==
    /\ phase \in {"awaitingInit", "initialising", "ready", "closing"}
    /\ sinkReady /\ ~gone
    /\ \/ /\ control /= << >>
          /\ control' = Tail(control)
          /\ pingUnsent' = IF Head(control) = "ping" THEN FALSE ELSE pingUnsent
          /\ afterClose' = (afterClose \/ closes > 0)
          /\ flushed' = FALSE
          /\ UNCHANGED <<closeQueued, closes, op, opFrame>>
       \/ /\ control = << >> /\ opFrame /= "none" /\ phase /= "closing"
          /\ opFrame' = "none"
          /\ IF op = "running"
             THEN /\ op' = IF opFrame = "last" THEN "done" ELSE "running"
                  /\ afterClose' = (afterClose \/ closes > 0) /\ flushed' = FALSE
             ELSE UNCHANGED <<op, afterClose, flushed>>   \* dropped
          /\ UNCHANGED <<control, pingUnsent, closeQueued, closes>>
       \/ /\ control = << >> /\ phase = "closing" /\ closeQueued
          /\ closeQueued' = FALSE /\ closes' = closes + 1 /\ flushed' = FALSE
          /\ afterClose' = (afterClose \/ closes > 0)
          /\ UNCHANGED <<control, pingUnsent, op, opFrame>>
    /\ UNCHANGED <<phase, closeOut, inbound, peerClosed, owed, replyOut, gaveUp, hook, timer, ka, ticks>>
    /\ UNCHANGED Env

\* poll_flush. tungstenite writes the close reply it queued on a flush;
\* our close frame out ends Closing (CloseSent); Answering ends with the
\* flush (whatever its result).
Flush ==
    /\ ~flushed /\ sinkReady /\ ~gone /\ phase \in {"awaitingInit", "initialising", "ready", "closing", "answering"}
    /\ flushed' = TRUE
    /\ replyOut' = (replyOut \/ owed) /\ owed' = FALSE
    /\ closeOut' = (closeOut \/ closes > 0)
    /\ phase' = IF phase = "answering" \/ (phase = "closing" /\ closes > 0) THEN "closed" ELSE phase
    /\ UNCHANGED <<control, closeQueued, closes, afterClose, inbound, peerClosed, gaveUp, hook,
                   timer, ka, ticks, pingUnsent, op, opFrame>>
    /\ UNCHANGED Env

\* A write or flush fails: the peer is gone (socket_failed: PeerClosed
\* while open, CloseSent while closing or answering). poll_write only
\* touches the socket when something is queued or unflushed.
WriteFails ==
    /\ gone
    /\ \/ phase \in {"closing", "answering"}
       \/ Open /\ (control /= << >> \/ opFrame /= "none" \/ ~flushed)
    /\ phase' = "closed"
    /\ IF Open THEN CancelAll ELSE UNCHANGED <<op, opFrame, hook, timer, ka>>
    /\ UNCHANGED <<control, closeQueued, closes, afterClose, flushed, closeOut, inbound, peerClosed,
                   owed, replyOut, gaveUp, ticks, pingUnsent>>
    /\ UNCHANGED Env

CloseTimeout ==
    /\ phase \in {"closing", "answering"}
    /\ phase' = "closed" /\ gaveUp' = TRUE
    /\ UNCHANGED <<control, closeQueued, closes, afterClose, flushed, closeOut, inbound, peerClosed,
                   owed, replyOut, hook, timer, ka, ticks, pingUnsent, op, opFrame>>
    /\ UNCHANGED Env

Next ==
    \/ \E m \in Msgs : ClientSend(m)
    \/ StopReading_ \/ StartReading \/ Vanish
    \/ Read \/ ReadEnd \/ InitTimeout \/ HookDone(TRUE) \/ HookDone(FALSE)
    \/ KeepAlive \/ OpStep \/ Write \/ Flush \/ WriteFails \/ CloseTimeout

\* The world guarantees timers fire and the socket is driven; a client that
\* reads again infinitely often gets its frames written (SF).
Spec == Init /\ [][Next]_vars
        /\ WF_vars(CloseTimeout) /\ WF_vars(InitTimeout) /\ WF_vars(Read) /\ WF_vars(ReadEnd)
        /\ SF_vars(Write) /\ SF_vars(Flush) /\ WF_vars(WriteFails) /\ WF_vars(StartReading)

-----------------------------------------------------------------------------
CloseOnce == closes <= 1 /\ ~afterClose
ControlBounded == Len(control) <= Limit + 2
PeerCloseAnswered ==
    (phase = "closed" /\ peerClosed /\ ~gone /\ ~gaveUp) => (replyOut \/ closeOut)
ClosingEnds == phase \in {"closing", "answering"} ~> phase = "closed"
ReadsResume == (Open /\ Len(control) >= Limit) ~> (~Open \/ Len(control) < Limit)

ProbeAnswered == ~(phase = "closed" /\ replyOut)
ProbeCloseOut == ~(phase = "closed" /\ closeOut)
ProbeReadsStopped == ~(Open /\ Len(control) >= Limit)
ProbePingKept == ~(phase = "ready" /\ pingUnsent /\ ticks >= 2)
ProbeGaveUp == ~gaveUp
ProbeCancelledWhileBlocked == ~(op = "cancelled" /\ ~sinkReady /\ phase = "ready")
ProbeOpDone == op /= "done"
=============================================================================
