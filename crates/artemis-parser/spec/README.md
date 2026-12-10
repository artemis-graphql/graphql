# Model-checked state machines

TLA+ specifications for the state machines in `artemis-parser`.

- [`TokenStream.tla`](TokenStream.tla) models the parser token stream: the
  lexer (`pos`, `comment_count`) and its three EOF exits in
  `Lexer::next_parser_token` (natural end, `max_tokens` abort, `max_comments`
  abort), plus the parser's one-token lookahead (`current`, `peeked`,
  `token_count`, `token_index()`). The stream phase is derived: *live* while
  `pos < len`, *ended* once `pos >= len`, and every EOF exit leaves it ended.
  It checks: at most one limit error per parse, `token_count <= max_tokens`,
  `token_index()` moves only on `advance()` (never on `peek()`), EOF is
  absorbing (no new token counted or error recorded after the first EOF), and
  the parser always reaches EOF. `TokenStream.cfg` lets the caller call `peek`
  and `advance` in any order the `Parser` API allows; `TokenStreamCallSites.cfg`
  restricts `peek` to the call sites that exist today (current is a real token).
  The spec is pinned to the code by
  `parser::token_stream_tests::token_stream_conforms_to_spec`, which drives the
  real `Parser` through the same bounded space (every source of up to 3
  lexemes, every limit, every call sequence of up to 6 steps).
- [`asis/TokenStreamAsIs.tla`](asis/TokenStreamAsIs.tla) is the model of the
  code before the fix, kept for history. It reports `TokenIndexIsPosition`,
  `AtMostOneLimitError` and `EofAbsorbing` violations (see the commit message).
- [`Diagnostics.tla`](Diagnostics.tla) models the error list of one parse:
  `Diagnostics` in `src/diagnostics.rs` and every writer (parser errors, lexer
  errors, token- and comment-limit aborts, the empty-document error). Its phase
  (Clean, Collecting, Saturated) is derived from the list's length and a cap of
  `max(max_errors, 1)`, and every raised error goes through the pure table
  `diagnostics::on_raise`. It checks that a failed parse (including a limit
  abort, which returns a truncated document) is never reported as a success,
  that the list never exceeds the cap, that an error is built only if it is kept
  (`WorkBoundedByStored`), and that the phase follows the table and only moves
  forward. Pinned by `diagnostics::tests::on_raise_agrees_with_the_model`.
