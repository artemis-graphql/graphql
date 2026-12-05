---------------------------- MODULE HttpRequestAsIs ----------------------------
\* As-is model of one request through `GraphQL::handle` (src/service.rs)
\* before its lifecycle was made explicit; the fixed model is ../HttpRequest.tla.
\*
\* The lifecycle lived in early returns and in three separate decisions:
\*   graphiql::wants_page        graphiql.rs:73   its own Accept scan (any
\*                                                 `text/html` with q > 0,
\*                                                 other types ignored) and
\*                                                 its own, undecoded, check
\*                                                 for a `query` key
\*   ResponseFormat::negotiate   format.rs:70     None -> 406 (service.rs:217)
\*   GraphQL::decode             service.rs:239   GET: decode_get (extract.rs:17,
\*                                                 mutation -> 405 Allow: POST);
\*                                                 POST: check_content_type ->
\*                                                 read_body (declared length,
\*                                                 then Limited) -> from_json_body;
\*                                                 anything else (HEAD too) ->
\*                                                 405 Allow: GET, POST
\*   rejection.with_format       service.rs:222   rejections sent in the
\*                                                 negotiated media type
\*   context hook                service.rs:225   Err(response) sent as is
\*   ResponseFormat::status_for  format.rs:49     no `data` -> 400 under
\*                                                 graphql-response+json,
\*                                                 200 under application/json
\* `GraphQLRequest::from_request` (extract.rs:113) repeats the same steps
\* without the page and the hook.
\*
\* One request is modelled: the service holds no mutable state shared between
\* requests (`poll_ready` is always ready, `call` clones Arc'd config), so
\* requests do not interact. Every input is chosen in Init; each pipeline
\* stage is one action, so the checker covers every combination of inputs.
\*
\* `Accept` is abstracted to the quality (0 = not acceptable or not listed,
\* 1, 2) the header gives each media type, after RFC 9110 matching (the most
\* specific range decides). The range parser and the wildcard/specificity rules
\* are pinned row by row by the unit tests in src/lifecycle.rs.
EXTENDS Naturals

Q == 0..2
Methods == {"GET", "HEAD", "POST", "PUT"}
Formats == {"gql", "json"}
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
    graphiql   : BOOLEAN,         \* feature on and GraphQL::graphiql(true)
    queryKey   : {"none", "plain", "encoded"}  \* GET: no key, `query`, `%71uery`
]
Seen == [
    paramsOk    : {Unset, "yes", "no"},   \* GET: the query string decodes
    selects     : {Unset, "query", "mutation"},  \* query + operationName
    contentType : {Unset, "json", "other"},
    declared    : {Unset, "none", "small", "large"},  \* Content-Length vs limit
    actual      : {Unset, "small", "large"},          \* bytes the body yields
    bodyOk      : {Unset, "yes", "no"},   \* JSON parses into well-formed params
    hook        : {Unset, "none", "accept", "reject"},
    hasData     : {Unset, "yes", "no"}    \* the executed response has `data`
]
NothingSeen == [paramsOk |-> Unset, selects |-> Unset, contentType |-> Unset,
                declared |-> Unset, actual |-> Unset, bodyOk |-> Unset,
                hook |-> Unset, hasData |-> Unset]

VARIABLES
    in,       \* request line and headers (fixed)
    seen,     \* what later stages read
    stage,    \* "received" | "negotiated" | "reading" | "decoded" | "contextual" | "done"
    fmt,      \* negotiated GraphQL media type, "none" before negotiation
    status,   \* HTTP status sent (0 before done)
    ctype,    \* Content-Type sent: "gql" | "json" | "html" | "custom" | "none"
    allow,    \* Allow header: "none" | "POST" | "GET, POST"
    executed  \* whether Server::execute ran

vars == <<in, seen, stage, fmt, status, ctype, allow, executed>>

TypeOK ==
    /\ in \in Heads
    /\ seen \in Seen
    /\ stage \in {"received", "negotiated", "reading", "decoded", "contextual", "done"}
    /\ fmt \in Formats \cup {"none"}
    /\ status \in {0, 200, 400, 401, 405, 406, 413, 415}
    /\ ctype \in {"gql", "json", "html", "custom", "none"}
    /\ allow \in {"none", "POST", "GET, POST"}
    /\ executed \in BOOLEAN

Init ==
    /\ in \in Heads
    /\ in.acceptSent = FALSE => (in.qGql = 0 /\ in.qJson = 0 /\ in.qHtml = 0)
    /\ in.method \notin {"GET", "HEAD"} => in.queryKey = "none"
    /\ seen = NothingSeen
    /\ stage = "received" /\ fmt = "none" /\ status = 0 /\ ctype = "none"
    /\ allow = "none" /\ executed = FALSE

Finish(s, c, a) ==
    /\ stage' = "done" /\ status' = s /\ ctype' = c /\ allow' = a
Goto(st) == stage' = st /\ UNCHANGED <<status, ctype, allow>>

\* format.rs:70 negotiate: no Accept -> json; nothing acceptable -> none;
\* higher q wins; an exact tie prefers graphql-response+json.
Negotiate(i) ==
    IF ~i.acceptSent THEN "json"
    ELSE IF i.qGql = 0 /\ i.qJson = 0 THEN "none"
    ELSE IF i.qJson > i.qGql THEN "json" ELSE "gql"

