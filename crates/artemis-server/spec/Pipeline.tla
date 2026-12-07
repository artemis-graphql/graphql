------------------------------- MODULE Pipeline -------------------------------
\* Model of a built server's instrumentation pipeline (src/pipeline.rs) and
\* the route a request takes through it (`Server::execute`,
\* `execution_request`, src/server.rs), composed with the transports'
\* check in front of `execute` (artemis-axum: `handles_persisted_requests`).
\*
\* Build (`ServerBuilder::build`, step 6 and the assembly after it):
\*   - the persisted-operations setters (`persisted_operations` = explicit,
\*     `trusted_operations` = allow-list or permissive,
\*     `automatic_persisted_queries`) are decided by `decide_persisted`
\*     (`DecidePersisted`); a conflict is INVALID_PERSISTED_OPERATIONS;
\*   - the list is assembled outermost first: federated tracing, persisted
\*     operations, the document cache, the caller's instrumentations
\*     (`ListOf`), and described by one `Pipeline` value (`Assemble`).
\*
\* A request then arrives once (per behaviour) through a transport:
\*   - `queryless`: no `query` text (an APQ hash or a `documentId`). A
\*     transport answers it with PERSISTED_QUERY_NOT_SUPPORTED, without
\*     calling the server, unless the server says it handles them.
\*   - `entry`: `execute`, or a stream (`subscribe`, `execute_incremental`).
\*   - `kind`: what the persisted operations decide for it (artemis-core's
\*     `decide_parts`, abstracted): "respond" (an error answer: allow-list
\*     rejection, APQ miss, bad version, ...), "validated" (a validated
\*     manifest, store or APQ hit), "plain" (no persisted extension),
\*     "register" (APQ registration: query + hash, not cached yet), "cold"
\*     (a manifest entry not validated yet, or a custom store's source).
\*     Without persisted operations every request is "plain".
\*
\* Routes (`Pipeline::execute_route`, `RouteOf`):
\*   - "resolve" (`Pipeline::Persisted` and `execute` only): the server asks
\*     the persisted operations first (`__resolve_for_server`), which
\*     answers, executes a validated document with only that document as
\*     instrumentation, executes a plain query with only the document cache,
\*     or falls back to the full route for "register" and "cold". For
\*     "register" it does so before running the decision (it avoids hashing
\*     twice); for every other kind it has run it.
\*   - "full": every instrumentation in the list; the persisted operations'
\*     `on_request_start` runs the decision.
\*
\* `AsIs` = TRUE models the code before this pass: `handles_persisted_requests`
\* was `persisted_operations.is_some() || has_request_hooks`, with
\* `has_request_hooks` computed over the whole list, federated tracing
\* (a REQUEST-phase instrumentation) included.
EXTENDS Naturals, FiniteSets

CONSTANTS AsIs

Trusted == {"none", "allowList", "permissive"}
Users == {"none", "observing", "request"}
Kinds == {"respond", "validated", "plain", "register", "cold"}
Steps == {"idle", "transport", "resolving", "full", "answered"}
Outcomes == {"none", "notSupported", "persistedError", "executed", "syntaxError"}
Insts == {"tracing", "persisted", "cache", "user"}
Pipelines == {"bare", "cached", "persisted", "instrumented"}

VARIABLES
    explicit, trusted, apq, tracing, cache, user,   \* the builder's inputs
    stage,      \* "configuring", "rejected", "built"
    entry,      \* "execute" or "stream"
    queryless,  \* the request has no `query` text
    kind,       \* the persisted operations' decision for it
    step,       \* where the request is
    visited,    \* the instrumentations whose hooks saw the request
    decisions,  \* times the persisted decision ran (consulting the store)
    registered, \* an APQ registration was admitted
    outcome

vars == <<explicit, trusted, apq, tracing, cache, user, stage, entry, queryless, kind,
          step, visited, decisions, registered, outcome>>

\* `decide_persisted` (src/pipeline.rs).
DecidePersisted ==
    IF explicit
    THEN IF trusted = "none" /\ ~apq THEN "explicit" ELSE "rejectExplicitCombined"
    ELSE CASE trusted = "allowList" /\ apq -> "rejectAllowListWithApq"
           [] trusted = "permissive" /\ apq -> "trustedAndApq"
           [] trusted /= "none" -> "trusted"
           [] apq -> "apq"
           [] OTHER -> "off"
Rejected == DecidePersisted \in {"rejectExplicitCombined", "rejectAllowListWithApq"}
PersistedOn == DecidePersisted \in {"explicit", "trusted", "apq", "trustedAndApq"}

\* What the builder's documentation promises: the explicit instance is not
\* combined with the other two setters, and an allow-list not with APQ.
Conflict == (explicit /\ (trusted /= "none" \/ apq)) \/ (trusted = "allowList" /\ apq)

\* The list `build` installs.
ListOf ==
    (IF tracing THEN {"tracing"} ELSE {}) \cup (IF PersistedOn THEN {"persisted"} ELSE {})
    \cup (IF cache THEN {"cache"} ELSE {}) \cup (IF user /= "none" THEN {"user"} ELSE {})

\* `assemble` (src/pipeline.rs).
Assemble ==
    IF tracing \/ user /= "none" THEN "instrumented"
    ELSE IF PersistedOn THEN "persisted"
    ELSE IF cache THEN "cached"
    ELSE "bare"

\* `Pipeline::execute_route`.
RouteOf == IF Assemble = "persisted" /\ entry = "execute" THEN "resolve" ELSE "full"

\* The instrumentations with a REQUEST-phase hook.
RequestHooked ==
    (ListOf \cap {"tracing", "persisted"}) \cup (IF user = "request" THEN {"user"} ELSE {})

\* `Server::handles_persisted_requests`.
Handles ==
    IF AsIs
    THEN PersistedOn \/ RequestHooked /= {}   \* has_request_hooks over the whole list
    ELSE \/ Assemble = "persisted"
         \/ Assemble = "instrumented" /\ (PersistedOn \/ user = "request")

\* `Pipeline::copies_extensions`: the full route copies the extensions for
\* the instrumentations that read them.
CopiesExtensions == Assemble \in {"persisted", "instrumented"}
ReadsExtensions == ListOf \cap {"tracing", "persisted", "user"} /= {}

\* What the full route answers: the reference the fast route must match.
FullOutcome ==
    CASE kind = "respond" -> "persistedError"
      [] queryless /\ ~PersistedOn -> "syntaxError"   \* unless a caller's hook resolves it
      [] OTHER -> "executed"

TypeOK ==
    /\ explicit \in BOOLEAN /\ trusted \in Trusted /\ apq \in BOOLEAN
    /\ tracing \in BOOLEAN /\ cache \in BOOLEAN /\ user \in Users
    /\ stage \in {"configuring", "rejected", "built"}
    /\ entry \in {"execute", "stream"} /\ queryless \in BOOLEAN /\ kind \in Kinds
    /\ step \in Steps /\ visited \subseteq Insts /\ decisions \in 0..2
    /\ registered \in BOOLEAN /\ outcome \in Outcomes

Init ==
    /\ explicit \in BOOLEAN /\ trusted \in Trusted /\ apq \in BOOLEAN
    /\ tracing \in BOOLEAN /\ cache \in BOOLEAN /\ user \in Users
    /\ stage = "configuring"
    /\ entry = "execute" /\ queryless = FALSE /\ kind = "plain"
    /\ step = "idle" /\ visited = {} /\ decisions = 0 /\ registered = FALSE
    /\ outcome = "none"

Inputs == <<explicit, trusted, apq, tracing, cache, user>>

\* `ServerBuilder::build`: step 6, then the assembly.
Build ==
    /\ stage = "configuring"
    /\ stage' = IF Rejected THEN "rejected" ELSE "built"
    /\ UNCHANGED <<Inputs, entry, queryless, kind, step, visited, decisions, registered, outcome>>

\* A request arrives at a transport. Without persisted operations, the
\* decision is "plain" for every request (there is nothing to decide).
Arrive ==
    /\ stage = "built" /\ step = "idle"
    /\ \E e \in {"execute", "stream"}, q \in BOOLEAN, k \in Kinds :
        /\ PersistedOn \/ k = "plain"
        /\ q => k \in {"respond", "validated", "cold", "plain"}
        /\ ~q => k \in {"respond", "validated", "cold", "plain", "register"}
        /\ entry' = e /\ queryless' = q /\ kind' = k
    /\ step' = "transport"
    /\ UNCHANGED <<Inputs, stage, visited, decisions, registered, outcome>>

\* The transport answers a queryless request itself, or calls the server.
Transport ==
    /\ step = "transport"
    /\ IF queryless /\ ~Handles
       THEN /\ step' = "answered" /\ outcome' = "notSupported"
            /\ UNCHANGED decisions
       ELSE /\ step' = IF RouteOf = "resolve" THEN "resolving" ELSE "full"
            \* `__resolve_for_server` runs the decision, except for an APQ
            \* registration it hands to the full route first.
            /\ decisions' = IF RouteOf = "resolve" /\ kind /= "register"
                            THEN decisions + 1 ELSE decisions
            /\ UNCHANGED outcome
    /\ UNCHANGED <<Inputs, stage, entry, queryless, kind, visited, registered>>

\* `Server::execute`'s match on `ServerPersistedResolution`.
Resolved ==
    /\ step = "resolving"
    /\ CASE kind = "respond" ->
              /\ step' = "answered" /\ outcome' = "persistedError"
              /\ visited' = {"persisted"}
         [] kind = "validated" ->
              /\ step' = "answered" /\ outcome' = "executed"
              /\ visited' = {"persisted"}
         [] kind = "plain" ->   \* only the document cache, when installed
              /\ step' = "answered" /\ outcome' = "executed"
              /\ visited' = {"persisted"} \cup (ListOf \cap {"cache"})
         [] OTHER ->            \* "register", "cold": NeedsFullPipeline
              /\ step' = "full" /\ UNCHANGED <<outcome, visited>>
    /\ UNCHANGED <<Inputs, stage, entry, queryless, kind, decisions, registered>>

\* The full route: every instrumentation in the list.
Full ==
    /\ step = "full"
    /\ step' = "answered"
    /\ visited' = ListOf
    /\ decisions' = IF PersistedOn THEN decisions + 1 ELSE decisions
    /\ registered' = (kind = "register")
    /\ \E o \in IF queryless /\ ~PersistedOn /\ user = "request"
                THEN {"executed", "syntaxError"}   \* a caller's hook may resolve it
                ELSE {FullOutcome} :
         outcome' = o
    /\ UNCHANGED <<Inputs, stage, entry, queryless, kind>>

Terminated ==
    /\ (stage = "rejected" \/ step = "answered")
    /\ UNCHANGED vars

Next == Build \/ Arrive \/ Transport \/ Resolved \/ Full \/ Terminated

Spec == Init /\ [][Next]_vars
        /\ WF_vars(Build) /\ WF_vars(Arrive) /\ WF_vars(Transport)
        /\ WF_vars(Resolved) /\ WF_vars(Full)

-----------------------------------------------------------------------------
\* The build rejects exactly the documented conflicts.
RejectsExactlyConflicts == stage /= "configuring" => ((stage = "rejected") <=> Conflict)
\* A built server runs every instrumentation that was asked for, and its
\* flags describe that list.
ServesWhatWasAsked ==
    stage = "built" =>
        /\ ("tracing" \in ListOf) <=> tracing
        /\ ("persisted" \in ListOf) <=> (explicit \/ trusted /= "none" \/ apq)
        /\ ("cache" \in ListOf) <=> cache
        /\ ("user" \in ListOf) <=> (user /= "none")
        /\ (Assemble = "instrumented") <=> (tracing \/ user /= "none")
        /\ CopiesExtensions <=> ReadsExtensions
\* A server says it handles queryless requests exactly when an installed
\* instrumentation may resolve one: the persisted operations, or a caller's
\* REQUEST-phase hook. Federated tracing never does.
HandlesPersistedIsTrue == stage = "built" => (Handles <=> (PersistedOn \/ user = "request"))
\* So a queryless request only fails to parse when a caller's hook chose
\* not to resolve it; otherwise the client is told to send the query.
QuerylessNotMisanswered ==
    (step = "answered" /\ queryless /\ outcome = "syntaxError") => user = "request"
\* No route skips the federated tracing or a caller's instrumentation.
NoSkippedInstrumentation ==
    (step = "answered" /\ outcome /= "notSupported") =>
        ListOf \cap {"tracing", "user"} \subseteq visited
\* The resolve route answers as the full route does...
RoutesAgree ==
    (step = "answered" /\ outcome /= "notSupported" /\ ~(queryless /\ user = "request"))
        => outcome = FullOutcome
\* ... and an APQ registration is admitted on either.
RegistersOnEitherRoute == (step = "answered" /\ kind = "register") => registered
\* Streams never take the resolve route.
StreamsRunTheFullChain == (step = "answered" /\ entry = "stream" /\ outcome /= "notSupported")
                              => visited = ListOf
\* Every request is answered (or the build was rejected).
RequestsAnswered == <>(stage = "rejected" \/ step = "answered")

\* Reachability probes: each must be reported violated.
ProbeRejectedExplicit == ~(stage = "rejected" /\ explicit)
ProbeRejectedAllowListApq == ~(stage = "rejected" /\ ~explicit /\ trusted = "allowList" /\ apq)
ProbeBare == ~(stage = "built" /\ Assemble = "bare")
ProbeCached == ~(stage = "built" /\ Assemble = "cached")
ProbeInstrumentedPersisted == ~(stage = "built" /\ Assemble = "instrumented" /\ PersistedOn)
ProbeNotSupported == ~(step = "answered" /\ outcome = "notSupported")
ProbeFastValidated == ~(step = "answered" /\ kind = "validated" /\ visited = {"persisted"})
ProbeFastPlainCached == ~(step = "answered" /\ kind = "plain" /\ visited = {"persisted", "cache"})
ProbeFastRespond == ~(step = "answered" /\ kind = "respond" /\ visited = {"persisted"})
ProbeRegisteredFromResolve == ~(registered /\ Assemble = "persisted" /\ entry = "execute")
ProbeStreamOnPersisted == ~(step = "answered" /\ entry = "stream" /\ Assemble = "persisted")
ProbeTracingQueryless == ~(step = "answered" /\ queryless /\ tracing /\ ~PersistedOn)
\* Bug P-2 (artemis-core): a cold manifest entry or a custom store's source
\* on the resolve route runs the persisted decision twice (the store is
\* consulted twice); the full route runs it once.
ProbeDecidedTwice == ~(decisions = 2)
=============================================================================
