---------------------------- MODULE WsConnection ----------------------------
\* Model of one graphql-transport-ws connection (src/ws/connection.rs) with
\* its operations, driven by the tables in src/ws/lifecycle.rs:
\* `transition(phase, event)` (the connection) and `op_transition(stage,
\* event)` (each operation). "PROTOCOL.md" is graphql-ws's protocol
\* document.
\*
\* The connection task runs everything: it reads client messages, runs the
\* timers and the init hook, and polls every active operation's stream directly
\* only after the socket reports ready (no per-operation task or frame queue).
\* Because an operation is removed and dropped synchronously on a client's
\* `complete` (or when the connection closes), zero frames are buffered ahead
\* per operation and no frame of a cancelled operation can be sent.
\*
\* The model lets the client send any message at any time (including after
\* the server started closing), the timers fire, the hook answer either
\* way, active operations be polled in any order, and the peer disappear.
\* It checks:
\*   NoFrameAfterCancel   PROTOCOL.md "Complete": once the server handled
\*                        the client's complete, no frame of that operation
\*                        is written.
\*   NoFrameAfterLast     nothing follows an operation's complete or error.
\*   OpsOnlyWhenReady     operations exist only on an acknowledged
\*                        connection (4401 before).
\*   ClosingReleasesAll   once closing or closed, no operation is
\*                        registered and every source is dropped.
\*   NextOnlyAfterAck     no operation frame is written before connection_ack.
\*   CancelledStaysDead   a cancelled operation's stream never runs again.
\*   CloseCodeMatches     each close code is sent for its reason only.
\* Probes (expected to be listed as violated) show every close code, cancelling
\* a streaming operation and id reuse are reachable.
EXTENDS Naturals, FiniteSets

CONSTANTS Ids, MaxSerial, MaxEvents, MaxOps

Serials == 1..MaxSerial
OpStages == {"none", "registered", "streaming"}
OpStates == {"idle", "setup", "streaming", "finished", "cancelled"}
Codes == {0, 1001, 1009, 4400, 4401, 4403, 4406, 4408, 4409, 4429, 4500}
Phases == {"awaitingInit", "initialising", "ready", "closing", "answering", "closed"}

VARIABLES
    phase,      \* the connection's Phase
    code,       \* the close code chosen (0 until closing)
    acked,      \* connection_ack was written
    ops,        \* id -> [serial, stage]: the connection's operation table
    nextSerial, \* the serial the next operation gets
    opState,    \* serial -> its in-connection stream state
    events,     \* serial -> events its source produced so far
    cancelled,  \* serials cancelled (client complete or connection closing)
    last,       \* serials whose complete / error was written
    bad         \* [cancel, last, ack]: a write the properties forbid

vars == <<phase, code, acked, ops, nextSerial, opState, events, cancelled, last, bad>>

None == [serial |-> 0, stage |-> "none"]

TypeOK ==
    /\ phase \in Phases
    /\ code \in Codes
    /\ acked \in BOOLEAN
    /\ ops \in [Ids -> [serial : 0..MaxSerial, stage : OpStages]]
    /\ nextSerial \in 1..(MaxSerial + 1)
    /\ opState \in [Serials -> OpStates]
    /\ events \in [Serials -> 0..MaxEvents]
    /\ cancelled \subseteq Serials
    /\ last \subseteq Serials
    /\ bad \in [cancel : BOOLEAN, last : BOOLEAN, ack : BOOLEAN]

Init ==
    /\ phase = "awaitingInit" /\ code = 0 /\ acked = FALSE
    /\ ops = [i \in Ids |-> None]
    /\ nextSerial = 1
    /\ opState = [s \in Serials |-> "idle"]
    /\ events = [s \in Serials |-> 0]
    /\ cancelled = {} /\ last = {}
    /\ bad = [cancel |-> FALSE, last |-> FALSE, ack |-> FALSE]

Open == phase \in {"awaitingInit", "initialising", "ready"}
Active == {i \in Ids : ops[i].stage /= "none"}
Running == {s \in Serials : opState[s] \in {"setup", "streaming"}}