\* service.rs:212-219
Receive ==
    /\ stage = "received"
    /\ IF in.graphiql /\ in.method = "GET" /\ in.queryKey /= "plain" /\ in.qHtml > 0
       THEN Finish(200, "html", "none") /\ UNCHANGED fmt   \* graphiql.rs:73
       ELSE IF Negotiate(in) = "none"
       THEN Finish(406, "json", "none") /\ UNCHANGED fmt   \* service.rs:217
       ELSE Goto("negotiated") /\ fmt' = Negotiate(in)
    /\ UNCHANGED <<in, seen, executed>>

\* service.rs:244-251; GET is extract.rs:17 (from_query_string, then
\* selects_mutation); rejections are sent with_format(fmt) (service.rs:222).
DecodeGet ==
    /\ stage = "negotiated" /\ in.method = "GET"
    /\ \E ok \in {"yes", "no"}, sel \in {"query", "mutation"} :
         /\ seen' = [seen EXCEPT !.paramsOk = ok, !.selects = sel]
         /\ IF in.queryKey = "none" \/ ok = "no" THEN Finish(400, fmt, "none")
            ELSE IF sel = "mutation" THEN Finish(405, fmt, "POST")
            ELSE Goto("decoded")
    /\ UNCHANGED <<in, fmt, executed>>

\* service.rs:246-247 check_content_type (params.rs:38)
CheckContentType ==
    /\ stage = "negotiated" /\ in.method = "POST"
    /\ \E ct \in {"json", "other"} :
         /\ seen' = [seen EXCEPT !.contentType = ct]
         /\ IF ct /= "json" THEN Finish(415, fmt, "none") ELSE Goto("reading")
    /\ UNCHANGED <<in, fmt, executed>>

\* service.rs:255-277 read_body (declared length first, then Limited) and
\* params.rs:68 from_json_body.
ReadBody ==
    /\ stage = "reading"
    /\ \E d \in {"none", "small", "large"}, a \in {"small", "large"}, ok \in {"yes", "no"} :
         /\ seen' = [seen EXCEPT !.declared = d, !.actual = a, !.bodyOk = ok]
         /\ IF d = "large" \/ a = "large" THEN Finish(413, fmt, "none")
            ELSE IF ok = "no" THEN Finish(400, fmt, "none")
            ELSE Goto("decoded")
    /\ UNCHANGED <<in, fmt, executed>>

\* extract.rs:28 unsupported_method (HEAD included)
OtherMethod ==
    /\ stage = "negotiated" /\ in.method \notin {"GET", "POST"}
    /\ Finish(405, fmt, "GET, POST")
    /\ UNCHANGED <<in, seen, fmt, executed>>

\* service.rs:225-235
Context ==
    /\ stage = "decoded"
    /\ \E h \in {"none", "accept", "reject"} :
         /\ seen' = [seen EXCEPT !.hook = h]
         /\ IF h = "reject" THEN Finish(401, "custom", "none") ELSE Goto("contextual")
    /\ UNCHANGED <<in, fmt, executed>>

\* service.rs:236, format.rs:49
Execute ==
    /\ stage = "contextual"
    /\ \E d \in {"yes", "no"} :
         /\ seen' = [seen EXCEPT !.hasData = d]
         /\ Finish(IF fmt = "gql" /\ d = "no" THEN 400 ELSE 200, fmt, "none")
    /\ executed' = TRUE
    /\ UNCHANGED <<in, fmt>>

Steps == Receive \/ DecodeGet \/ CheckContentType \/ ReadBody \/ OtherMethod
         \/ Context \/ Execute
Terminated == stage = "done" /\ UNCHANGED vars

Next == Steps \/ Terminated

Spec == Init /\ [][Next]_vars /\ WF_vars(Steps)

-----------------------------------------------------------------------------
\* Properties (the same in ../HttpRequest.tla). "§" is the GraphQL-over-HTTP
\* draft (http-spec.graphql.org/draft, fetched 2026-12-05).

Done == stage = "done"
Safe == in.method \in {"GET", "HEAD"}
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
PageRespectsAccept == (Done /\ ctype = "html") => in.qHtml >= MaxQ
NegotiatedIsPreferred ==
    (Done /\ GraphQLBody /\ status < 300 /\ in.acceptSent) => QOf(ctype) = MaxQ /\ MaxQ > 0
\* A request that carries a query is a GraphQL request, never the page.
PageOnlyWithoutQuery == (Done /\ ctype = "html") => in.queryKey = "none"
\* §5.1: 406 "and stop processing the request" only when nothing is acceptable.
NotAcceptableIffNothingAcceptable ==
    Done => ((status = 406) <=> (in.acceptSent /\ in.qGql = 0 /\ in.qJson = 0 /\ ctype /= "html"))

\* RFC 9110 §9.1 "All general-purpose servers MUST support the methods GET
\* and HEAD", which the draft defers to (§5 Note): HEAD is answered like GET.
HeadIsServed == (Done /\ in.method = "HEAD" /\ status = 405) => seen.selects = "mutation"
\* §4.3: "GET requests MUST NOT be used for executing mutation operations."
NoMutationOverSafeMethod == executed => ~(Safe /\ seen.selects = "mutation")
\* §4.3 Note / RFC 9110 §15.5.6: 405 carries Allow.
AllowIff405 == Done => ((status = 405) <=> (allow /= "none"))
ExecutesOnlyWellFormed == executed => (WellFormed /\ seen.hook /= "reject")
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
=============================================================================