- [`StringScan.tla`](StringScan.tla) models one single-line string literal in
  `Lexer::lex_string_slow`: a `StringScan` value (Clean, or Poisoned holding the
  first error) driven by the pure table `string_scan_transition` over the events
  Error (bad escape), Close and End (line terminator, `\`
  at end of line, end of input). It checks that a literal is a `String` token
  iff it has no error, that it reports its first error, that at most one error
  is built per literal, and that the scan finishes. Pinned by
  `lexer::tests::string_scan_transition_agrees_with_the_model` (the table) and
  `lexer::tests::string_scan_conforms_to_spec` (the real lexer over every body
  of up to 3 lexemes).
- [`Nesting.tla`](Nesting.tla) models the nesting-depth guard:
  `Parser::enter_nested` / `leave_nested`, the only writers of `depth`, and
  the `skip_balanced` fallback at the limit. It checks that `depth` equals
  the number of nested bodies being parsed, that native recursion never exceeds `max_depth` (plus
  one `skip_balanced` frame), that no depth leaks between definitions, and that
  parsing finishes. Pinned by `parser::nesting_tests::nesting_conforms_to_spec`
  (every selection-set document of up to 6 lexemes, `max_depth` 0..=3).
- [`asis/DiagnosticsAsIs.tla`](asis/DiagnosticsAsIs.tla) and
  [`asis/StringScanAsIs.tla`](asis/StringScanAsIs.tla) model the code before
  those two machines were made explicit, kept as evidence. They report:
  - `FailureIsVisible` (D-1): with `max_errors: 0` the list never left Clean,
    so `parse_with_options("", ..)` or `"{"` came back `is_ok()`.
  - `AbortIsVisible` (D-2): with no room for the limit error, a `max_tokens` or
    `max_comments` abort returned the truncated document as a success
    (`[1, 2, 3]` with `max_tokens: 3` parsed as `Ok([1, 2])`).
  - `WorkBoundedByStored` (D-3) and `OneErrorBuilt` (S-1): every lexical error
    past the cap, and every bad escape after a literal's first error, still
    built a `ParseError`, whose `Location` scans the source from the start. 100
    KB of `'` took about 5 s, and one string of 100k bad escapes about 10 s.
  The nesting guard had no as-is finding: its `enter_recursion` /
  `leave_recursion` pairs were balanced on every path, so the same model passed
  against the old code; `Nesting.tla` is that model restated on
  `enter_nested` / `leave_nested`.

Regression tests for D-1 to D-3 and S-1 are in `tests/implicit_states.rs` and
`tests/error_budget.rs` (allocation counts, so deterministic).

## Run them

Needs Node only. The checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
cd crates/artemis-parser/spec
npx --yes tla@0.0.11 -continue TokenStream.tla -config TokenStream.cfg \
  | grep "is violated" | sort | uniq -c
npx --yes tla@0.0.11 -continue TokenStream.tla -config TokenStreamCallSites.cfg \
  | grep "is violated" | sort | uniq -c
```

For the newer specs, `check.mjs` from the `fix-implicit-states` skill prints
one shortest trace per violation and fails on any unreachable probe; plain
`npx` works the same way:

```bash
cd crates/artemis-parser/spec
for spec in Diagnostics StringScan Nesting asis/DiagnosticsAsIs asis/StringScanAsIs; do
  npx --yes tla@0.0.11 -continue $spec.tla | grep "is violated" | sort | uniq -c
done
```

The invariants named `Probe*` are reachability probes and are *supposed* to be
listed. All five in each `.cfg` must appear, which proves the model reaches each
EOF cause and both lookahead kinds. Any other name in the list is a bug in the
code or in the model. Drop the `grep` to see its shortest counterexample.

Bounds: `MaxLen = 3`, `MaxTokenLimit = 2`, `MaxCommentLimit = 1` (2,724
states). The model was also checked at 4 / 3 / 2 (29,612 states) with the same
result.

`Diagnostics.tla`: `MaxCap = 2`, `MaxEvents = 3` (60 states; also checked at 3 /
5, 128 states). `StringScan.tla`: `MaxLen = 3` (1,220 states; also at 4, 8,882
states). `Nesting.tla`: `MaxLen = 5`, `MaxDepthLimit = 2` (7,973 states). The
as-is models must list `WorkBoundedByStored`, `FailureIsVisible` and
`AbortIsVisible` (Diagnostics) and `OneErrorBuilt` (StringScan); the fixed ones
list only probes. All six probes in `Diagnostics.cfg` and
five in `StringScan.cfg` and `Nesting.cfg` must appear.

## Rerun when

- `Lexer::next_parser_token`, `token_limit_exceeded`, `skip_comment`,
  `Diagnostics::record`, or any lexer error path changes how it moves `pos`;
- `Parser::new`, `advance`, `peek`, `token_index`, or the `peeked` field change;
- a new caller of `peek()` is added somewhere other than a guard on a `Name` or
  `String` current token, or a new token or comment limit is added.

`Diagnostics.tla`, `StringScan.tla`, `Nesting.tla`:

- anything new pushes to the error list without going through `Diagnostics`
  (in the parser: `Parser::raise`, which also re-syncs the lexer's `report`
  flag), or a lexer error path builds a `ParseError` without `Lexer::error`;
- `diagnostics::on_raise`, `string_scan_transition`, `StringScan::builds`, or
  `Parser::enter_nested` / `leave_nested` change, or a new escape / error
  kind is added to a string literal;
- a new recursive construct is added to the grammar (it must go through
  `enter_nested` and leave through `leave_nested` on every path), or
  `skip_balanced` changes.

## What it does not cover

- Lexeme contents. A source is abstracted to `tok` (punctuator/name), `lit`
  (string/number/spread), `cmt` (comment) and `err` (non-aborting lexical
  error). That every lexer error path moves `pos` forward was checked by reading
  each path, and the model assumes it.
- `max_errors` truncation in `TokenStream.tla`, which assumes the error list
  is never full. The error list's own lifecycle, including the cap, is
  `Diagnostics.tla`.
- Grammar-level recovery (`recover_until`, `recover_top_level`). These rely on
  `token_index()` moving only on `advance()`, which the model checks, but the
  recovery loops themselves are not modeled.
- Errors whose message is formatted before `Diagnostics::raise` (most
  `push_error` callers format eagerly). They allocate a message even when the
  list is full, but never compute a `Location`, so the cost is linear.
  `error_unexpected`, the most common one, returns early when the list is full.
- `parse_string_value`'s decode error is built before the cap check; it cannot
  happen for a token the lexer accepted.
- The block string scanner accepts every `SourceCharacter` and can only fail
  with an unterminated block string at EOF, so it is not modeled separately.
