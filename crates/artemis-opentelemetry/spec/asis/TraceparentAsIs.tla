--------------------------- MODULE TraceparentAsIs ---------------------------
\* As-is model (origin/main 870fa62) of W3cTraceContextPropagator's
\* `extract_span_context` (src/propagation.rs:98-136). The header is split
\* on '-'; each field is checked for uppercase and length only where the
\* code checks it, then parsed with `u8::from_str_radix` /
\* `TraceId::from_hex` / `SpanId::from_hex`, which are `from_str_radix`:
\* they accept any non-empty run of hex digits of either case, with an
\* optional leading '+', and overflow only on significant digits.
\* A field is abstracted to its shape: length class against the W3C length
\* ("short", "exact", "long" with a leading zero so it still fits), a
\* leading '+', and an uppercase hex digit. Init chooses every header built
\* from these shapes; the invariant is the W3C Trace Context grammar
\* (version 00: exactly `2HEXDIG "-" 32HEXDIG "-" 16HEXDIG "-" 2HEXDIG`,
\* lowercase; ids not all zero; version ff invalid).
EXTENDS Naturals

Lens   == {"short", "exact", "long"}
Shapes == [len : Lens, plus : BOOLEAN, upper : BOOLEAN]
Versions == {"00", "01", "ff"}

VARIABLES version, f, extra, zeroIds

vars == <<version, f, extra, zeroIds>>

Init ==
    /\ version \in Versions          \* value of the version field when it parses
    /\ f \in [0..3 -> Shapes]        \* version, trace-id, parent-id, flags
    /\ extra \in BOOLEAN             \* a fifth '-' field
    /\ zeroIds \in BOOLEAN           \* trace-id or parent-id all zeros

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

\* from_str_radix(s, 16) on a field of this shape succeeds
Parses(s) == TRUE   \* every shape above is a (possibly signed) hex run that fits

\* extract_span_context, line by line
AsIsAccepts ==
    /\ f[0].len = "exact" /\ ~f[0].upper                       \* l. 108
    /\ Parses(f[0]) /\ version # "ff"                         \* l. 111-112 (MAX_VERSION 254)
    /\ ~(version = "00" /\ extra)                             \* l. 112
    /\ ~f[1].upper /\ Parses(f[1])                            \* l. 115-118, no length check
    /\ ~f[2].upper /\ Parses(f[2])                            \* l. 119-122, no length check
    /\ f[3].len = "exact" /\ ~f[3].upper /\ Parses(f[3])      \* l. 123-126
    /\ ~zeroIds                                               \* l. 135 is_valid()

W3cValid ==
    /\ \A i \in 0..3 : f[i].len = "exact" /\ ~f[i].plus /\ ~f[i].upper
    /\ version # "ff"
    /\ ~(version = "00" /\ extra)
    /\ ~zeroIds

AcceptsOnlyValid == AsIsAccepts => W3cValid
AcceptsEveryValid == W3cValid => AsIsAccepts

ProbeAccepted == ~AsIsAccepts
ProbeFutureVersionWithExtra == ~(AsIsAccepts /\ version = "01" /\ extra)
=============================================================================