\* cancel_all: every active operation is dropped synchronously with its
\* response stream and source.
CancelAll ==
    /\ ops' = [i \in Ids |-> None]
    /\ opState' = [s \in Serials |-> IF opState[s] \in {"setup", "streaming"}
                                     THEN "cancelled" ELSE opState[s]]
    /\ cancelled' = cancelled \cup {ops[i].serial : i \in Active}

\* Begin closing with `c` (Action::Close).
Close(c) ==
    /\ phase' = "closing" /\ code' = c
    /\ CancelAll
    /\ UNCHANGED <<acked, nextSerial, events, last, bad>>

Stay == UNCHANGED vars

-----------------------------------------------------------------------------
\* Client messages and other events, per lifecycle::transition.

Init_ ==
    \/ /\ phase = "awaitingInit"
       /\ phase' = "initialising"
       /\ UNCHANGED <<code, acked, ops, nextSerial, opState, events, cancelled, last, bad>>
    \/ /\ phase \in {"initialising", "ready"} /\ Close(4429)
    \/ /\ phase \in {"closing", "answering", "closed"} /\ Stay

HookAccepts ==
    /\ phase = "initialising"
    /\ phase' = "ready" /\ acked' = TRUE   \* the ack is queued first
    /\ UNCHANGED <<code, ops, nextSerial, opState, events, cancelled, last, bad>>
HookRejects == phase = "initialising" /\ Close(4403)
HookPanics == phase = "initialising" /\ Close(4500)

Subscribe(id) ==
    \/ /\ phase \in {"awaitingInit", "initialising"} /\ Close(4401)
    \/ /\ phase = "ready" /\ ops[id].stage /= "none" /\ Close(4409)
    \/ /\ phase = "ready" /\ ops[id].stage = "none"
       /\ Cardinality(Active) >= MaxOps
       \* Action::Refuse: an error frame for the id, nothing registered
       \* (a control reply, not an operation frame).
       /\ Stay
    \/ /\ phase = "ready" /\ ops[id].stage = "none"
       /\ Cardinality(Active) < MaxOps
       /\ nextSerial <= MaxSerial
       /\ ops' = [ops EXCEPT ![id] = [serial |-> nextSerial, stage |-> "registered"]]
       /\ opState' = [opState EXCEPT ![nextSerial] = "setup"]
       /\ nextSerial' = nextSerial + 1
       /\ UNCHANGED <<phase, code, acked, events, cancelled, last, bad>>
    \/ /\ phase \in {"closing", "answering", "closed"} /\ Stay

\* Action::Cancel: the operation slot and its stream are dropped synchronously.
ClientComplete(id) ==
    \/ /\ phase = "ready" /\ ops[id].stage /= "none"
       /\ ops' = [ops EXCEPT ![id] = None]
       /\ opState' = [opState EXCEPT ![ops[id].serial] = "cancelled"]
       /\ cancelled' = cancelled \cup {ops[id].serial}
       /\ UNCHANGED <<phase, code, acked, nextSerial, events, last, bad>>
    \/ /\ phase = "ready" /\ ops[id].stage = "none" /\ Stay
    \/ /\ phase \in {"awaitingInit", "initialising", "closing", "answering", "closed"} /\ Stay

Invalid == \/ (Open /\ Close(4400)) \/ (~Open /\ Stay)
TooLarge == \/ (Open /\ Close(1009)) \/ (~Open /\ Stay)
Shutdown == \/ (Open /\ Close(1001)) \/ (~Open /\ Stay)
SubprotocolNotAcceptable == phase = "awaitingInit" /\ Close(4406)
InitTimeout == phase = "awaitingInit" /\ Close(4408)

\* The peer goes away (end of stream, error): Action::Release.
PeerCloses ==
    /\ phase /= "closed"
    /\ phase' = "closed"
    /\ CancelAll
    /\ UNCHANGED <<code, acked, nextSerial, events, last, bad>>

\* The peer's close frame (Event::CloseReceived, Action::Answer): every
\* operation is cancelled and nothing more is written; the socket's reply
\* is flushed (CloseSent).
PeerCloseFrame ==
    /\ Open
    /\ phase' = "answering"
    /\ CancelAll
    /\ UNCHANGED <<code, acked, nextSerial, events, last, bad>>

