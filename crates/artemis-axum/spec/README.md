# Model-checked state machines

TLA+ specifications for the request lifecycle of `artemis-axum` and its
streaming transports. "§" is the
[GraphQL-over-HTTP draft](https://graphql.github.io/graphql-over-http/draft/)
(the working draft as fetched on 2026-12-05; quotes are from that text).

- [`HttpRequest.tla`](HttpRequest.tla) models one request through
  `GraphQL::handle` (`src/service.rs`) and, without the page and the hook,
  `GraphQLRequest::from_request` (`src/extract.rs`). The request is one
  `Stage` (`src/lifecycle.rs`): `Received(method)`, then the page, a `406`
  or a `405`, or `DecodingQuery` (GET, HEAD) / `CheckingContentType` →
  `ReadingBody` (POST), then `Decoded`, `Executing` and `Done(Reply)`. It
  only moves through `lifecycle::transition` (one action per step), and
  what is sent (status, media type, `Allow`) is one table on the final
  `Reply` (`Respond`). The order of the steps is the precedence of
  failures: `406` first (§5.1 "Respond with a 406 Not Acceptable status code
  and stop processing the request"), then the method, then the parameters
  (GET: well-formedness before the mutation check, which needs the
  parameters; POST: `Content-Type`, then the size limit while reading, then
  the JSON), then the context hook, then execution. The model chooses every
  input a step reads (`Accept` qualities, method, the page switch, the
  `query` key, the query string, `Content-Type`, declared and actual body
  size, the body, the hook's verdict, whether the result has `data`) and
  checks:
  - `RequestErrorIsNot2xx`, `DataIs2xx`: §5.4 "If the GraphQL result does
    not contain the data entry ... the server MUST reply with an appropriate
    4xx or 5xx status code", and with non-null data "MUST reply with a 2xx".
  - `Non2xxIsGraphQLResponseJson`, `SuccessIsNegotiated`: §5.1, a legacy
    client (`application/json`, or no `Accept`) is answered "as if the
    request had specified Accept: application/graphql-response+json, except
    any response that produces a 2xx status code should replace the
    Content-Type header with Content-Type: application/json".
  - `PageRespectsAccept`, `NegotiatedIsPreferred`, `PageOnlyWithoutQuery`,
    `NotAcceptableIffNothingAcceptable`: §5.1 "the server MUST respect the
    given Accept header and attempt to encode the response in the highest
    priority media type listed that is supported by the server"; a request
    carrying `query` is never answered with the page.
  - `HeadIsServed`: RFC 9110 §9.1 "All general-purpose servers MUST support
    the methods GET and HEAD", which the draft defers to (§5 Note).
  - `NoMutationOverSafeMethod`: §4.3 "GET requests MUST NOT be used for
    executing mutation operations."
  - `AllowIff405` (§4.3 Note, RFC 9110 §15.5.6), `ExecutesOnlyWellFormed`,
    `ReplyIffDone`, `DoneIsFinal`, and that every request finishes.
  - `SubscriptionIsRequestError`: a subscription operation, selected by a
    GET's parameters (decoded like a query: `selects_mutation` only tells
    mutations apart) or carried by a POST body, is executed and answered
    with the server's request error: `400`,
    `application/graphql-response+json`, no `Allow`; never a `2xx` or a
    `405` (probes `ProbeSubscriptionOverGet`, `ProbeSubscriptionOverPost`).
    This now holds for requests that did not negotiate an event stream.
  - `StreamIs200`, `StreamRespectsAccept`, `MalformedIsNotStreamed` (feature
    `sse`, modelled by `sseOn`): a request whose `Accept` lists
    `text/event-stream` exactly, ranked at least as high as the GraphQL
    types, is answered `200 text/event-stream` (`Reply::EventStream`) once
    it decoded and passed the hook, whatever operation it carries;
    graphql-sse PROTOCOL.md "Validation" requires request (GraphQL) errors
    to be reported "through an accepted SSE connection" as a `next` event,
    so a request error is streamed too, while a malformed request (bad
    method, `Content-Type`, size, JSON, parameters) keeps its `4xx`. Probes
    `ProbeSubscriptionStreams`, `ProbeStreamedRequestError`,
    `ProbeStreamRejected`.

  Pinned by `lifecycle::tests::transition_agrees_with_the_model_on_every_pair`
  (all 31 × 27 `(Stage, Event)` pairs, 75 defined) and
  `lifecycle::tests::reply_table_agrees_with_the_model` (every `Reply`).
- [`Negotiation.tla`](Negotiation.tla) is the decision table for the
  response media type (`lifecycle::negotiate`, also behind
  `ResponseFormat::negotiate`): one scan of every `Accept` header gives each
  type the quality of its most specific matching range (RFC 9110 §12.5.1),
  then `decide` picks the page, `application/graphql-response+json`,
  `application/json`, an event stream (feature `sse`) or `406`. Rows: each of `application/graphql-response+json`,
  `application/json`, `application/*`, `*/*` and `text/html` unlisted or
  listed with one of three qualities, `text/event-stream` likewise, an
  unrelated range or not, whether the page may be served and whether event
  streams are on. It checks that the choice is acceptable and the
  highest priority, that the page is only served when `text/html` ranks at
  least as high as both GraphQL types, that `406` is sent exactly when
  nothing supported is acceptable, that no `Accept` means `application/json`,
  and that an exact range overrides a wildcard (`*/*, application/json;q=0`
  does not accept JSON). An event stream is only chosen from an exact
  `text/event-stream` range (`StreamOnlyWhenListed`: `*/*` never opens a
  stream, so clients that do not ask for one are unaffected), and wins a
  tie with the GraphQL types. Pinned by
  `lifecycle::tests::negotiation_agrees_with_the_model`, which builds a real
  header for each of the 32,768 rows (in two orders) and runs it through
  `negotiate`; header syntax the model abstracts (several headers, case,
  parameters, charsets, malformed ranges and q-values) is
  `lifecycle::tests::negotiation_parses_headers`.
- [`asis/HttpRequestAsIs.tla`](asis/HttpRequestAsIs.tla) and
  [`asis/NegotiationAsIs.tla`](asis/NegotiationAsIs.tla) model the code
  before the lifecycle was made explicit (early returns in `handle`, a
  separate `graphiql::wants_page` scan of `Accept` and of the raw query
  string, `with_format` on rejections, `ResponseFormat::status_for`), kept
  as evidence. They report:
  - `RequestErrorIsNot2xx` (H-1): under `application/json` (and without
    `Accept`) a request error — unparsable or invalid document, unknown
    operation, variables that fail coercion — was `200 OK`.
  - `Non2xxIsGraphQLResponseJson` (H-2): a legacy client's rejections
    (`400`, `405`, `413`, `415`) and request errors were labelled
    `application/json`.
  - `PageRespectsAccept` / `ChoiceIsHighest` (H-3): the `GraphiQL` page was
    served to any GET without `query` listing `text/html` with q > 0, also
    when a GraphQL type had a higher q (`application/json, text/html;q=0.5`).
  - `PageOnlyWithoutQuery` (H-4): the page check looked for a literal
    `query` key while the parameters are percent-decoded, so `?%71uery=…`
    with `Accept: text/html, application/json` got the page instead of the
    result.
  - `HeadIsServed` (H-5): HEAD was refused with `405` and
    `Allow: GET, POST`.

  All five are reproduced by `tests/implicit_states.rs` (H-3 and H-4 under
  the `graphiql` feature). `asis/NegotiationAsIs.tla` also reports
  `ProbeHtmlLoses` unreachable: before the fix the page never lost to a
  preferred GraphQL type.
- [`SseResponse.tla`](SseResponse.tla) models one event stream body
  (`src/sse.rs`) after `Reply::EventStream`: `SseStage` `Opening` →
  `Streaming` → `Done`, or `Aborted` when the client disconnects and the
  body is dropped, moved only by `sse_transition`. Each poll writes one of
  the opening comment, a `next`, a keep-alive comment or `complete`. It
  checks `CompleteIsLast` (at most one `complete`, nothing after it),
  `NextNeedsOpen`, `DoneIsComplete`, `AbortDropsSource` (the response
  stream, and the source, are gone once aborted), `PullsBounded` (the
  source is pulled only as the body is polled: no buffering) and
  `NeverBoth`. Pinned by `sse::tests::transition_agrees_with_the_model_on_every_pair`
  (4 × 5 pairs, 7 defined); `tests/sse.rs` checks the bytes.
- [`WsConnection.tla`](WsConnection.tla) models one `graphql-transport-ws`
  connection (`src/ws/connection.rs`) and its operations, driven by
  `ws::lifecycle::transition` (`Phase` × `Event`) and `op_transition`
  (`OpStage` × `OpEvent`). The connection is one task; each operation is a
  task that queues one frame at a time and waits until the connection
  accepted it. The client may send anything at any time, tasks interleave
  freely, timers fire and the peer may vanish. It checks
  `NoFrameAfterCancel` (graphql-ws PROTOCOL.md "Complete": no frame of an
  operation the client completed is written, even one already queued),
  `NoFrameAfterLast`, `OneFrameQueuedPerOp` (the backpressure policy),
  `OpsOnlyWhenReady` (4401), `ClosingReleasesAll`, `NextOnlyAfterAck`,
  `CancelledStaysDead` and `CloseCodeMatches`; 12 probes reach every close
  code, a dropped queued frame and an id reused after complete. Replacing
  the write-time liveness check (same id, same serial, stage may send)
  with `TRUE` makes `NoFrameAfterCancel` fail on a 7-state trace (subscribe,
  next queued, client complete, write). Pinned by
  `ws::lifecycle::tests` (14 × 18 connection pairs, 171 defined; 4 × 5
  operation pairs, 10 defined); `tests/ws.rs` and `tests/ws_loopback.rs`
  run the protocol.

## Run them

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by
`npx`.

```bash
cd crates/artemis-axum/spec
npx --yes tla@0.0.11 -continue HttpRequest.tla | grep "is violated" | sort | uniq -c
npx --yes tla@0.0.11 -continue Negotiation.tla | grep "is violated" | sort | uniq -c
npx --yes tla@0.0.11 -continue SseResponse.tla | grep "is violated" | sort | uniq -c
npx --yes tla@0.0.11 -continue WsConnection.tla | grep "is violated" | sort | uniq -c
npx --yes tla@0.0.11 -continue asis/HttpRequestAsIs.tla | grep "is violated" | sort | uniq -c
npx --yes tla@0.0.11 -continue asis/NegotiationAsIs.tla | grep "is violated" | sort | uniq -c
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that outcome (all 16 in
`HttpRequest.cfg`, all 8 in `Negotiation.cfg`, all 3 in `SseResponse.cfg`,
all 12 in `WsConnection.cfg`). Any other name is a bug in
the code or in the model; drop the `grep` to see its shortest
counterexample. A temporal violation prints `Temporal property ... was
violated`. The as-is models are expected to list `RequestErrorIsNot2xx`,
`Non2xxIsGraphQLResponseJson`, `PageRespectsAccept`,
`PageOnlyWithoutQuery`, `HeadIsServed` (`HttpRequestAsIs`) and
`ChoiceIsHighest`, `PageRespectsAccept` (`NegotiationAsIs`). Distinct
states: `HttpRequest.tla` 43,088, `Negotiation.tla` 32,768,
`SseResponse.tla` 254, `WsConnection.tla` 110,309 (about a minute; the
others take seconds).

## Rerun when

- `HttpRequest.tla`: `transition`, `Reply::status` / `format` / `allow`,
  `Failure`, or `MethodKind` in `src/lifecycle.rs` change; a step is added to
  or moved in `GraphQL::handle` / `respond` or `GraphQLRequest::from_request`
  (they must send exactly the events the table expects; a pair outside it
  panics); a new rejection, method or media type is supported (e.g. the
  incremental-delivery transports); or `params::has_query_key`,
  `decode_get`, `check_content_type`, `read_body` change what they accept.
- `Negotiation.tla`: `scan_accept`, `decide_format`, `decide`, `MediaRange`
  or `parse_q` change, or a media type is added.
- `SseResponse.tla`: `sse_transition` or `EventStreamBody::poll_frame`
  change.
- `WsConnection.tla`: `ws::lifecycle` tables, the order of work in
  `connection.rs`'s poll loop, how frames are accepted (`accept_frame`) or
  how operation tasks wait for acceptance change.

## Decisions recorded here

- **Status codes the draft says SHOULD and this crate does not use.**
  §5.4 recommends `422` for a request that is not well-formed, fails
  validation, has no determinable operation or fails variable coercion, and
  `294` for a result with both `data` and `errors`. The crate sends `400`
  and `200`. `400` is "an appropriate 4xx" and `200` a 2xx, so both satisfy
  the MUSTs. `422` for executor errors needs the executor to report which
  phase failed (`artemis-core`'s `ExecutionResponse` does not), and using
  it for transport errors only would split one class of error across two
  codes; `294` is not registered with IANA, and §6.1 itself only recommends
  it alongside `application/graphql-response+json`. Both are one-line
  changes in `Failure::status` / `Reply::status` if wanted.
- **Ties and duplicates in `Accept`.** RFC 9110 leaves equal qualities to
  the server: two exact matches prefer `application/graphql-response+json`,
  two wildcard matches `application/json`, and the page wins a tie with the
  GraphQL types. Two equally specific ranges for the same type keep the
  first one's quality.
- **`Accept` present but unparseable** (not visible ASCII) is ignored, as if
  absent.
- **HEAD executes the query** (it is GET's response without content); a
  mutation is refused as over GET.
- **A subscription over POST or GET** is not a new state (modelled as the
  executed operation's type in `HttpRequest.tla`, rerun for PR #32's
  subscriptions): the server's
  `execute` answers it with a request error (`SUBSCRIPTION_NEEDS_STREAM`)
  before any subscribe resolver runs, so it is `Executed { has_data: false }`
  (`400`, `application/graphql-response+json`) like any other request
  error. It is not refused as a mutation over GET would be (`405`): POST
  does not carry it either, and a stream transport (WebSocket, SSE) will be
  a separate service with its own machine. (Event streams came later as
  an opt-in reply on the same service: see below.) Pinned by
  `tests/spec.rs` (`subscription_over_post_is_a_request_error`,
  `subscription_over_get_is_a_request_error`).
- **The context hook's own response** is sent as is (status and media type
  are the application's).
- **SSE on by default.** It only changes what a request whose `Accept`
  lists `text/event-stream` exactly gets; before, such a request was `406`
  unless it also accepted JSON. `GraphQL::sse(false)` restores that.
- **Only distinct connections mode** of graphql-sse; single connection
  mode (reservations, `PUT`, `X-GraphQL-Event-Stream-Token`) is not
  implemented.
- **WebSocket subprotocol.** Only `graphql-transport-ws` is spoken. An
  upgrade that does not offer it is accepted without a subprotocol and
  closed with `4406` (graphql-ws's `CloseCode.SubprotocolNotAcceptable`,
  defined in its `common.ts`, not in PROTOCOL.md); a client offering only
  the legacy `graphql-ws` (subscriptions-transport-ws) gets the same, and
  most clients fail such a handshake themselves.
- **Binary frames** are read as UTF-8 text messages; invalid UTF-8 is
  `4400`.
- **Operation limit.** A subscribe over `max_operations` gets an `error`
  for that id; the connection stays open (the protocol has no close code
  for it).
- **Panics.** A panic in an operation's source becomes an `error`
  ("Internal server error") for that operation, a panic in the init hook
  closes with `4500`, a panic in an SSE stream ends it with a `next`
  carrying the error, then `complete`.

## What they do not cover

- The SSE request side is `HttpRequest.tla`'s; the body's write order
  within one poll and hyper's framing are not modelled (the bytes are
  tested).
- `WsConnection.tla` abstracts message contents (parsing is unit-tested),
  timers to "may fire", and the socket to "takes a frame or not"; the
  slow-consumer and size limits are tested in `tests/ws.rs`.
- One request at a time: the service holds no mutable state shared between
  requests (`poll_ready` is always ready; `call` clones an `Arc`'d
  configuration), so there is no cross-request machine to model.
- The JSON decoder (`artemis_core::json`) has no implicit state machine to
  make explicit. Its state is the program counter plus `pos` and
  `depth_left`, and it stops at the first error, so the "poisoned" scan state
  that `artemis-parser`'s `StringScan.tla` made explicit (a lexer that keeps
  scanning after an error) cannot arise. `depth_left` is decremented in one
  place (`enter`) and restored on both success exits of `array` / `object`,
  like the parser's nesting guard (`artemis-parser/spec/Nesting.tla`, which
  had no as-is finding either); error paths abandon the parse.
  Its tests cover escapes, surrogate pairs, numbers, depth (including
  siblings at the limit) and trailing data.
- The body-limit path is abstracted to declared length (none, within, over)
  × actual size (within, over); `Limited` enforces the limit mid-stream.
- The example subgraph's startup (bind, build, `axum::serve` with graceful
  shutdown on Ctrl-C) is a straight line with no state of its own.
