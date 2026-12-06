---------------------------- MODULE SseResponse ----------------------------
\* Model of one GraphQL-over-SSE response body (src/sse.rs), after the HTTP
\* request lifecycle (HttpRequest.tla) reached Reply::EventStream: the body
\* is one `SseStage`, moved only by `sse_transition(stage, event)`:
\*   Opening  --Polled-->    Streaming   writes the opening `:` comment
\*   Streaming --Response--> Streaming   writes `event: next`
\*   Streaming --KeepAlive--> Streaming  writes a `:` comment
\*   Streaming --Ended-->    Done        writes `event: complete`
\*   Opening | Streaming --Dropped--> Aborted   (the client went away)
\*   Done --Dropped--> Done
\* Pinned by sse::tests::transition_agrees_with_the_model_on_every_pair.
\*
\* The body is polled by the HTTP connection only when it can take more
\* (hyper polls a body frame by frame); the response stream yields a
\* response, ends (or panics, which ends it after one error response), or
\* is pending, in which case the keep-alive interval may tick; the client
\* may disconnect at any time, dropping the body. "GraphQL over SSE" is the
\* graphql-sse protocol. Checked:
\*   CompleteIsLast   nothing is written after `complete`, and `complete`
\*                    is written at most once.
\*   NextNeedsOpen    every `next` follows the opening comment.
\*   AbortDropsSource after a drop the response stream (and source) is gone.
\*   DoneIsComplete   a body that ended normally wrote `complete` last
\*                    (EventSource listeners need it; GraphQL over SSE
\*                    "complete" event).
\*   PullsBounded     the source is pulled only when the body is polled:
\*                    each poll writes at most one event.
EXTENDS Naturals, Sequences

CONSTANTS MaxEvents

VARIABLES stage, written, sourceAlive, pulled, polls

vars == <<stage, written, sourceAlive, pulled, polls>>

Stages == {"opening", "streaming", "done", "aborted"}
Writes == {"comment", "next", "complete"}

TypeOK ==
    /\ stage \in Stages
    /\ written \in Seq(Writes)
    /\ sourceAlive \in BOOLEAN
    /\ pulled \in 0..MaxEvents
    /\ polls \in Nat

Init ==
    /\ stage = "opening" /\ written = << >> /\ sourceAlive = TRUE
    /\ pulled = 0 /\ polls = 0

Emit(st, w) == stage' = st /\ written' = Append(written, w)

\* One poll of the body by the HTTP connection.
Poll ==
    /\ stage \in {"opening", "streaming"}
    /\ Len(written) < MaxEvents + 4
    /\ polls' = polls + 1
    /\ \/ /\ stage = "opening"
          /\ Emit("streaming", "comment")
          /\ UNCHANGED <<sourceAlive, pulled>>
       \/ /\ stage = "streaming" /\ pulled < MaxEvents     \* a response
          /\ Emit("streaming", "next")
          /\ pulled' = pulled + 1
          /\ UNCHANGED sourceAlive
       \/ /\ stage = "streaming"                           \* ended / panicked
          /\ Emit("done", "complete")
          /\ sourceAlive' = FALSE
          /\ UNCHANGED pulled
       \/ /\ stage = "streaming"                           \* pending, tick
          /\ Emit("streaming", "comment")
          /\ UNCHANGED <<sourceAlive, pulled>>

\* The client disconnects: the body (and the response stream in it) is
\* dropped.
Drop ==
    /\ stage /= "aborted"
    /\ stage' = IF stage = "done" THEN "done" ELSE "aborted"
    /\ sourceAlive' = FALSE
    /\ UNCHANGED <<written, pulled, polls>>

Next == Poll \/ Drop \/ (stage \in {"done", "aborted"} /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
Last == IF written = << >> THEN "none" ELSE written[Len(written)]
Count(w) == Len(SelectSeq(written, LAMBDA x : x = w))

CompleteIsLast == Count("complete") <= 1 /\ (Count("complete") = 1 => Last = "complete")
NextNeedsOpen == \A i \in 1..Len(written) : written[i] = "next" => (i > 1 /\ written[1] = "comment")
AbortDropsSource == stage \in {"aborted", "done"} => ~sourceAlive
DoneIsComplete == stage = "done" => Last = "complete"
PullsBounded == pulled <= polls
NeverBoth == ~(stage = "aborted" /\ Count("complete") = 1)

ProbeDone == stage /= "done"
ProbeAborted == ~(stage = "aborted" /\ pulled > 0)
ProbeKeepAlive == ~(\E i \in 2..Len(written) : written[i] = "comment")
=============================================================================
