--------------------------- MODULE StringScanAsIs ---------------------------
\* Model of the single-line string literal scanner AS IT WAS (lexer.rs at
\* 04049f1). Kept as evidence; see ../StringScan.tla for the fix.
\*
\* Lexer::lex_string (fast path, lexer.rs:820-840) hands any string with an
\* escape or a bad byte to lex_string_slow (lexer.rs:843-915), whose lifecycle
\* is implicit in `first_error: Option<Box<ParseError>>` plus `self.pos`:
\*   Clean    first_error = None      keep scanning
\*   Poisoned first_error = Some(e)   keep scanning to find the end, report e
\*   Closed / Unterminated            return
\* Escapes are validated by validate_string_escape (lexer.rs:917-951) and
\* validate_unicode_escape (lexer.rs:955-1040), which BUILD a Box<ParseError>
\* (with an O(position) Location scan) for every bad escape, whether or not a
\* first error is already held.
\*
\* The body after the opening quote is an abstract sequence of lexemes:
\*   "safe"    a run of STRING_SAFE bytes                     lexer.rs:850-856
\*   "close"   `"`                                            lexer.rs:858-867
\*   "nl"      `\n` or `\r`                                   lexer.rs:868-878
\*   "escOk"   a valid escape                                 lexer.rs:879-880
\*   "escBad"  an invalid escape (EscapeOutcome::Error)       lexer.rs:881-885
\*   "escEol"  `\` at end of line/input (Unterminated)        lexer.rs:886-888
\*   "ctrl"    a control character                            lexer.rs:890-901
\* Running off the end of the sequence is end of input (lexer.rs:905-913).
EXTENDS Naturals, Sequences

CONSTANTS MaxLen

Lexemes == {"safe", "close", "nl", "escOk", "escBad", "escEol", "ctrl"}
Bodies == UNION { [1..n -> Lexemes] : n \in 0..MaxLen }
Errors == {"esc", "ctrl", "unterminated"}

VARIABLES
    src,        \* the literal body (fixed per run)
    i,          \* next lexeme (self.pos)
    first,      \* first_error: "none" or its kind
    result,     \* "scanning" | "ok" | an error kind returned
    raised,     \* ghost: number of errors the literal contains
    firstSeen,  \* ghost: kind of the first error met ("none" until one)
    built       \* ghost: ParseError values constructed

vars == <<src, i, first, result, raised, firstSeen, built>>

TypeOK ==
    /\ src \in Bodies
    /\ i \in 1..(MaxLen + 1)
    /\ first \in {"none"} \cup Errors
    /\ result \in {"scanning", "ok"} \cup Errors
    /\ raised \in 0..(MaxLen + 1)
    /\ firstSeen \in {"none"} \cup Errors
    /\ built \in 0..(MaxLen + 1)

Init ==
    /\ src \in Bodies
    /\ i = 1 /\ first = "none" /\ result = "scanning"
    /\ raised = 0 /\ firstSeen = "none" /\ built = 0

Scanning == result = "scanning"
Cur == src[i]
Seen(k) == /\ raised' = raised + 1
           /\ firstSeen' = IF firstSeen = "none" THEN k ELSE firstSeen

Step ==
    /\ Scanning /\ i <= Len(src)
    /\ i' = i + 1 /\ UNCHANGED src
    /\ CASE Cur \in {"safe", "escOk"} ->
              UNCHANGED <<first, result, raised, firstSeen, built>>
         [] Cur = "close" ->                                   \* lexer.rs:858-867
              /\ result' = IF first = "none" THEN "ok" ELSE first
              /\ UNCHANGED <<first, raised, firstSeen, built>>
         [] Cur = "nl" ->                                      \* lexer.rs:868-878
              /\ result' = IF first = "none" THEN "unterminated" ELSE first
              /\ built' = IF first = "none" THEN built + 1 ELSE built
              /\ Seen("unterminated")
              /\ UNCHANGED first
         [] Cur = "escBad" ->                                  \* built always
              /\ built' = built + 1
              /\ first' = IF first = "none" THEN "esc" ELSE first
              /\ Seen("esc")
              /\ UNCHANGED result
         [] Cur = "escEol" ->                                  \* built always
              /\ built' = built + 1
              /\ result' = IF first = "none" THEN "unterminated" ELSE first
              /\ Seen("unterminated")
              /\ UNCHANGED first
         [] Cur = "ctrl" ->                                    \* built if first
              /\ built' = IF first = "none" THEN built + 1 ELSE built
              /\ first' = IF first = "none" THEN "ctrl" ELSE first
              /\ Seen("ctrl")
              /\ UNCHANGED result

\* End of input inside the literal (lexer.rs:905-913).
EndOfInput ==
    /\ Scanning /\ i > Len(src)
    /\ result' = IF first = "none" THEN "unterminated" ELSE first
    /\ built' = IF first = "none" THEN built + 1 ELSE built
    /\ Seen("unterminated")
    /\ UNCHANGED <<src, i, first>>

Terminated == ~Scanning /\ UNCHANGED vars

Next == Step \/ EndOfInput \/ Terminated

Spec == Init /\ [][Next]_vars /\ WF_vars(Step \/ EndOfInput)

-----------------------------------------------------------------------------
\* A literal is a String token iff it contains no error.
OkIffClean == (result = "ok") <=> (~Scanning /\ raised = 0)

\* The error reported is the first one in source order (graphql-js reports the
\* first error it meets).
ReportsFirstError == (~Scanning /\ result /= "ok") => result = firstSeen

\* At most one ParseError (one O(position) Location scan) is built per literal.
OneErrorBuilt == built <= 1

\* The scan always finishes.
Finishes == <>(~Scanning)

ProbeOk == result /= "ok"
ProbeEscErr == result /= "esc"
ProbeCtrlErr == result /= "ctrl"
ProbeUnterminated == result /= "unterminated"
ProbePoisonedThenMore == ~(Scanning /\ raised >= 2)
=============================================================================
