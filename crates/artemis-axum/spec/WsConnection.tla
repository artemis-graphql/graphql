---------------------------- MODULE WsConnection ----------------------------
\* Model of one graphql-transport-ws connection (src/ws/connection.rs) with
\* its operations, driven by the tables in src/ws/lifecycle.rs:
\* `transition(phase, event)` (the connection) and `op_transition(stage,
\* event)` (each operation). "PROTOCOL.md" is graphql-ws's protocol
\* document.
\*
\* The connection task is one process: it reads client messages, runs the
\* timers and the init hook, and writes frames. Each operation is a task of
\* its own that produces one frame at a time into a channel and waits until
\* the connection accepted it (`Notify`) before pulling its next event. The
\* connection picks queued frames in any order (tasks run concurrently) and,
\* at the moment of writing, keeps a frame only if the operation that made
\* it (same id, same serial) is still registered or streaming.
\*
\* The model lets the client send any message at any time (including after
\* the server started closing), the timers fire, the hook answer either
\* way, tasks interleave arbitrarily with the connection, and the peer
\* disappear. It checks:
\*   NoFrameAfterCancel   PROTOCOL.md "Complete": once the server handled
\*                        the client's complete, no frame of that operation
\*                        is written, even one already queued.
\*   NoFrameAfterLast     nothing follows an operation's complete or error.
\*   OneFrameQueuedPerOp  backpressure: an operation holds at most one frame
\*                        the socket has not taken.
\*   OpsOnlyWhenReady     operations exist only on an acknowledged
\*                        connection (4401 before).
\*   ClosingReleasesAll   once closing or closed, no operation is
\*                        registered and every source is dropped.
\*   NextOnlyAfterAck     no operation frame is written before connection_ack.
\*   CloseCodeMatches     each close code is sent for its reason only.
\* Probes (expected to be listed as violated) show every close code, a
\* dropped queued frame and id reuse are reachable.
EXTENDS Naturals, FiniteSets

CONSTANTS Ids, MaxSerial, MaxEvents, MaxOps

Serials == 1..MaxSerial
OpStages == {"none", "registered", "streaming"}
TaskStates == {"idle", "setup", "emitting", "waiting", "finished", "aborted"}
Kinds == {"next", "error", "complete"}
Codes == {0, 1001, 1009, 4400, 4401, 4403, 4408, 4409, 4429, 4500}
Phases == {"awaitingInit", "initialising", "ready", "closing", "answering", "closed"}

VARIABLES
    phase,      \* the connection's Phase
    code,       \* the close code chosen (0 until closing)
    acked,      \* connection_ack was written
    ops,        \* id -> [serial, stage]: the connection's operation table
    nextSerial, \* the serial the next operation gets
    task,       \* serial -> its task's state
    events,     \* serial -> events its source produced so far
    chan,       \* frames produced by tasks, not yet taken by the connection
    cancelled,  \* serials cancelled (client complete or connection closing)
    last,       \* serials whose complete / error was written
    owner,      \* serial -> the id it was registered under
    bad         \* [cancel, last, ack]: a write the properties forbid

vars == <<phase, code, acked, ops, nextSerial, task, events, chan, cancelled, last, owner, bad>>

None == [serial |-> 0, stage |-> "none"]
Frame(id, s, k) == [id |-> id, serial |-> s, kind |-> k]

TypeOK ==
    /\ phase \in Phases
    /\ code \in Codes
    /\ acked \in BOOLEAN
    /\ ops \in [Ids -> [serial : 0..MaxSerial, stage : OpStages]]
    /\ nextSerial \in 1..(MaxSerial + 1)
    /\ task \in [Serials -> TaskStates]
    /\ events \in [Serials -> 0..MaxEvents]
    /\ chan \subseteq [id : Ids, serial : Serials, kind : Kinds]
    /\ cancelled \subseteq Serials
    /\ last \subseteq Serials
    /\ owner \in [Serials -> Ids \cup {"?"}]
    /\ bad \in [cancel : BOOLEAN, last : BOOLEAN, ack : BOOLEAN]

Init ==
    /\ phase = "awaitingInit" /\ code = 0 /\ acked = FALSE
    /\ ops = [i \in Ids |-> None]
    /\ nextSerial = 1
    /\ task = [s \in Serials |-> "idle"]
    /\ events = [s \in Serials |-> 0]
    /\ chan = {}
    /\ cancelled = {} /\ last = {}
    /\ owner = [s \in Serials |-> "?"]
    /\ bad = [cancel |-> FALSE, last |-> FALSE, ack |-> FALSE]

