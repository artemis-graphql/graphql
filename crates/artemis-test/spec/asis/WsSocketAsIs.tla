---------------------------- MODULE WsSocketAsIs ----------------------------
\* As-is model of `WsClient` + `Shared` in-memory socket, deferred violation,
\* `subscribed` set, and stash lifecycle (`crates/artemis-test/src/ws/mod.rs`).
\*
\* Copies the real guards and writes verbatim:
\* - `send_message` (`ws/mod.rs:337-344`): inserts `id` into `subscribed`
\*   BEFORE checking `if s.client_gone { return; }`, and never removes `id`
\*   on client `complete`.
\* - `next_for_subscribed` (`ws/mod.rs:533-546`): never removes `id` from
\*   `subscribed` on server `complete` or `error`.
\* - `poll_socket` (`ws/mod.rs:380-386`): clones `s.violation` without
\*   consuming it while incrementing `self.received`, so `close()` (`ws/mod.rs:612`)
\*   panics a second time if the first panic was caught.
\* - `next_for_subscribed` (`ws/mod.rs:511-513`): consumes `WsMessage::Close`
\*   without stashing it, so a subsequent `recv()` misses it.
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS Ids, MaxClientMsgs, MaxServerMsgs

VARIABLES
    clientGone, serverGone,
    toClient, sent, received,
    violation, hadViolation, violationPanics,
    subscribed, activeOps,
    stash, closeSent, closeSeenByNextFor, closeSeenByRecv,
    closed, hungInNextFor, clientMsgs

vars == <<
    clientGone, serverGone,
    toClient, sent, received,
    violation, hadViolation, violationPanics,
    subscribed, activeOps,
    stash, closeSent, closeSeenByNextFor, closeSeenByRecv,
    closed, hungInNextFor, clientMsgs
>>

Init ==
    /\ clientGone = FALSE
    /\ serverGone = FALSE
    /\ toClient = <<>>
    /\ sent = 0
    /\ received = 0
    /\ violation = -1
    /\ hadViolation = FALSE
    /\ violationPanics = 0
    /\ subscribed = {}
    /\ activeOps = {}
    /\ stash = <<>>
    /\ closeSent = FALSE
    /\ closeSeenByNextFor = FALSE
    /\ closeSeenByRecv = FALSE
    /\ closed = FALSE
    /\ hungInNextFor = FALSE
    /\ clientMsgs = 0

HasStashedFor(id) == \E k \in 1..Len(stash) : stash[k].id = id
FirstStashIdx(id) == CHOOSE k \in 1..Len(stash) :
                        stash[k].id = id /\ \A j \in 1..(k - 1) : stash[j].id /= id
RemoveAt(seq, idx) == SubSeq(seq, 1, idx - 1) \o SubSeq(seq, idx + 1, Len(seq))

\* `WsClient::send_message` with Subscribe (`ws/mod.rs:335-349`):
\* Bug 4a: inserts into `subscribed` BEFORE checking `client_gone`.
ClientSubscribe(id) ==
    /\ ~closed
    /\ clientMsgs < MaxClientMsgs
    /\ clientMsgs' = clientMsgs + 1
    /\ subscribed' = subscribed \cup {id}
    /\ IF ~clientGone
       THEN activeOps' = activeOps \cup {id}
       ELSE UNCHANGED activeOps
    /\ UNCHANGED <<clientGone, serverGone, toClient, sent, received,
                   violation, hadViolation, violationPanics,
                   stash, closeSent, closeSeenByNextFor, closeSeenByRecv,
                   closed, hungInNextFor>>

\* `WsClient::complete` -> `send_message` (`ws/mod.rs:457-459`):
\* Bug 4b: never removes `id` from `subscribed`.
ClientCancel(id) ==
    /\ ~closed
    /\ ~clientGone
    /\ id \in activeOps
    /\ clientMsgs < MaxClientMsgs
    /\ clientMsgs' = clientMsgs + 1
    /\ activeOps' = activeOps \ {id}
    /\ UNCHANGED <<clientGone, serverGone, toClient, sent, received,
                   violation, hadViolation, violationPanics, subscribed,
                   stash, closeSent, closeSeenByNextFor, closeSeenByRecv,
                   closed, hungInNextFor>>

\* `WsClient::hang_up` (`ws/mod.rs:352-358`)
ClientHangUp ==
    /\ ~closed
    /\ ~clientGone
    /\ clientGone' = TRUE
    /\ UNCHANGED <<serverGone, toClient, sent, received,
                   violation, hadViolation, violationPanics, subscribed, activeOps,
                   stash, closeSent, closeSeenByNextFor, closeSeenByRecv,
                   closed, hungInNextFor, clientMsgs>>

