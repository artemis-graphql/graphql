----------------------------- MODULE HttpRequest -----------------------------
\* Model of one request through the explicit lifecycle in src/lifecycle.rs,
\* driven by `GraphQL::handle` (src/service.rs) and, without the page and the
\* hook, by `GraphQLRequest::from_request` (src/extract.rs). The as-is model
\* that found the bugs is asis/HttpRequestAsIs.tla; the properties are the
\* same.
\*
\* The request is one `Stage` value, moved only by `transition(stage, event)`;
\* `f` is the Delivery: one response in a GraphQL JSON type, an event
\* stream (GraphQL over SSE), or a multipart/mixed response (incremental
\* delivery over HTTP):
\*   Received(method) --Negotiated(page | 406 | format | event stream)-->
\*     Done(Page) | Done(Rejected(NotAcceptable)) |
\*     DecodingQuery(f) (GET, HEAD) | CheckingContentType(f) (POST) |
\*     Done(Rejected(MethodNotAllowed)) (other methods)
\*   DecodingQuery(f) --QueryDecoded(query | mutation | failed)-->
\*     Decoded(f) | Done(Rejected(MutationOverGet)) | Done(Rejected(failure))
\*   CheckingContentType(f) --ContentType(ok)--> ReadingBody(f) |
\*     Done(Rejected(UnsupportedMediaType))
\*   ReadingBody(f) --BodyDecoded(ok | failure)--> Decoded(f) | Done(Rejected(failure))
\*   Decoded(f) --Context(ok)--> Executing(f) | Done(Hook)
\*   Executing(Single(f)) --Executed(hasData)--> Done(Executed(f, hasData))
\*   Executing(EventStream) --Streamed--> Done(EventStream)
\*   Executing(Multipart) --Streamed--> Done(Multipart)
\*   Executing(Multipart) --Executed(no data)--> Done(Executed(gql, no data))
\* and what is sent is decided by one table on the final `Reply`
\* (`Reply::status`, `Reply::format`, `Reply::allow`; Respond below).
\* Pinned by lifecycle::tests::transition_agrees_with_the_model_on_every_pair
\* (all 37 x 28 (Stage, Event) pairs) and
\* lifecycle::tests::reply_table_agrees_with_the_model (every Reply). The
\* `Accept` decision is abstracted to qualities here; its full table (ranges,
\* wildcards, specificity, ties) is Negotiation.tla.
\*
\* One request is modelled: the service holds no mutable state shared
\* between requests (`poll_ready` is always ready, `call` clones Arc'd
\* configuration), so requests do not interact.
EXTENDS Naturals

Q == 0..2
Methods == {"GET", "HEAD", "POST", "PUT"}
Formats == {"gql", "json", "sse", "multipart"}
Unset == "?"

\* The request line and headers are fixed in Init. What the later stages
\* read (the query string, the body, the hook's verdict, the result) is
\* chosen by the stage that reads it and recorded in `seen`, so a request
\* rejected early does not multiply the state space by inputs never read.
Heads == [
    method     : Methods,
    acceptSent : BOOLEAN,         \* an Accept header with at least one range
    qGql       : Q,               \* application/graphql-response+json
    qJson      : Q,               \* application/json
    qHtml      : Q,               \* text/html, listed explicitly
    qSse       : Q,               \* text/event-stream, listed explicitly
    qMixed     : Q,               \* multipart/mixed, listed explicitly
    graphiql   : BOOLEAN,         \* feature on and GraphQL::graphiql(true)
    sseOn      : BOOLEAN,         \* feature on and GraphQL::sse(true)
    mixedOn    : BOOLEAN,         \* GraphQL::multipart(true)
    queryKey   : {"none", "plain", "encoded"}  \* GET: no key, `query`, `%71uery`
]
Seen == [
    paramsOk    : {Unset, "yes", "no"},   \* GET: the query string decodes
    selects     : {Unset, "query", "mutation", "subscription"},  \* GET: query + operationName
    operation   : {Unset, "query", "mutation", "subscription"},  \* what was executed
    contentType : {Unset, "json", "other"},
    declared    : {Unset, "none", "small", "large"},  \* Content-Length vs limit
    actual      : {Unset, "small", "large"},          \* bytes the body yields
    bodyOk      : {Unset, "yes", "no"},   \* JSON parses into well-formed params
    hook        : {Unset, "none", "accept", "reject"},
    hasData     : {Unset, "yes", "no"}    \* the executed response has `data`
]
NothingSeen == [paramsOk |-> Unset, selects |-> Unset, contentType |-> Unset,
                declared |-> Unset, actual |-> Unset, bodyOk |-> Unset,
                hook |-> Unset, hasData |-> Unset, operation |-> Unset]

VARIABLES
    in,       \* request line and headers (fixed)
    seen,     \* what later stages read
    stage,    \* the Stage's name
    fmt,      \* the Stage's negotiated format, "none" before negotiation
    reply,    \* the final Reply, "none" until Done
    status,   \* HTTP status sent (0 before done)        } Respond(reply),
    ctype,    \* Content-Type sent                       } set once, when
    allow,    \* Allow header                            } stage is Done
    executed  \* whether Server::execute ran

