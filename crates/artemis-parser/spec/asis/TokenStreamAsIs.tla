--------------------------- MODULE TokenStreamAsIs ---------------------------
\* As-is model (before the fix) of the parser token stream: the implicit
\* lifecycle spread across
\*   Lexer        { pos, comment_count }                         src/lexer.rs:292-298
\*   next_parser_token's three EOF exits (natural, token-limit abort,
\*                 comment-limit abort)                          src/lexer.rs:441-546
\*   Parser       { current, peeked: Option<RawToken>, token_count, errors }
\*                                                               src/parser.rs:381-392
\*   token_index() = token_count - peeked.is_some()              src/parser.rs:421-425
\*
\* The source is an abstract sequence of lexemes. One pull of
\* `next_parser_token` is split into micro-steps (one lexeme each) so the
\* loop in lexer.rs:452-545 is modeled without recursion; nothing else can run
\* in between (single-threaded), so this changes no interleavings.
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    MaxLen,            \* longest abstract source
    MaxTokenLimit,     \* max_tokens is chosen from 0..MaxTokenLimit
    MaxCommentLimit,   \* max_comments is chosen from 0..MaxCommentLimit
    CallerDiscipline   \* TRUE: peek only when current is a real token, as every
                       \* call site does today (parser.rs:819,1108,1313,1685,
                       \* 1752,1995). FALSE: anything the Parser API permits.

\* "tok": punctuator or name. Limit checked BEFORE self.pos moves (lexer.rs:477-506).
\* "lit": string/number/spread via lex_other. self.pos already moved when the
\*        limit is checked (lexer.rs:513-536).
\* "cmt": `#` comment (lexer.rs:515-520, skip_comment 603-638).
\* "err": lexical error that does not abort (lexer.rs:539-544).
Lexemes == {"tok", "lit", "cmt", "err"}
Sources == UNION { [1..n -> Lexemes] : n \in 0..MaxLen }

