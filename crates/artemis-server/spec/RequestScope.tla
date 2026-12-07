---------------------------- MODULE RequestScope ----------------------------
\* Model of the per-request dataloader wiring of Server::execute
\* (src/server.rs) composed with artemis-core's DispatchDriver
\* (crates/artemis-core/spec/DispatchDriver.tla) and artemis-dataloader's
\* abort-on-last-drop (crates/artemis-dataloader/spec/BatchWaiters.tla).
\*
\* Server::execute (server.rs, `execute`):
\*   1. new_loader_registry(&data): every factory runs once, before execution;
\*      the registry is fixed afterwards (Ctx::loader only looks loaders up,
\*      so no loader is ever created lazily during execution).
\*   2. RequestScope { loaders, .. } goes into the request data and, when the
\*      registry is not empty, becomes the executor's BatchDispatcher.
\*      Steps 1-2 are skipped for a request when the server registers no
\*      loader factory: the registry would be empty (one loader per factory)
\*      and no dispatcher is set, so the request has no keys to model
\*      (Ctx::loader then fails exactly as on an empty registry). The
\*      request's extensions then go into the request data on their own
\*      (`RequestExtensions`, since PR #57; before, a scope was built for
\*      them); SubscriptionScope.tla checks that `Ctx::request_extensions`
\*      sees them either way.
\*   3. The executor's DispatchDriver starts a wave (dispatch_all: every key
\*      queued on every loader of *this* registry) whenever the execution tree
\*      is Pending with has_pending() — the registry's has_pending.
\*   4. When execution finishes (or the request future is dropped) the scope
\*      is dropped; a loader whose last handle goes aborts its queued keys.
\*
\* Server::execute_incremental (and Server::subscribe for a query or
\* mutation with an active @defer / @stream) uses the same scope for the
\* whole response: steps 1-2 run once, the scope moves into the response
\* stream, and every execution unit (the initial result, each deferred
\* grouped field set, each stream batch) loads through it. Step 3 is one
\* DispatchDriver over all units running at the time (it starts a wave when
\* all of them are Pending), plus the publisher's wave before a ready
\* stream resumes (crates/artemis-core/spec/IncrementalDispatch.tla checks
\* that one: without it a ready stream starved the other units' loads).
\* Step 4 happens when the publisher returns after the last payload was
\* taken, or when the stream is dropped (at any point, mid-wave included).
\*
\* A request's `kind` is "single" (Server::execute) or "incremental". An
\* incremental request's initial result finishes into "streaming": the
\* initial payload was delivered and the scope lives on in the response
\* stream; a deferred unit then loads "d" through the same registry, which
\* is only dispatched while the consumer polls (all work runs inside
\* `poll_next`: `polling`, which the consumer may stop and resume at any
\* time); the response ends ("done", scope dropped) once "d" resolved.
\*
\* Two requests run interleaved on one task. Keys are tagged with the request
\* whose loader holds them:
\*   "a"  a field resolver's load (level 1)
\*   "e"  an entity resolver's load (LoaderEntity, enqueued eagerly)
\*   "b"  a nested key, enqueued while the wave that resolved "a" completes
\*        (a resolver awaiting "a" then loads "b", or the batch loader loads
\*        it on the same registry)
\*   "x"  a load on a DataLoader that is NOT in the request's registry: a
\*        handle that escaped another request (moved into a spawned task or
\*        shared state) or a DataLoader injected as app/request data.
EXTENDS Naturals, FiniteSets

Reqs == {1, 2}
Keys == {"a", "e", "b", "d"}

VARIABLES phase, queued, inflight, awaiting, resolved, foreign, foreignQueued, kind, polling

vars == <<phase, queued, inflight, awaiting, resolved, foreign, foreignQueued, kind, polling>>

Running == {"executing", "streaming"}

TypeOK ==
    /\ phase \in [Reqs -> {"executing", "streaming", "done", "dropped"}]
    /\ kind \in [Reqs -> {"single", "incremental"}]
    /\ polling \in [Reqs -> BOOLEAN]
    /\ queued \in [Reqs -> SUBSET Keys]
    /\ inflight \in [Reqs -> SUBSET Keys]
    /\ awaiting \in [Reqs -> SUBSET Keys]
    /\ resolved \in [Reqs -> SUBSET Keys]
    /\ foreign \in [Reqs -> BOOLEAN]
    /\ foreignQueued \in BOOLEAN

Init ==
    /\ phase = [r \in Reqs |-> "executing"]
    /\ queued = [r \in Reqs |-> {}]
    /\ inflight = [r \in Reqs |-> {}]
    /\ awaiting = [r \in Reqs |-> {}]
    /\ resolved = [r \in Reqs |-> {}]
    /\ foreign = [r \in Reqs |-> FALSE]
    /\ foreignQueued = FALSE
    /\ kind \in [Reqs -> {"single", "incremental"}]
    /\ polling = [r \in Reqs |-> TRUE]

\* A resolver of r loads k from r's own registry (Ctx::loader / EntityCtx).
\* "d" is a deferred unit's load, after the initial payload was delivered.
Load(r, k) ==
    /\ \/ phase[r] = "executing" /\ k \in {"a", "e"}
       \/ phase[r] = "streaming" /\ k = "d" /\ polling[r]
    /\ k \notin awaiting[r] \cup resolved[r]
    /\ queued' = [queued EXCEPT ![r] = @ \cup {k}]
    /\ awaiting' = [awaiting EXCEPT ![r] = @ \cup {k}]
    /\ UNCHANGED <<phase, inflight, resolved, foreign, foreignQueued, kind, polling>>

\* A resolver of r awaits a loader outside r's registry.
LoadForeign(r) ==
    /\ phase[r] = "executing" /\ ~foreign[r]
    /\ foreign' = [foreign EXCEPT ![r] = TRUE]
    /\ foreignQueued' = TRUE
    /\ UNCHANGED <<phase, queued, inflight, awaiting, resolved, kind, polling>>

\* DispatchDriver: the tree is Pending and r's registry has_pending: one wave
\* takes every key queued on r's loaders (LoaderRegistry::dispatch_all).
\* While streaming, the publisher runs only inside the consumer's poll.
StartWave(r) ==
    /\ phase[r] \in Running /\ polling[r] /\ inflight[r] = {} /\ queued[r] /= {}
    /\ inflight' = [inflight EXCEPT ![r] = queued[r]]
    /\ queued' = [queued EXCEPT ![r] = {}]
    /\ UNCHANGED <<phase, awaiting, resolved, foreign, foreignQueued, kind, polling>>

\* The wave completes; a resolved "a" produces the nested key "b".
CompleteWave(r) ==
    /\ phase[r] \in Running /\ inflight[r] /= {}
    /\ resolved' = [resolved EXCEPT ![r] = @ \cup inflight[r]]
    /\ LET nested == IF "a" \in inflight[r] THEN {"b"} ELSE {}
       IN /\ queued' = [queued EXCEPT ![r] = @ \cup nested]
          /\ awaiting' = [awaiting EXCEPT ![r] = @ \cup nested]
    /\ inflight' = [inflight EXCEPT ![r] = {}]
    /\ UNCHANGED <<phase, foreign, foreignQueued, kind, polling>>

\* Execution completes once nothing it awaits is outstanding. An incremental
\* request's initial result moves on to streaming with its scope; the
\* response ends once the deferred unit's load resolved.
Finish(r) ==
    /\ phase[r] \in Running /\ polling[r]
    /\ awaiting[r] \subseteq resolved[r] /\ ~foreign[r] /\ inflight[r] = {}
    /\ IF phase[r] = "executing" /\ kind[r] = "incremental"
       THEN /\ phase' = [phase EXCEPT ![r] = "streaming"]
            /\ UNCHANGED queued
       ELSE /\ phase[r] = "streaming" => "d" \in resolved[r]
            /\ phase' = [phase EXCEPT ![r] = "done"]
            /\ queued' = [queued EXCEPT ![r] = {}]   \* scope dropped: queued keys aborted
    /\ UNCHANGED <<inflight, awaiting, resolved, foreign, foreignQueued, kind, polling>>

\* The consumer of a response stream stops polling (holds a payload, or is
\* busy), and polls again later.
Park(r) ==
    /\ phase[r] = "streaming" /\ polling[r]
    /\ polling' = [polling EXCEPT ![r] = FALSE]
    /\ UNCHANGED <<phase, queued, inflight, awaiting, resolved, foreign, foreignQueued, kind>>
Resume(r) ==
    /\ ~polling[r]
    /\ polling' = [polling EXCEPT ![r] = TRUE]
    /\ UNCHANGED <<phase, queued, inflight, awaiting, resolved, foreign, foreignQueued, kind>>

\* The request future is dropped mid-flight (client gone, timeout).
\* (For an incremental request: the response stream is dropped, at any
\* point after the initial payload too, parked or not.)
DropRequest(r) ==
    /\ phase[r] \in Running
    /\ phase' = [phase EXCEPT ![r] = "dropped"]
    /\ queued' = [queued EXCEPT ![r] = {}]
    /\ inflight' = [inflight EXCEPT ![r] = {}]
    /\ polling' = [polling EXCEPT ![r] = TRUE]
    /\ UNCHANGED <<awaiting, resolved, foreign, foreignQueued, kind>>

Terminated == (\A r \in Reqs : phase[r] \notin Running) /\ UNCHANGED vars
\* A request stuck on a foreign loader has no enabled step of its own.
Stuck == (\E r \in Reqs : phase[r] = "executing" /\ foreign[r]) /\ UNCHANGED vars

Next ==
    \/ \E r \in Reqs, k \in Keys : Load(r, k)
    \/ \E r \in Reqs : LoadForeign(r) \/ StartWave(r) \/ CompleteWave(r) \/ Finish(r) \/ DropRequest(r)
    \/ \E r \in Reqs : Park(r) \/ Resume(r)
    \/ Terminated \/ Stuck

\* The runtime keeps polling (StartWave, CompleteWave are what the driver and
\* the batch loader do once the task is polled); the request is never dropped
\* by fairness. A response stream's consumer may stop polling at any time but
\* comes back (Resume is weakly fair); what runs inside its polls is strongly
\* fair, since parking disables it: a consumer that polls infinitely often
\* gets the deferred load dispatched (one that parks for ever is allowed to,
\* and then nothing is owed, as with a dropped stream).
Spec == Init /\ [][Next]_vars
        /\ \A r \in Reqs : SF_vars(StartWave(r)) /\ WF_vars(CompleteWave(r)) /\ SF_vars(Finish(r))
                         /\ WF_vars(Resume(r)) /\ SF_vars(Load(r, "d"))

-----------------------------------------------------------------------------
\* Waves never mix requests: a request's wave holds only its own keys and
\* only while it is executing (separate registries; the model keys are
\* per-request by construction, so this checks the bookkeeping).
WavesBelongToLiveRequests == \A r \in Reqs : inflight[r] /= {} => phase[r] \in Running
\* The scope is held, with whatever is queued, until the response ends:
\* nothing is queued or in flight on a finished or dropped request, and a
\* streaming request keeps the keys its deferred units queued.
ReleasedAtEnd == \A r \in Reqs : phase[r] \in {"done", "dropped"} => queued[r] = {} /\ inflight[r] = {}
StreamingOnlyIncremental == \A r \in Reqs : phase[r] = "streaming" => kind[r] = "incremental"
\* A response that ended normally had its deferred load resolved.
IncrementalDoneResolvedDeferred ==
    \A r \in Reqs : (phase[r] = "done" /\ kind[r] = "incremental") => "d" \in resolved[r]
\* A finished request has nothing it awaited left unresolved.
DoneMeansResolved == \A r \in Reqs : phase[r] = "done" => awaiting[r] \subseteq resolved[r]
\* Every load awaited on the request's own registry resolves, unless the
\* request is dropped (the PR #12 property, lifted to the server).
OwnLoadsResolve ==
    \A r \in Reqs, k \in Keys :
        (k \in awaiting[r]) ~> (k \in resolved[r] \/ phase[r] = "dropped")
\* Every request finishes or is dropped, unless it awaits a foreign loader.
RequestsFinish ==
    \A r \in Reqs : (phase[r] \in Running /\ ~foreign[r])
        ~> (phase[r] \notin Running \/ foreign[r])

ProbeNestedKeyDispatched == \A r \in Reqs : "b" \notin resolved[r]
ProbeEntityAndFieldInOneWave == \A r \in Reqs : ~({"a", "e"} \subseteq inflight[r])
ProbeInterleaved == ~(inflight[1] /= {} /\ inflight[2] /= {})
ProbeDroppedWithQueued == ~(\E r \in Reqs : phase[r] = "dropped" /\ awaiting[r] \ resolved[r] /= {})
ProbeDone == \A r \in Reqs : phase[r] /= "done"
ProbeDeferredLoadResolved == ~(\E r \in Reqs : "d" \in resolved[r])
ProbeParkedWithQueued == ~(\E r \in Reqs : ~polling[r] /\ queued[r] /= {})
ProbeDroppedWhileStreaming == ~(\E r \in Reqs : phase[r] = "dropped" /\ "d" \in awaiting[r] \ resolved[r])
ProbeIncrementalDone == ~(\E r \in Reqs : phase[r] = "done" /\ kind[r] = "incremental")
\* Accepted limitation: a resolver awaiting a loader outside its registry
\* is never dispatched by the executor (it waits forever unless the code
\* dispatches it itself). Reachable, documented on Ctx::loader / app_data.
ProbeForeignLoaderStuck == ~(\E r \in Reqs : phase[r] = "executing" /\ foreign[r] /\ queued[r] = {} /\ inflight[r] = {})
=============================================================================