vars == <<in, seen, stage, fmt, reply, status, ctype, allow, executed>>

Stages == {"received", "decodingQuery", "checkingContentType", "readingBody",
           "decoded", "executing", "done"}
Replies == {"page", "hook", "notAcceptable", "methodNotAllowed", "mutationOverGet",
            "unsupportedMediaType", "payloadTooLarge", "badRequest", "data", "noData",
            "eventStream", "multipart"}

TypeOK ==
    /\ in \in Heads
    /\ seen \in Seen
    /\ stage \in Stages
    /\ fmt \in Formats \cup {"none"}
    /\ reply \in Replies \cup {"none"}
    /\ status \in {0, 200, 400, 401, 405, 406, 413, 415}
    /\ ctype \in {"gql", "json", "html", "sse", "multipart", "custom", "none"}
    /\ allow \in {"none", "POST", "GET, HEAD, POST"}
    /\ executed \in BOOLEAN

Init ==
    /\ in \in Heads
    /\ in.acceptSent = FALSE =>
         (in.qGql = 0 /\ in.qJson = 0 /\ in.qHtml = 0 /\ in.qSse = 0 /\ in.qMixed = 0)
    /\ in.method \notin {"GET", "HEAD"} => in.queryKey = "none"
    /\ seen = NothingSeen
    /\ stage = "received" /\ fmt = "none" /\ reply = "none"
    /\ status = 0 /\ ctype = "none" /\ allow = "none" /\ executed = FALSE

\* Reply::status / Reply::format / Reply::allow (lifecycle.rs). "hook" is the
\* hook's own response (401 stands for it). A 2xx GraphQL body is in the
\* negotiated type; every other GraphQL body in graphql-response+json (§5.1),
\* except 406.
Respond(r, f) ==
    CASE r = "page"                 -> <<200, "html", "none">>
      [] r = "hook"                 -> <<401, "custom", "none">>
      [] r = "notAcceptable"        -> <<406, "json", "none">>
      [] r = "methodNotAllowed"     -> <<405, "gql", "GET, HEAD, POST">>
      [] r = "mutationOverGet"      -> <<405, "gql", "POST">>
      [] r = "unsupportedMediaType" -> <<415, "gql", "none">>
      [] r = "payloadTooLarge"      -> <<413, "gql", "none">>
      [] r = "badRequest"           -> <<400, "gql", "none">>
      [] r = "data"                 -> <<200, f, "none">>
      [] r = "noData"               -> <<400, "gql", "none">>
      [] r = "eventStream"          -> <<200, "sse", "none">>
      [] r = "multipart"            -> <<200, "multipart", "none">>

Finish(r) ==
    LET out == Respond(r, fmt) IN
    /\ stage' = "done" /\ reply' = r
    /\ status' = out[1] /\ ctype' = out[2] /\ allow' = out[3]
Goto(st) == stage' = st /\ UNCHANGED <<reply, status, ctype, allow>>

Safe == in.method \in {"GET", "HEAD"}

\* lifecycle.rs decide_format, at the level of qualities.
NegotiateFormat ==
    IF ~in.acceptSent THEN "json"
    ELSE IF in.qGql = 0 /\ in.qJson = 0 THEN "none"
    ELSE IF in.qJson > in.qGql THEN "json" ELSE "gql"