\* Our close frame (or, answering, the socket's reply) is out, or the close
\* timeout gave up on the peer.
CloseSent ==
    /\ phase \in {"closing", "answering"}
    /\ phase' = "closed"
    /\ UNCHANGED <<code, acked, ops, nextSerial, opState, events, cancelled, last, bad>>

-----------------------------------------------------------------------------
\* In-connection operation polling (Connection::poll_next_op): only while
\* `phase = "ready"`, once the socket is ready, pulling and writing atomically.

PollOp(id) ==
    /\ phase = "ready"
    /\ ops[id].stage /= "none"
    /\ LET s == ops[id].serial IN
       \/ /\ opState[s] = "setup"
          /\ \/ \* Context hook or Server::subscribe failed -> error frame, slot removed.
                /\ bad' = [cancel |-> bad.cancel \/ s \in cancelled,
                           last |-> bad.last \/ s \in last,
                           ack |-> bad.ack \/ ~acked]
                /\ ops' = [ops EXCEPT ![id] = None]
                /\ opState' = [opState EXCEPT ![s] = "finished"]
                /\ last' = last \cup {s}
                /\ UNCHANGED events
             \/ \* Subscribed -> streaming.
                /\ opState' = [opState EXCEPT ![s] = "streaming"]
                /\ UNCHANGED <<ops, events, last, bad>>
       \/ /\ opState[s] = "streaming"
          /\ bad' = [cancel |-> bad.cancel \/ s \in cancelled,
                     last |-> bad.last \/ s \in last,
                     ack |-> bad.ack \/ ~acked]
          /\ \/ \* A response -> next frame.
                /\ events[s] < MaxEvents
                /\ ops' = [ops EXCEPT ![id].stage = "streaming"]
                /\ events' = [events EXCEPT ![s] = @ + 1]
                /\ UNCHANGED <<opState, last>>
             \/ \* Source ended (complete) or panicked (error) -> slot removed.
                /\ ops' = [ops EXCEPT ![id] = None]
                /\ opState' = [opState EXCEPT ![s] = "finished"]
                /\ last' = last \cup {s}
                /\ UNCHANGED events
    /\ UNCHANGED <<phase, code, acked, nextSerial, cancelled>>

Next ==
    \/ Init_ \/ HookAccepts \/ HookRejects \/ HookPanics
    \/ \E id \in Ids : Subscribe(id) \/ ClientComplete(id) \/ PollOp(id)
    \/ Invalid \/ TooLarge \/ Shutdown \/ SubprotocolNotAcceptable \/ InitTimeout \/ PeerCloses \/ PeerCloseFrame \/ CloseSent

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------

NoFrameAfterCancel == ~bad.cancel
NoFrameAfterLast == ~bad.last
NextOnlyAfterAck == ~bad.ack
OpsOnlyWhenReady == Active /= {} => phase = "ready"
ClosingReleasesAll ==
    phase \in {"closing", "answering", "closed"} => (Active = {} /\ Running = {})
\* A cancelled operation's stream never runs again (its source is dropped).
CancelledStaysDead == \A s \in cancelled : opState[s] \in {"cancelled", "finished"}
CloseCodeMatches ==
    /\ (code = 4401) => ~acked
    /\ (code = 4409) => acked
    /\ (code = 4403 \/ code = 4500) => ~acked
    /\ (code = 4406) => ~acked
    /\ (code = 4408) => ~acked
    /\ (phase \in {"awaitingInit", "initialising", "ready"}) => code = 0

ProbeCancelWhileStreaming ==
    ~(\E s \in cancelled : events[s] > 0 /\ phase = "ready")
ProbeIdReused == ~(\E i \in Ids : ops[i].serial > 1 /\ ops[i].serial - 1 \in last)
ProbeStreaming == ~(\E i \in Ids : ops[i].stage = "streaming")
ProbeAnswering == ~(phase = "answering" /\ cancelled /= {})
Probe4401 == code /= 4401
Probe4403 == code /= 4403
Probe4406 == code /= 4406
Probe4408 == code /= 4408
Probe4409 == code /= 4409
Probe4429 == code /= 4429
Probe4500 == code /= 4500
Probe4400 == code /= 4400
Probe1001 == code /= 1001
Probe1009 == code /= 1009
=============================================================================
