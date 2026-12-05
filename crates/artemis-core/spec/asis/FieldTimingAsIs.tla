--------------------------- MODULE FieldTimingAsIs ---------------------------
\* As-is model (before the fix) of FieldTimingInstrumentation in
\* src/instrumentation.rs: ONE shared `timings: Mutex<Vec<FieldTiming>>` used by
\* every execution that holds the same Arc<FieldTimingInstrumentation>, cleared in
\* on_execute_start and snapshotted in on_execute_end. Executions run concurrently
\* (any interleaving of their hooks) and may be cancelled (future dropped).
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Execs   \* execution ids sharing one instrumentation instance

\* fields each execution resolves (execution 1 resolves two, others one)
Fields == [e \in Execs |-> IF e = 1 THEN 2 ELSE 1]

VARIABLES
    buf,       \* the shared timings Vec, as a sequence of owning execution ids
    phase,     \* per-execution: "idle" | "running" | "ended" | "cancelled"
    pending,   \* per-execution: fields whose on_field_end has not fired yet
    attached   \* per-execution: the `tracing` samples attached at end, or <<>>

vars == <<buf, phase, pending, attached>>

TypeOK ==
    /\ buf \in Seq(Execs)
    /\ phase \in [Execs -> {"idle", "running", "ended", "cancelled"}]
    /\ pending \in [Execs -> Nat]
    /\ attached \in [Execs -> Seq(Execs)]

Init ==
    /\ buf = <<>>
    /\ phase = [e \in Execs |-> "idle"]
    /\ pending = [e \in Execs |-> Fields[e]]
    /\ attached = [e \in Execs |-> <<>>]

\* executor.rs:729 -> FieldTimingInstrumentation::on_execute_start
\* (instrumentation.rs:512): clears the shared Vec. No guard.
ExecuteStart(e) ==
    /\ phase[e] = "idle"
    /\ phase' = [phase EXCEPT ![e] = "running"]
    /\ buf' = <<>>
    /\ UNCHANGED <<pending, attached>>

\* on_field_end (instrumentation.rs:491): pushes onto the shared Vec. No guard.
FieldEnd(e) ==
    /\ phase[e] = "running"
    /\ pending[e] > 0
    /\ buf' = Append(buf, e)
    /\ pending' = [pending EXCEPT ![e] = @ - 1]
    /\ UNCHANGED <<phase, attached>>

\* executor.rs:801 -> on_execute_end (instrumentation.rs:521): attaches
\* `self.timings()`, a snapshot of the whole shared Vec.
ExecuteEnd(e) ==
    /\ phase[e] = "running"
    /\ pending[e] = 0
    /\ phase' = [phase EXCEPT ![e] = "ended"]
    /\ attached' = [attached EXCEPT ![e] = buf]
    /\ UNCHANGED <<buf, pending>>

\* Client disconnect: the execution future is dropped. No hook runs.
Cancel(e) ==
    /\ phase[e] = "running"
    /\ phase' = [phase EXCEPT ![e] = "cancelled"]
    /\ UNCHANGED <<buf, pending, attached>>

Done == /\ \A e \in Execs : phase[e] \in {"ended", "cancelled"}
        /\ UNCHANGED vars

Next == Done \/ \E e \in Execs :
    ExecuteStart(e) \/ FieldEnd(e) \/ ExecuteEnd(e) \/ Cancel(e)

Spec == Init /\ [][Next]_vars

----------------------------------------------------------------------------
Count(s, e) == Cardinality({i \in 1..Len(s) : s[i] = e})

\* A response's tracing never contains another request's fields.
NoForeignSamples ==
    \A e \in Execs : \A i \in 1..Len(attached[e]) : attached[e][i] = e
\* A response's tracing contains every one of its own fields.
NoLostSamples ==
    \A e \in Execs : phase[e] = "ended" => Count(attached[e], e) = Fields[e]

ProbeEnded     == ~(\A e \in Execs : phase[e] = "ended")
ProbeCancelled == \A e \in Execs : phase[e] # "cancelled"
=============================================================================
