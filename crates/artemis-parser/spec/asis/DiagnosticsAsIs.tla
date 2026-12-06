--------------------------- MODULE DiagnosticsAsIs ---------------------------
\* Model of the parser's diagnostics (error list) lifecycle AS IT WAS before it
\* was made explicit. Kept as evidence; see ../Diagnostics.tla for the fix.
\*
\* State the code keeps (src/parser.rs, src/lexer.rs at 04049f1):
\*   Parser.errors: Vec<ParseError>                        parser.rs:384
\*   ParseOptions.max_errors (the cap, any usize, 0 allowed) parser.rs:31
\* The phase is implicit: Clean (errors empty), Collecting (0 < len < cap) and
\* Saturated (len >= cap) are never named; every writer re-derives it with its
\* own `errors.len() < max_errors` test, and ParseOutput::is_ok() reads
\* "failed" back from `errors.is_empty()` (parser.rs:73-75).
\*
\* Writers. Each raises one error. They differ in WHEN the ParseError (and its
\* Location, an O(position) scan of the source in ParseError::new,
\* error.rs:48-50 / span.rs:126-164) is built relative to the cap check:
\*   check-then-build: Parser::push_error           parser.rs:559-563
\*                     Lexer::token_limit_exceeded   lexer.rs:560-577 (aborts)
\*   build-then-check: every lex_* error path        lexer.rs:613-1155
\*                       -> record_lex_error         lexer.rs:1550-1570
\*                     skip_comment's limit error    lexer.rs:613-626 (aborts)
\*                     parse_string_value decode err parser.rs:1462-1466
\*   parse_document at EOF with no definitions adds "expected a definition"
\*   only if errors.is_empty()                       parser.rs:621-628
\* After a token- or comment-limit abort the lexer is ended (spec/TokenStream.tla),
\* so only parser errors (e.g. "expected '}', found <EOF>") can follow.
EXTENDS Naturals

CONSTANTS
    MaxCap,      \* max_errors is chosen from 0..MaxCap
    MaxEvents    \* model-only bound on errors raised in one parse

VARIABLES
    cap,         \* options.max_errors (fixed per run)
    stored,      \* errors.len()
    aborted,     \* "none" | "token" | "comment": how the token stream ended early
    done,        \* parse_document has returned its ParseOutput
    raised,      \* ghost: errors the parse ran into
    built        \* ghost: ParseError values constructed (Location scans)

vars == <<cap, stored, aborted, done, raised, built>>

TypeOK ==
    /\ cap \in 0..MaxCap
    /\ stored \in 0..(MaxEvents + 1)
    /\ aborted \in {"none", "token", "comment"}
    /\ done \in BOOLEAN
    /\ raised \in 0..(MaxEvents + 1)
    /\ built \in 0..(MaxEvents + 1)

Init ==
    /\ cap \in 0..MaxCap
    /\ stored = 0 /\ aborted = "none" /\ done = FALSE
    /\ raised = 0 /\ built = 0

Room == stored < cap                        \* errors.len() < max_errors

CanRaise == ~done /\ raised < MaxEvents     \* MaxEvents: model-only bound

\* check-then-build: parser.rs:559-563.
ParserError ==
    /\ CanRaise
    /\ raised' = raised + 1
    /\ stored' = IF Room THEN stored + 1 ELSE stored
    /\ built'  = IF Room THEN built + 1 ELSE built
    /\ UNCHANGED <<cap, aborted, done>>

\* build-then-check: lex_* builds the Box<ParseError>, record_lex_error drops
\* it when full (lexer.rs:1557). Same shape for parse_string_value.
LexError ==
    /\ CanRaise /\ aborted = "none"
    /\ raised' = raised + 1
    /\ built'  = built + 1
    /\ stored' = IF Room THEN stored + 1 ELSE stored
    /\ UNCHANGED <<cap, aborted, done>>

\* token_limit_exceeded: check-then-build, then the stream ends (lexer.rs:560-577).
TokenLimitAbort ==
    /\ CanRaise /\ aborted = "none"
    /\ raised' = raised + 1
    /\ stored' = IF Room THEN stored + 1 ELSE stored
    /\ built'  = IF Room THEN built + 1 ELSE built
    /\ aborted' = "token"
    /\ UNCHANGED <<cap, done>>

\* skip_comment builds the CommentLimitExceeded error, record_lex_error stores
\* it if there is room and returns EOF (lexer.rs:613-626, 1550-1570).
CommentLimitAbort ==
    /\ CanRaise /\ aborted = "none"
    /\ raised' = raised + 1
    /\ built'  = built + 1
    /\ stored' = IF Room THEN stored + 1 ELSE stored
    /\ aborted' = "comment"
    /\ UNCHANGED <<cap, done>>

\* parse_document returns. With no definitions it adds "expected a definition"
\* only when errors.is_empty() (parser.rs:621-628), through push_error.
Finish(emptyDoc) ==
    /\ ~done
    /\ done' = TRUE
    /\ IF emptyDoc /\ stored = 0
         THEN /\ raised' = raised + 1
              /\ stored' = IF Room THEN stored + 1 ELSE stored
              /\ built'  = IF Room THEN built + 1 ELSE built
         ELSE UNCHANGED <<raised, stored, built>>
    /\ UNCHANGED <<cap, aborted>>

Terminated == done /\ UNCHANGED vars

Next ==
    \/ ParserError \/ LexError \/ TokenLimitAbort \/ CommentLimitAbort
    \/ \E e \in BOOLEAN : Finish(e)
    \/ Terminated

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Properties

\* A parse that ran into any error is never reported as a success
\* (ParseOutput::is_ok() / parse_value's `errors.is_empty()` check).
FailureIsVisible == (done /\ raised > 0) => stored > 0

\* A token- or comment-limit abort returns a truncated document; it must never
\* be reported as a success.
AbortIsVisible == (done /\ aborted /= "none") => stored > 0

\* The list never grows past the cap (at least one slot, so failure is visible).
StoredWithinCap == stored <= IF cap = 0 THEN 1 ELSE cap

\* Work per parse is bounded by the errors kept: no ParseError (and no O(n)
\* Location scan) is built for an error that is then dropped.
WorkBoundedByStored == built <= stored

\* Probes: each must be violated (proves the model reaches it).
ProbeSaturatedDropping == ~(stored = cap /\ raised > stored /\ cap > 0)
ProbeTokenAbort == ~(done /\ aborted = "token")
ProbeCommentAbort == ~(done /\ aborted = "comment")
ProbeFailedDone == ~(done /\ stored > 0)
ProbeCleanDone == ~(done /\ raised = 0)
=============================================================================