\* `ServerEnd::start_send` (`ws/mod.rs:135-152`) for an op frame (valid or violating).
ServerSendOp(id, kind, bad) ==
    /\ ~serverGone
    /\ ~clientGone
    /\ ~closeSent
    /\ sent < MaxServerMsgs
    /\ (bad \/ id \in activeOps)
    /\ LET msg == [kind |-> kind, id |-> id] IN
       /\ toClient' = Append(toClient, msg)
       /\ sent' = sent + 1
       /\ IF bad /\ violation = -1
          THEN /\ violation' = sent
               /\ hadViolation' = TRUE
          ELSE UNCHANGED <<violation, hadViolation>>
    /\ UNCHANGED <<clientGone, serverGone, received, violationPanics,
                   subscribed, activeOps, stash, closeSent,
                   closeSeenByNextFor, closeSeenByRecv, closed, hungInNextFor, clientMsgs>>

\* `ServerEnd::start_send` for a `Close` frame (`ws/mod.rs:135-152`).
ServerSendClose ==
    /\ ~serverGone
    /\ ~clientGone
    /\ ~closeSent
    /\ sent < MaxServerMsgs
    /\ toClient' = Append(toClient, [kind |-> "close", id |-> "-"])
    /\ sent' = sent + 1
    /\ closeSent' = TRUE
    /\ UNCHANGED <<clientGone, serverGone, received, violation, hadViolation, violationPanics,
                   subscribed, activeOps, stash, closeSeenByNextFor, closeSeenByRecv,
                   closed, hungInNextFor, clientMsgs>>

\* `ServerEnd::drop` (`ws/mod.rs:163-171`)
ServerDrop ==
    /\ ~serverGone
    /\ serverGone' = TRUE
    /\ UNCHANGED <<clientGone, toClient, sent, received, violation, hadViolation, violationPanics,
                   subscribed, activeOps, stash, closeSent, closeSeenByNextFor, closeSeenByRecv,
                   closed, hungInNextFor, clientMsgs>>

\* `WsClient::recv` (`ws/mod.rs:367-394`):
\* Pops stash first; else pops `toClient`.
\* Bug 5a: panics on violation without consuming `violation` (`ws/mod.rs:380-386`).
ClientRecv ==
    /\ ~closed
    /\ IF Len(stash) > 0
       THEN LET m == Head(stash) IN
            /\ stash' = Tail(stash)
            /\ closeSeenByRecv' = (closeSeenByRecv \/ m.kind = "close")
            /\ activeOps' = IF m.kind \in {"complete", "error"} THEN activeOps \ {m.id} ELSE activeOps
            /\ UNCHANGED <<clientGone, serverGone, toClient, sent, received,
                           violation, hadViolation, violationPanics, subscribed,
                           closeSent, closeSeenByNextFor, closed, hungInNextFor, clientMsgs>>
       ELSE /\ Len(toClient) > 0
            /\ LET m == Head(toClient)
                   idx == received
               IN
               /\ toClient' = Tail(toClient)
               /\ received' = received + 1
               /\ IF violation = idx
                  THEN \* Bug 5a: violation is cloned, NOT consumed!
                       /\ violationPanics' = IF violationPanics < 2 THEN violationPanics + 1 ELSE 2
                       /\ UNCHANGED <<activeOps, closeSeenByRecv>>
                  ELSE /\ closeSeenByRecv' = (closeSeenByRecv \/ m.kind = "close")
                       /\ activeOps' = IF m.kind \in {"complete", "error"} THEN activeOps \ {m.id} ELSE activeOps
                       /\ UNCHANGED violationPanics
            /\ UNCHANGED <<clientGone, serverGone, sent, violation, hadViolation,
                           subscribed, stash, closeSent, closeSeenByNextFor,
                           closed, hungInNextFor, clientMsgs>>