Open == phase \in {"awaitingInit", "initialising", "ready"}
Active == {i \in Ids : ops[i].stage /= "none"}
Running == {s \in Serials : task[s] \in {"setup", "emitting", "waiting"}}

\* cancel_all: every operation's task is aborted (its response stream and
\* source dropped), frames already produced are discarded.
CancelAll ==
    /\ ops' = [i \in Ids |-> None]
    /\ task' = [s \in Serials |-> IF task[s] \in {"setup", "emitting", "waiting"}
                                    THEN "aborted" ELSE task[s]]
    /\ cancelled' = cancelled \cup {ops[i].serial : i \in Active}
    /\ chan' = {}

\* Begin closing with `c` (Action::Close).
Close(c) ==
    /\ phase' = "closing" /\ code' = c
    /\ CancelAll
    /\ UNCHANGED <<acked, nextSerial, events, last, owner, bad>>

Stay == UNCHANGED vars

-----------------------------------------------------------------------------
\* Client messages and other events, per lifecycle::transition.

Init_ ==
    \/ /\ phase = "awaitingInit"
       /\ phase' = "initialising"
       /\ UNCHANGED <<code, acked, ops, nextSerial, task, events, chan, cancelled, last, owner, bad>>
    \/ /\ phase \in {"initialising", "ready"} /\ Close(4429)
    \/ /\ phase \in {"closing", "answering", "closed"} /\ Stay

HookAccepts ==
    /\ phase = "initialising"
    /\ phase' = "ready" /\ acked' = TRUE   \* the ack is queued first
    /\ UNCHANGED <<code, ops, nextSerial, task, events, chan, cancelled, last, owner, bad>>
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
       /\ task' = [task EXCEPT ![nextSerial] = "setup"]
       /\ owner' = [owner EXCEPT ![nextSerial] = id]
       /\ nextSerial' = nextSerial + 1
       /\ UNCHANGED <<phase, code, acked, events, chan, cancelled, last, bad>>
    \/ /\ phase \in {"closing", "answering", "closed"} /\ Stay

\* Action::Cancel: the operation's task is aborted; frames it queued stay in
\* the channel and are dropped when taken.
ClientComplete(id) ==
    \/ /\ phase = "ready" /\ ops[id].stage /= "none"
       /\ ops' = [ops EXCEPT ![id] = None]
       /\ task' = [task EXCEPT ![ops[id].serial] = "aborted"]
       /\ cancelled' = cancelled \cup {ops[id].serial}
       /\ UNCHANGED <<phase, code, acked, nextSerial, events, chan, last, owner, bad>>
    \/ /\ phase = "ready" /\ ops[id].stage = "none" /\ Stay
    \/ /\ phase \in {"awaitingInit", "initialising", "closing", "answering", "closed"} /\ Stay

Invalid == \/ (Open /\ Close(4400)) \/ (~Open /\ Stay)
TooLarge == \/ (Open /\ Close(1009)) \/ (~Open /\ Stay)
Shutdown == \/ (Open /\ Close(1001)) \/ (~Open /\ Stay)
InitTimeout == phase = "awaitingInit" /\ Close(4408)

\* The peer goes away (close frame, end of stream, error): Action::Release.
PeerCloses ==
    /\ phase /= "closed"
    /\ phase' = "closed"
    /\ CancelAll
    /\ UNCHANGED <<code, acked, nextSerial, events, last, owner, bad>>

\* The peer's close frame (Event::CloseReceived, Action::Answer): every
\* operation is cancelled and nothing more is written; the socket's reply
\* is flushed (CloseSent).
PeerCloseFrame ==
    /\ Open
    /\ phase' = "answering"
    /\ CancelAll
    /\ UNCHANGED <<code, acked, nextSerial, events, last, owner, bad>>