\* service.rs page_candidate: the page is on, GET or HEAD, and no `query`
\* key once keys are decoded (params::has_query_key).
PageCandidate == in.graphiql /\ Safe /\ in.queryKey = "none"
\* The stream's quality: an explicit text/event-stream, streams on.
SseQ == IF in.sseOn THEN in.qSse ELSE 0
\* The multipart response's quality: an explicit multipart/mixed, on.
MixedQ == IF in.mixedOn THEN in.qMixed ELSE 0
\* lifecycle.rs decide
Negotiated ==
    IF PageCandidate /\ in.qHtml > 0 /\ in.qHtml >= in.qGql /\ in.qHtml >= in.qJson
       /\ in.qHtml >= SseQ /\ in.qHtml >= MixedQ
    THEN "page"
    ELSE IF SseQ > 0 /\ SseQ >= in.qGql /\ SseQ >= in.qJson /\ SseQ >= MixedQ THEN "sse"
    ELSE IF MixedQ > 0 /\ MixedQ >= in.qGql /\ MixedQ >= in.qJson THEN "multipart"
    ELSE NegotiateFormat

\* (Received(m), Negotiated(n))
Receive ==
    /\ stage = "received"
    /\ LET n == Negotiated IN
       IF n = "page" THEN Finish("page") /\ UNCHANGED fmt
       ELSE IF n = "none" THEN Finish("notAcceptable") /\ UNCHANGED fmt
       ELSE /\ fmt' = n
            /\ CASE Safe -> Goto("decodingQuery")
                 [] in.method = "POST" -> Goto("checkingContentType")
                 [] OTHER -> Finish("methodNotAllowed")
    /\ UNCHANGED <<in, seen, executed>>

\* (DecodingQuery(f), QueryDecoded(sel)): extract.rs decode_get + query_event.
DecodeQuery ==
    /\ stage = "decodingQuery"
    \* `selects_mutation` (params.rs) only tells a mutation from the rest: a
    \* subscription is decoded like a query.
    /\ \E ok \in {"yes", "no"}, sel \in {"query", "mutation", "subscription"} :
         /\ seen' = [seen EXCEPT !.paramsOk = ok, !.selects = sel]
         /\ IF in.queryKey = "none" \/ ok = "no" THEN Finish("badRequest")
            ELSE IF sel = "mutation" THEN Finish("mutationOverGet")
            ELSE Goto("decoded")
    /\ UNCHANGED <<in, fmt, executed>>

\* (CheckingContentType(f), ContentType(ok)): params::check_content_type.
CheckContentType ==
    /\ stage = "checkingContentType"
    /\ \E ct \in {"json", "other"} :
         /\ seen' = [seen EXCEPT !.contentType = ct]
         /\ IF ct /= "json" THEN Finish("unsupportedMediaType") ELSE Goto("readingBody")
    /\ UNCHANGED <<in, fmt, executed>>

\* (ReadingBody(f), BodyDecoded(r)): service.rs read_body (declared length,
\* then Limited) and params::from_json_body; body_event.
ReadBody ==
    /\ stage = "readingBody"
    /\ \E d \in {"none", "small", "large"}, a \in {"small", "large"}, ok \in {"yes", "no"} :
         /\ seen' = [seen EXCEPT !.declared = d, !.actual = a, !.bodyOk = ok]
         /\ IF d = "large" \/ a = "large" THEN Finish("payloadTooLarge")
            ELSE IF ok = "no" THEN Finish("badRequest")
            ELSE Goto("decoded")
    /\ UNCHANGED <<in, fmt, executed>>

\* (Decoded(f), Context(ok))
Context ==
    /\ stage = "decoded"
    /\ \E h \in {"none", "accept", "reject"} :
         /\ seen' = [seen EXCEPT !.hook = h]
         /\ IF h = "reject" THEN Finish("hook") ELSE Goto("executing")
    /\ UNCHANGED <<in, fmt, executed>>

\* (Executing(Single(f)), Executed(hasData)). `Server::execute` answers a
\* subscription operation with a request error before any subscribe resolver
\* runs (SUBSCRIPTION_NEEDS_STREAM, no `data`); a GET's operation is what its
\* parameters selected, a POST's is read from its body here.
Execute ==
    /\ stage = "executing"
    /\ fmt \notin {"sse", "multipart"}
    /\ \E op \in (IF Safe THEN {seen.selects} ELSE {"query", "mutation", "subscription"}),
         d \in {"yes", "no"} :
         /\ op = "subscription" => d = "no"
         /\ seen' = [seen EXCEPT !.hasData = d, !.operation = op]
         /\ Finish(IF d = "yes" THEN "data" ELSE "noData")
    /\ executed' = TRUE
    /\ UNCHANGED <<in, fmt>>

