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

## Run them

Needs Node only. The checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
cd crates/artemis-parser/spec
npx --yes tla@0.0.11 -continue TokenStream.tla -config TokenStream.cfg \
  | grep "is violated" | sort | uniq -c
npx --yes tla@0.0.11 -continue TokenStream.tla -config TokenStreamCallSites.cfg \
  | grep "is violated" | sort | uniq -c
```

The invariants named `Probe*` are reachability probes and are *supposed* to be
listed. All five in each `.cfg` must appear, which proves the model reaches each
EOF cause and both lookahead kinds. Any other name in the list is a bug in the
code or in the model. Drop the `grep` to see its shortest counterexample.

Bounds: `MaxLen = 3`, `MaxTokenLimit = 2`, `MaxCommentLimit = 1` (2,724
states). The model was also checked at 4 / 3 / 2 (29,612 states) with the same
result.

## Rerun when

- `Lexer::next_parser_token`, `token_limit_exceeded`, `skip_comment`,
  `record_lex_error`, or any lexer error path changes how it moves `pos`;
- `Parser::new`, `advance`, `peek`, `token_index`, or the `peeked` field change;
- a new caller of `peek()` is added somewhere other than a guard on a `Name` or
  `String` current token, or a new token or comment limit is added.

## What it does not cover

- Lexeme contents. A source is abstracted to `tok` (punctuator/name), `lit`
  (string/number/spread), `cmt` (comment) and `err` (non-aborting lexical
  error). That every lexer error path moves `pos` forward was checked by reading
  each path, and the model assumes it.
- `max_errors` truncation. The model assumes the error list is never full.
- Grammar-level recovery (`recover_until`, `recover_top_level`). These rely on
  `token_index()` moving only on `advance()`, which the model checks, but the
  recovery loops themselves are not modeled.