\* Our close frame (or, answering, the socket's reply) is out, or the close
\* timeout gave up on the peer.
CloseSent ==
    /\ phase \in {"closing", "answering"}
    /\ phase' = "closed"
    /\ UNCHANGED <<code, acked, ops, nextSerial, task, events, chan, cancelled, last, owner, bad>>

-----------------------------------------------------------------------------
\* Operation tasks (OperationTask::run): the hook and Server::subscribe,
\* then one frame per response, each after the previous one was accepted.

TaskStep(s) ==
    /\ s \in Running
    /\ LET id == owner[s] IN
         \/ /\ task[s] = "setup"
               /\ \/ /\ chan' = chan \cup {Frame(id, s, "error")}   \* request error
                     /\ task' = [task EXCEPT ![s] = "finished"]
                     /\ UNCHANGED events
                  \/ /\ task' = [task EXCEPT ![s] = "emitting"]       \* subscribed
                     /\ UNCHANGED <<chan, events>>
            \/ /\ task[s] = "emitting"
               /\ \/ /\ events[s] < MaxEvents
                     /\ chan' = chan \cup {Frame(id, s, "next")}
                     /\ events' = [events EXCEPT ![s] = @ + 1]
                     /\ task' = [task EXCEPT ![s] = "waiting"]
                  \/ /\ chan' = chan \cup {Frame(id, s, "complete")}   \* source ended
                     /\ task' = [task EXCEPT ![s] = "finished"]
                     /\ UNCHANGED events
                  \/ /\ chan' = chan \cup {Frame(id, s, "error")}      \* a panic
                     /\ task' = [task EXCEPT ![s] = "finished"]
                     /\ UNCHANGED events
    /\ UNCHANGED <<phase, code, acked, ops, nextSerial, cancelled, last, owner, bad>>

-----------------------------------------------------------------------------
\* The connection writes one queued frame (Connection::accept_frame): only
\* while open and only if its operation is still the one that made it and
\* may send; a next lets the task go on, a complete or error frees the id.

Write ==
    /\ phase = "ready"
    /\ \E f \in chan :
         /\ chan' = chan \ {f}
         /\ LET live == ops[f.id].serial = f.serial /\ ops[f.id].stage /= "none" IN
            IF live THEN
              /\ bad' = [cancel |-> bad.cancel \/ f.serial \in cancelled,
                         last |-> bad.last \/ f.serial \in last,
                         ack |-> bad.ack \/ ~acked]
              /\ IF f.kind = "next"
                 THEN /\ ops' = [ops EXCEPT ![f.id].stage = "streaming"]
                      /\ task' = [task EXCEPT ![f.serial] =
                                    IF @ = "waiting" THEN "emitting" ELSE @]
                      /\ UNCHANGED last
                 ELSE /\ ops' = [ops EXCEPT ![f.id] = None]
                      /\ last' = last \cup {f.serial}
                      /\ UNCHANGED task
            ELSE UNCHANGED <<ops, task, last, bad>>   \* dropped
    /\ UNCHANGED <<phase, code, acked, nextSerial, events, cancelled, owner>>

Next ==
    \/ Init_ \/ HookAccepts \/ HookRejects \/ HookPanics
    \/ \E id \in Ids : Subscribe(id) \/ ClientComplete(id)
    \/ Invalid \/ TooLarge \/ Shutdown \/ InitTimeout \/ PeerCloses \/ PeerCloseFrame \/ CloseSent
    \/ \E s \in Serials : TaskStep(s)
    \/ Write

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------

NoFrameAfterCancel == ~bad.cancel
NoFrameAfterLast == ~bad.last
NextOnlyAfterAck == ~bad.ack
OneFrameQueuedPerOp ==
    \A s \in Serials : Cardinality({f \in chan : f.serial = s}) <= 1
OpsOnlyWhenReady == Active /= {} => phase = "ready"
ClosingReleasesAll ==
    phase \in {"closing", "answering", "closed"} => (Active = {} /\ Running = {} /\ chan = {})
\* A cancelled operation's task never runs again (its source is dropped).
CancelledStaysDead == \A s \in cancelled : task[s] \in {"aborted", "finished"}
CloseCodeMatches ==
    /\ (code = 4401) => ~acked
    /\ (code = 4409) => acked
    /\ (code = 4403 \/ code = 4500) => ~acked
    /\ (code = 4408) => ~acked
    /\ (phase \in {"awaitingInit", "initialising", "ready"}) => code = 0

ProbeDroppedQueuedFrame ==
    ~(\E f \in chan : f.serial \in cancelled /\ phase = "ready")
ProbeIdReused == ~(\E i \in Ids : ops[i].serial > 1 /\ ops[i].serial - 1 \in last)
ProbeStreaming == ~(\E i \in Ids : ops[i].stage = "streaming")
ProbeAnswering == ~(phase = "answering" /\ cancelled /= {})
Probe4401 == code /= 4401
Probe4403 == code /= 4403
Probe4408 == code /= 4408
Probe4409 == code /= 4409
Probe4429 == code /= 4429
Probe4500 == code /= 4500
Probe4400 == code /= 4400
Probe1001 == code /= 1001
Probe1009 == code /= 1009
=============================================================================