\* (Executing(EventStream), Streamed): `Server::subscribe` runs any
\* operation; a request error (no `data`) is the stream's one `next` event
\* (GraphQL over SSE: validation errors "MUST be reported through an
\* accepted SSE connection"), so every outcome is a 200 event stream.
Stream ==
    /\ stage = "executing"
    /\ fmt = "sse"
    /\ \E op \in (IF Safe THEN {seen.selects} ELSE {"query", "mutation", "subscription"}),
         d \in {"yes", "no"} :
         /\ seen' = [seen EXCEPT !.hasData = d, !.operation = op]
         /\ Finish("eventStream")
    /\ executed' = TRUE
    /\ UNCHANGED <<in, fmt>>

\* (Executing(Multipart), Streamed | Executed(no data)):
\* `Server::execute_incremental` runs a query or mutation as its payloads, a
\* 200 multipart response; a request error (a subscription operation among
\* them) has no payloads and is one GraphQL response, 400 in
\* graphql-response+json.
Multipart ==
    /\ stage = "executing"
    /\ fmt = "multipart"
    /\ \E op \in (IF Safe THEN {seen.selects} ELSE {"query", "mutation", "subscription"}),
         d \in {"yes", "no"} :
         /\ op = "subscription" => d = "no"
         /\ seen' = [seen EXCEPT !.hasData = d, !.operation = op]
         /\ IF d = "yes" THEN Finish("multipart")
            ELSE /\ stage' = "done" /\ reply' = "noData"
                 /\ status' = 400 /\ ctype' = "gql" /\ allow' = "none"
    /\ executed' = TRUE
    /\ UNCHANGED <<in, fmt>>

Steps == Receive \/ DecodeQuery \/ CheckContentType \/ ReadBody \/ Context \/ Execute \/ Stream
         \/ Multipart
Terminated == stage = "done" /\ UNCHANGED vars

Next == Steps \/ Terminated

Spec == Init /\ [][Next]_vars /\ WF_vars(Steps)

-----------------------------------------------------------------------------
\* Properties (the same as asis/HttpRequestAsIs.tla). "§" is the
\* GraphQL-over-HTTP draft (http-spec.graphql.org/draft, fetched 2026-12-05).

Done == stage = "done"
GraphQLBody == ctype \in {"gql", "json"}
MaxQ == IF in.qGql > in.qJson THEN in.qGql ELSE in.qJson
QOf(c) == IF c = "gql" THEN in.qGql ELSE in.qJson
WellFormed ==
    /\ (in.method = "POST") =>
         (seen.contentType = "json" /\ seen.declared \in {"none", "small"}
          /\ seen.actual = "small" /\ seen.bodyOk = "yes")
    /\ Safe => (in.queryKey /= "none" /\ seen.paramsOk = "yes")

\* §5.4: "If the GraphQL result does not contain the data entry ... the
\* server MUST reply with an appropriate 4xx or 5xx status code" (for every
\* media type), and a result with non-null data MUST be 2xx.
RequestErrorIsNot2xx == (Done /\ GraphQLBody /\ ~(executed /\ seen.hasData = "yes")) => status >= 400
DataIs2xx == (Done /\ executed /\ seen.hasData = "yes") => status = 200

\* §5.1: a legacy client (application/json, or no Accept) is served "as if
\* the request had specified Accept: application/graphql-response+json,
\* except any response that produces a 2xx status code should replace the
\* Content-Type header with Content-Type: application/json".
Non2xxIsGraphQLResponseJson ==
    (Done /\ GraphQLBody /\ status >= 400 /\ status /= 406) => ctype = "gql"
SuccessIsNegotiated == (Done /\ GraphQLBody /\ status < 300) => ctype = fmt

\* §5.1: "the server MUST respect the given Accept header and attempt to
\* encode the response in the highest priority media type listed that is
\* supported". With the page on, text/html is one of those types.
PageRespectsAccept == (Done /\ ctype = "html")
                          => (in.qHtml >= MaxQ /\ in.qHtml >= SseQ /\ in.qHtml >= MixedQ)
NegotiatedIsPreferred ==
    (Done /\ GraphQLBody /\ status < 300 /\ in.acceptSent) => QOf(ctype) = MaxQ /\ MaxQ > 0