\* `WsClient::next_for` (`ws/mod.rs:486-550`):
\* Guard (`ws/mod.rs:490`): `id \in subscribed`.
\* Bug 4b: never removes `id` from `subscribed` on `complete` / `error`.
\* Bug 5a: `poll_socket` does not consume `violation`.
\* Bug 5b: `Close` is consumed without stashing (`ws/mod.rs:511-513`).
ClientNextFor(id) ==
    /\ ~closed
    /\ id \in subscribed
    /\ IF HasStashedFor(id)
       THEN LET idx == FirstStashIdx(id)
                m == stash[idx]
            IN
            /\ stash' = RemoveAt(stash, idx)
            /\ activeOps' = IF m.kind \in {"complete", "error"} THEN activeOps \ {id} ELSE activeOps
            /\ UNCHANGED <<clientGone, serverGone, toClient, sent, received,
                           violation, hadViolation, violationPanics, subscribed,
                           closeSent, closeSeenByNextFor, closeSeenByRecv,
                           closed, hungInNextFor, clientMsgs>>
       ELSE IF Len(toClient) > 0
       THEN LET m == Head(toClient)
                idx == received
            IN
            /\ toClient' = Tail(toClient)
            /\ received' = received + 1
            /\ IF violation = idx
               THEN /\ violationPanics' = IF violationPanics < 2 THEN violationPanics + 1 ELSE 2
                    /\ UNCHANGED <<activeOps, stash, closeSeenByNextFor>>
               ELSE IF m.kind = "close"
               THEN \* Bug 5b: returns Closed(Some(close)) without stashing it!
                    /\ closeSeenByNextFor' = TRUE
                    /\ UNCHANGED <<activeOps, stash, violationPanics>>
               ELSE IF m.id = id
               THEN /\ activeOps' = IF m.kind \in {"complete", "error"} THEN activeOps \ {id} ELSE activeOps
                    /\ UNCHANGED <<stash, closeSeenByNextFor, violationPanics>>
               ELSE /\ stash' = Append(stash, m)
                    /\ UNCHANGED <<activeOps, closeSeenByNextFor, violationPanics>>
            /\ UNCHANGED <<clientGone, serverGone, sent, violation, hadViolation,
                           subscribed, closeSent, closeSeenByRecv, closed, hungInNextFor, clientMsgs>>
       ELSE \* Neither stash nor toClient has a message.
            \* If the server is still alive and this op is NOT active, `next_for` hangs forever!
            /\ ~serverGone
            /\ id \notin activeOps
            /\ hungInNextFor' = TRUE
            /\ UNCHANGED <<clientGone, serverGone, toClient, sent, received,
                           violation, hadViolation, violationPanics, subscribed, activeOps,
                           stash, closeSent, closeSeenByNextFor, closeSeenByRecv,
                           closed, clientMsgs>>

\* `WsClient::close` (`ws/mod.rs:607-616`)
ClientClose ==
    /\ ~closed
    /\ closed' = TRUE
    /\ clientGone' = TRUE
    /\ serverGone' = TRUE
    /\ IF violation /= -1
       THEN /\ violation' = -1
            /\ violationPanics' = IF violationPanics < 2 THEN violationPanics + 1 ELSE 2
       ELSE UNCHANGED <<violation, violationPanics>>
    /\ UNCHANGED <<toClient, sent, received, hadViolation, subscribed, activeOps,
                   stash, closeSent, closeSeenByNextFor, closeSeenByRecv,
                   hungInNextFor, clientMsgs>>

Next ==
    \/ \E id \in Ids : ClientSubscribe(id) \/ ClientCancel(id) \/ ClientNextFor(id)
    \/ ClientHangUp
    \/ \E id \in Ids, kind \in {"next", "complete", "error"}, bad \in BOOLEAN :
          ServerSendOp(id, kind, bad)
    \/ ServerSendClose
    \/ ServerDrop
    \/ ClientRecv
    \/ ClientClose

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
TypeOK ==
    /\ clientGone \in BOOLEAN
    /\ serverGone \in BOOLEAN
    /\ sent \in 0..MaxServerMsgs
    /\ received \in 0..MaxServerMsgs
    /\ violation \in -1..MaxServerMsgs
    /\ violationPanics \in 0..2
    /\ subscribed \subseteq Ids
    /\ activeOps \subseteq Ids

\* Bug 4a & 4b: `next_for` must not pass the W-12 guard and hang on an unsubscribed/finished/cancelled op.
NoNextForHang == ~hungInNextFor

\* Bug 5a: a single protocol violation must never panic twice (once in poll_socket, once in close).
ViolationReportedAtMostOnce == violationPanics <= 1

\* Bug 5b: if `next_for` saw `WsMessage::Close`, a subsequent `recv()` must still be able to observe it
\* (not find both `stash` and `toClient` empty without `recv()` having seen `Close`).
CloseNotLostToRecv ==
    (closeSeenByNextFor /\ serverGone /\ Len(toClient) = 0 /\ Len(stash) = 0) => closeSeenByRecv

ProbeViolationCaught == ~(violationPanics = 1)
ProbeStashed == ~(Len(stash) >= 1)
ProbeClosedCleanly == ~(closed /\ ~hadViolation)
=============================================================================