VARIABLES
    src, tokenLimit, commentLimit,  \* fixed per run (chosen in Init)
    pos,           \* Lexer.pos, as an index into src (Len(src)+1 = at end)
    cc,            \* Lexer.comment_count
    tc,            \* Parser.token_count
    limitErrs,     \* TokenLimitExceeded + CommentLimitExceeded errors recorded
    cur,           \* Parser.current.kind: "tok" | "eof"
    pk,            \* Parser.peeked: "none" | "tok" | "eof"
    pulling,       \* which caller is inside next_parser_token: "idle"|"init"|"adv"|"peek"
    consumed,      \* ghost: tokens advance() has moved past
    ended,         \* ghost: some pull has already returned EOF
    endKind        \* ghost: "none" | "natural" | "token" | "comment" (first EOF's cause)

vars == <<src, tokenLimit, commentLimit, pos, cc, tc, limitErrs, cur, pk,
          pulling, consumed, ended, endKind>>

AtEnd == pos > Len(src)

TypeOK ==
    /\ src \in Sources
    /\ pos \in 1..(MaxLen + 1)
    /\ cc \in 0..MaxLen
    /\ tc \in 0..MaxLen
    /\ limitErrs \in 0..(MaxLen + 2)
    /\ cur \in {"tok", "eof"}
    /\ pk \in {"none", "tok", "eof"}
    /\ pulling \in {"idle", "init", "adv", "peek"}
    /\ consumed \in 0..MaxLen
    /\ ended \in BOOLEAN
    /\ endKind \in {"none", "natural", "token", "comment"}

\* Parser::new pulls the first token (parser.rs:394-417).
Init ==
    /\ src \in Sources
    /\ tokenLimit \in 0..MaxTokenLimit
    /\ commentLimit \in 0..MaxCommentLimit
    /\ pos = 1 /\ cc = 0 /\ tc = 0 /\ limitErrs = 0
    /\ cur = "eof" /\ pk = "none"
    /\ pulling = "init"
    /\ consumed = 0 /\ ended = FALSE /\ endKind = "none"

\* Hand a pulled token to whoever asked for it.
Deliver(kind, why) ==
    /\ IF pulling = "peek" THEN pk' = kind /\ UNCHANGED cur
                           ELSE cur' = kind /\ UNCHANGED pk
    /\ pulling' = "idle"
    /\ ended' = (ended \/ kind = "eof")
    /\ endKind' = IF endKind = "none" /\ kind = "eof" THEN why ELSE endKind

\* --- one lexeme of the next_parser_token loop ---------------------------------

\* lexer.rs:453-458 / 466-472: past the end, return EOF. pos unchanged.
LexEof ==
    /\ pulling # "idle" /\ AtEnd
    /\ Deliver("eof", "natural")
    /\ UNCHANGED <<src, tokenLimit, commentLimit, pos, cc, tc, limitErrs, consumed>>

\* lexer.rs:477-506: punctuator/name under the limit.
LexTok ==
    /\ pulling # "idle" /\ ~AtEnd /\ src[pos] \in {"tok", "lit"}
    /\ tc < tokenLimit
    /\ tc' = tc + 1 /\ pos' = pos + 1
    /\ Deliver("tok", "none")
    /\ UNCHANGED <<src, tokenLimit, commentLimit, cc, limitErrs, consumed>>

\* lexer.rs:478-480,498-499 -> token_limit_exceeded (551-567): error pushed,
\* RawToken::eof returned, Lexer.pos NOT moved (still before the token).
\* lexer.rs:528-535: same for lex_other tokens, but self.pos already moved past it.
LexTokAbort ==
    /\ pulling # "idle" /\ ~AtEnd /\ src[pos] \in {"tok", "lit"}
    /\ tc >= tokenLimit
    /\ limitErrs' = limitErrs + 1
    /\ pos' = IF src[pos] = "lit" THEN pos + 1 ELSE pos
    /\ Deliver("eof", "token")
    /\ UNCHANGED <<src, tokenLimit, commentLimit, cc, tc, consumed>>

\* skip_comment lexer.rs:617-637: count it and keep looping.
LexCmt ==
    /\ pulling # "idle" /\ ~AtEnd /\ src[pos] = "cmt"
    /\ cc < commentLimit
    /\ cc' = cc + 1 /\ pos' = pos + 1
    /\ UNCHANGED <<src, tokenLimit, commentLimit, tc, limitErrs, cur, pk, pulling,
                   consumed, ended, endKind>>

\* skip_comment lexer.rs:607-616 + record_lex_error 1540-1558: pos := len, EOF.
LexCmtAbort ==
    /\ pulling # "idle" /\ ~AtEnd /\ src[pos] = "cmt"
    /\ cc >= commentLimit
    /\ limitErrs' = limitErrs + 1
    /\ pos' = Len(src) + 1
    /\ Deliver("eof", "comment")
    /\ UNCHANGED <<src, tokenLimit, commentLimit, cc, tc, consumed>>

\* lexer.rs:539-544: non-aborting lexical error; every error path moves pos.
LexErr ==
    /\ pulling # "idle" /\ ~AtEnd /\ src[pos] = "err"
    /\ pos' = pos + 1
    /\ UNCHANGED <<src, tokenLimit, commentLimit, cc, tc, limitErrs, cur, pk, pulling,
                   consumed, ended, endKind>>

\* --- Parser API -----------------------------------------------------------------

\* Parser::advance parser.rs:444-461. No-op when current is EOF (modeled as disabled).
Advance ==
    /\ pulling = "idle" /\ cur # "eof"
    /\ consumed' = consumed + 1
    /\ IF pk # "none"
          THEN cur' = pk /\ pk' = "none" /\ UNCHANGED pulling
          ELSE pulling' = "adv" /\ UNCHANGED <<cur, pk>>
    /\ UNCHANGED <<src, tokenLimit, commentLimit, pos, cc, tc, limitErrs, ended, endKind>>

\* Parser::peek parser.rs:428-441. Returns the cached token if any (disabled then).
Peek ==
    /\ pulling = "idle" /\ pk = "none"
    /\ CallerDiscipline => cur = "tok"
    /\ pulling' = "peek"
    /\ UNCHANGED <<src, tokenLimit, commentLimit, pos, cc, tc, limitErrs, cur, pk,
                   consumed, ended, endKind>>

Done == pulling = "idle" /\ cur = "eof" /\ (pk # "none" \/ CallerDiscipline)
Terminated == Done /\ UNCHANGED vars

Next == LexEof \/ LexTok \/ LexTokAbort \/ LexCmt \/ LexCmtAbort \/ LexErr
        \/ Advance \/ Peek \/ Terminated

Spec == Init /\ [][Next]_vars
        /\ WF_vars(LexEof \/ LexTok \/ LexTokAbort \/ LexCmt \/ LexCmtAbort \/ LexErr)
        /\ WF_vars(Advance)

-------------------------------------------------------------------------------
TokenIndex == tc - (IF pk # "none" THEN 1 ELSE 0)        \* parser.rs:421-425

\* Intended rules.
\* "parsing aborted": at most one limit error per parse.
AtMostOneLimitError == limitErrs <= 1
\* max_tokens is never exceeded.
TokenCountWithinLimit == tc <= tokenLimit
\* token_index is "number of tokens consumed by advance()" (parser.rs:419-420),
\* counting the current token once it is a real token.
TokenIndexIsPosition ==
    pulling = "idle" => TokenIndex = consumed + (IF cur = "tok" THEN 1 ELSE 0)
\* Once any pull has returned EOF, every later pull returns EOF and records nothing.
EofAbsorbing == [][ended => (limitErrs' = limitErrs /\ tc' = tc)]_vars
\* Liveness: the parser always reaches EOF (every lexer step makes progress).
ReachesEof == <>(cur = "eof" /\ pulling = "idle")

\* Probes: each must be violated (reachable).
ProbeTokenAbort    == endKind # "token"
ProbeCommentAbort  == endKind # "comment"
ProbeNaturalEof    == endKind # "natural"
ProbePeekedEof     == ~(pk = "eof" /\ cur = "tok")
ProbePeekedTok     == ~(pk = "tok")
ProbePullAfterEnd  == ~(ended /\ pulling # "idle")
===============================================================================