\* A request that carries a query is a GraphQL request, never the page.
PageOnlyWithoutQuery == (Done /\ ctype = "html") => in.queryKey = "none"
\* §5.1: 406 "and stop processing the request" only when nothing is acceptable.
NotAcceptableIffNothingAcceptable ==
    Done => ((status = 406) <=>
               (in.acceptSent /\ in.qGql = 0 /\ in.qJson = 0 /\ SseQ = 0 /\ MixedQ = 0
                /\ ctype /= "html"))

\* RFC 9110 §9.1 "All general-purpose servers MUST support the methods GET
\* and HEAD", which the draft defers to (§5 Note): HEAD is answered like GET.
HeadIsServed == (Done /\ in.method = "HEAD" /\ status = 405) => seen.selects = "mutation"
\* §4.3: "GET requests MUST NOT be used for executing mutation operations."
NoMutationOverSafeMethod == executed => ~(Safe /\ seen.selects = "mutation")
\* §4.3 Note / RFC 9110 §15.5.6: 405 carries Allow.
AllowIff405 == Done => ((status = 405) <=> (allow /= "none"))
\* A subscription over plain HTTP is a request error (400,
\* application/graphql-response+json), never a 405 and never a 2xx.
SubscriptionIsRequestError ==
    (Done /\ seen.operation = "subscription" /\ fmt /= "sse")
        => (status = 400 /\ ctype = "gql" /\ allow = "none")
\* GraphQL over SSE: a request that negotiated the stream and is
\* well-formed is always a 200 text/event-stream (subscriptions, other
\* operations and request errors alike), unless the hook answers itself.
StreamIs200 == (Done /\ executed /\ fmt = "sse") => (status = 200 /\ ctype = "sse")
\* A stream is sent only to a client that listed text/event-stream at least
\* as high as the GraphQL JSON types, with streams on.
StreamRespectsAccept == (Done /\ ctype = "sse") => (SseQ > 0 /\ SseQ >= MaxQ)
\* A multipart response only for a client that listed multipart/mixed at
\* least as high as the GraphQL JSON types (and above the event stream), on.
MultipartRespectsAccept == (Done /\ ctype = "multipart")
                               => (MixedQ > 0 /\ MixedQ >= MaxQ /\ MixedQ > SseQ)
\* A multipart response always carries data: request errors are not parts.
MultipartHasData == (Done /\ ctype = "multipart") => seen.hasData = "yes"
\* Malformed requests are rejected before any stream, with their status.
MalformedIsNotStreamed == (Done /\ ~executed) => ctype \notin {"sse", "multipart"}
ExecutesOnlyWellFormed == executed => (WellFormed /\ seen.hook /= "reject")
\* The stage is Done exactly when a reply is decided; Done is final.
ReplyIffDone == (stage = "done") <=> (reply /= "none")
DoneIsFinal == [][stage = "done" => UNCHANGED vars]_vars
Finishes == <>Done

\* Probes: each outcome is reachable.
ProbeOkGql == ~(Done /\ status = 200 /\ ctype = "gql")
ProbeOkJson == ~(Done /\ status = 200 /\ ctype = "json")
ProbeRequestError == ~(Done /\ executed /\ status = 400)
ProbeMalformed == ~(Done /\ ~executed /\ status = 400)
ProbeMutationOverGet == ~(Done /\ status = 405 /\ allow = "POST")
ProbeMethod == ~(Done /\ status = 405 /\ allow /= "POST")
ProbeNotAcceptable == ~(Done /\ status = 406)
ProbeTooLarge == ~(Done /\ status = 413)
ProbeUnsupportedType == ~(Done /\ status = 415)
ProbeHookRejects == ~(Done /\ ctype = "custom")
ProbePage == ~(Done /\ ctype = "html")
ProbeSubscriptionOverPost == ~(Done /\ executed /\ in.method = "POST" /\ seen.operation = "subscription" /\ fmt /= "sse")
ProbeSubscriptionStreams == ~(Done /\ ctype = "sse" /\ seen.operation = "subscription")
ProbeStreamedRequestError == ~(Done /\ ctype = "sse" /\ seen.hasData = "no")
ProbeStreamRejected == ~(Done /\ fmt = "sse" /\ ~executed /\ status = 400)
ProbeMultipart == ~(Done /\ ctype = "multipart")
ProbeMultipartRequestError == ~(Done /\ fmt = "multipart" /\ executed /\ status = 400)
ProbeSubscriptionOverGet == ~(Done /\ executed /\ Safe /\ seen.operation = "subscription" /\ fmt /= "sse")
=============================================================================
