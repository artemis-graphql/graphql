---------------------------- MODULE MultipartBody ----------------------------
\* Model of one `multipart/mixed` incremental delivery response body
\* (src/multipart.rs), after the HTTP request lifecycle (HttpRequest.tla)
\* reached Reply::Multipart: the `200` status and headers are sent, then the
\* body is one `PartStage`, moved only by `part_transition(stage, event)`:
\*   Streaming --Payload-->  Streaming   writes a part (`\r\n---\r\n`, the
\*                                       part's `Content-Type`, the JSON)
\*   Streaming --Ended-->    Done        writes the close delimiter
\*                                       `\r\n-----\r\n`, drops the stream
\*   Streaming --Shutdown--> Done        (Fixes) the same, when the
\*                                       server's Shutdown was triggered
\*   Streaming --Dropped-->  Aborted     the client went away
\*   Done --Dropped--> Done
\* Pinned by multipart::tests::transition_table_is_pinned (every pair of
\* the 3 x 4 table).
\*
\* The body is polled by hyper only when it can take another frame. The
\* response stream (Server::execute_incremental's) yields the initial
\* payload, subsequent payloads (`hasNext: true`), a last payload
\* (`hasNext: false`) and then ends; it may instead be pending (the next
\* deferred result is not ready, possibly forever: an endless `@stream`),
\* or panic, which the body turns into one last part carrying an error (the
\* stream is gone after a panic). The client may disconnect at any point,
\* dropping the body: before the first part, between parts, after the
\* close delimiter.
\*
\* `Fixes = FALSE` (asis/MultipartBodyAsIs.cfg) is PR #39's body, which did
\* not watch the server's Shutdown (T-1): `ShutdownEnds` fails, so
\* `axum::serve`'s graceful shutdown waited for a multipart response whose
\* deferred or streamed work never finished. `Fixes = TRUE`
\* (MultipartBody.cfg) checks the shutdown signal before the response
\* stream, like the SSE body (SseResponse.tla).
\*
\* Checked:
\*   CloseIsLast       the close delimiter is written at most once, and
\*                     nothing after it.
\*   DoneIsClosed      a body that ended (normally, after a panic or on
\*                     shutdown) wrote the close delimiter last.
\*   NeverBoth         an aborted body never wrote the close delimiter.
\*   EndDropsStream    Done and Aborted hold no response stream (all
\*                     pending deferred / streamed work is dropped with it).
\*   PullsBounded      the stream is pulled only when the body is polled
\*                     (one frame per poll: no buffering ahead of hyper).
\*   NothingAfterLast  no part follows the payload with `hasNext: false`;
\*                     the close delimiter does, on the next poll.
\*   FirstIsInitial    the first part is the initial payload (`data`).
\*   ShutdownEnds      once the Shutdown is triggered, a body that hyper
\*                     polls ends.
EXTENDS Naturals, Sequences

CONSTANTS Fixes, MaxParts

VARIABLES stage, written, streamAlive, yielded, polls, shutdown, lastSeen

vars == <<stage, written, streamAlive, yielded, polls, shutdown, lastSeen>>

\* "initial_last": the single, complete result (no active directive, or
\* nothing was pending after the initial result).
Writes == {"initial", "initial_last", "subsequent", "last", "error", "close"}

TypeOK ==
    /\ stage \in {"streaming", "done", "aborted"}
    /\ written \in Seq(Writes)
    /\ streamAlive \in BOOLEAN
    /\ yielded \in 0..MaxParts
    /\ polls \in Nat
    /\ shutdown \in BOOLEAN
    /\ lastSeen \in BOOLEAN

Init ==
    /\ stage = "streaming" /\ written = << >> /\ streamAlive = TRUE
    /\ yielded = 0 /\ polls = 0 /\ shutdown = FALSE /\ lastSeen = FALSE

Write(st, w) == stage' = st /\ written' = Append(written, w)

\* One poll of the body by hyper: the stream's outcome. With the fix, the
\* shutdown signal is checked first (PollShutdown).
Poll ==
    /\ stage = "streaming"
    /\ Fixes => ~shutdown
    /\ Len(written) < MaxParts + 2
    /\ polls' = polls + 1
    /\ UNCHANGED shutdown
    /\ \/ /\ streamAlive /\ ~lastSeen /\ yielded < MaxParts     \* a payload
          /\ \E kind \in IF yielded = 0 THEN {"initial", "initial_last"} ELSE {"subsequent", "last"} :
                /\ Write("streaming", kind)
                /\ lastSeen' = (kind \in {"last", "initial_last"})
          /\ yielded' = yielded + 1
          /\ UNCHANGED streamAlive
       \/ /\ streamAlive /\ lastSeen                         \* ended
          /\ Write("done", "close")
          /\ streamAlive' = FALSE
          /\ UNCHANGED <<yielded, lastSeen>>
       \/ /\ streamAlive /\ ~lastSeen                        \* panicked
          /\ Write("streaming", "error")
          /\ streamAlive' = FALSE
          /\ UNCHANGED <<yielded, lastSeen>>
       \/ /\ ~streamAlive                                    \* after a panic: None
          /\ Write("done", "close")
          /\ UNCHANGED <<streamAlive, yielded, lastSeen>>

\* Pending: nothing is written; the stream keeps the waker. Modelled as the
\* absence of a step (a source that never produces never enables Poll's
\* payload branch: hyper just waits). See ShutdownEnds.

PollShutdown ==
    /\ Fixes /\ stage = "streaming" /\ shutdown
    /\ polls' = polls + 1
    /\ Write("done", "close")
    /\ streamAlive' = FALSE
    /\ UNCHANGED <<yielded, shutdown, lastSeen>>

Trigger == ~shutdown /\ shutdown' = TRUE /\ UNCHANGED <<stage, written, streamAlive, yielded, polls, lastSeen>>

Drop ==
    /\ stage /= "aborted"
    /\ stage' = IF stage = "done" THEN "done" ELSE "aborted"
    /\ streamAlive' = FALSE
    /\ UNCHANGED <<written, yielded, polls, shutdown, lastSeen>>

\* The source may stop producing for ever (an endless deferred field or
\* stream): Poll is not fair; only the shutdown poll is (hyper polls a body
\* whose waker fired, and the Shutdown wakes it).
Next == Poll \/ PollShutdown \/ Trigger \/ Drop \/ (stage \in {"done", "aborted"} /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(PollShutdown)

-----------------------------------------------------------------------------
Last == IF written = << >> THEN "none" ELSE written[Len(written)]
Count(w) == Len(SelectSeq(written, LAMBDA x : x = w))

CloseIsLast == Count("close") <= 1 /\ (Count("close") = 1 => Last = "close")
DoneIsClosed == stage = "done" => Last = "close"
NeverBoth == ~(stage = "aborted" /\ Count("close") = 1)
EndDropsStream == stage \in {"done", "aborted"} => ~streamAlive
PullsBounded == Len(written) <= polls
NothingAfterLast ==
    \A i \in 1..Len(written) : written[i] \in {"last", "initial_last"} =>
        \A j \in (i + 1)..Len(written) : written[j] = "close"
FirstIsInitial ==
    \A i \in 1..Len(written) : written[i] \in {"initial", "initial_last"} <=> i = 1 /\ written[1] \notin {"error", "close"}

ShutdownEnds == (shutdown /\ stage = "streaming") ~> stage \in {"done", "aborted"}

ProbeClosedNormally == ~(stage = "done" /\ Count("last") = 1)
ProbeSinglePart == ~(stage = "done" /\ written = <<"initial_last", "close">>)
ProbeClosedOnShutdown == ~(stage = "done" /\ shutdown /\ Count("last") = 0 /\ Count("error") = 0)
ProbePanicPart == ~(stage = "done" /\ Count("error") = 1)
ProbeAbortedMidStream == ~(stage = "aborted" /\ Count("subsequent") > 0)
ProbeAbortedBeforeFirst == ~(stage = "aborted" /\ written = << >>)
=============================================================================
