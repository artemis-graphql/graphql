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
\*      loader factory and the request has no extensions: the registry
\*      would be empty (one loader per factory) and no dispatcher is set, so
\*      the request has no keys to model (Ctx::loader then fails exactly as
\*      on an empty registry).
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
\* all of them are Pending), so units are, for this model, one execution
\* tree whose levels arrive over several waves. Step 4 happens when the
\* last payload was taken or the stream is dropped (at any point, mid-wave
\* included). The model's properties are stated per request and carry over;
\* checking the incremental composition explicitly is follow-up work.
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
Keys == {"a", "e", "b"}

VARIABLES phase, queued, inflight, awaiting, resolved, foreign, foreignQueued

vars == <<phase, queued, inflight, awaiting, resolved, foreign, foreignQueued>>

TypeOK ==
    /\ phase \in [Reqs -> {"executing", "done", "dropped"}]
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

\* A resolver of r loads k from r's own registry (Ctx::loader / EntityCtx).
Load(r, k) ==
    /\ phase[r] = "executing" /\ k \in {"a", "e"}
    /\ k \notin awaiting[r] \cup resolved[r]
    /\ queued' = [queued EXCEPT ![r] = @ \cup {k}]
    /\ awaiting' = [awaiting EXCEPT ![r] = @ \cup {k}]
    /\ UNCHANGED <<phase, inflight, resolved, foreign, foreignQueued>>

\* A resolver of r awaits a loader outside r's registry.
LoadForeign(r) ==
    /\ phase[r] = "executing" /\ ~foreign[r]
    /\ foreign' = [foreign EXCEPT ![r] = TRUE]
    /\ foreignQueued' = TRUE
    /\ UNCHANGED <<phase, queued, inflight, awaiting, resolved>>

\* DispatchDriver: the tree is Pending and r's registry has_pending: one wave
\* takes every key queued on r's loaders (LoaderRegistry::dispatch_all).
StartWave(r) ==
    /\ phase[r] = "executing" /\ inflight[r] = {} /\ queued[r] /= {}
    /\ inflight' = [inflight EXCEPT ![r] = queued[r]]
    /\ queued' = [queued EXCEPT ![r] = {}]
    /\ UNCHANGED <<phase, awaiting, resolved, foreign, foreignQueued>>

\* The wave completes; a resolved "a" produces the nested key "b".
CompleteWave(r) ==
    /\ phase[r] = "executing" /\ inflight[r] /= {}
    /\ resolved' = [resolved EXCEPT ![r] = @ \cup inflight[r]]
    /\ LET nested == IF "a" \in inflight[r] THEN {"b"} ELSE {}
       IN /\ queued' = [queued EXCEPT ![r] = @ \cup nested]
          /\ awaiting' = [awaiting EXCEPT ![r] = @ \cup nested]
    /\ inflight' = [inflight EXCEPT ![r] = {}]
    /\ UNCHANGED <<phase, foreign, foreignQueued>>

\* Execution completes once nothing it awaits is outstanding.
Finish(r) ==
    /\ phase[r] = "executing"
    /\ awaiting[r] \subseteq resolved[r] /\ ~foreign[r] /\ inflight[r] = {}
    /\ phase' = [phase EXCEPT ![r] = "done"]
    /\ queued' = [queued EXCEPT ![r] = {}]   \* scope dropped: queued keys aborted
    /\ UNCHANGED <<inflight, awaiting, resolved, foreign, foreignQueued>>

\* The request future is dropped mid-flight (client gone, timeout).
DropRequest(r) ==
    /\ phase[r] = "executing"
    /\ phase' = [phase EXCEPT ![r] = "dropped"]
    /\ queued' = [queued EXCEPT ![r] = {}]
    /\ inflight' = [inflight EXCEPT ![r] = {}]
    /\ UNCHANGED <<awaiting, resolved, foreign, foreignQueued>>

Terminated == (\A r \in Reqs : phase[r] /= "executing") /\ UNCHANGED vars
\* A request stuck on a foreign loader has no enabled step of its own.
Stuck == (\E r \in Reqs : phase[r] = "executing" /\ foreign[r]) /\ UNCHANGED vars

Next ==
    \/ \E r \in Reqs, k \in Keys : Load(r, k)
    \/ \E r \in Reqs : LoadForeign(r) \/ StartWave(r) \/ CompleteWave(r) \/ Finish(r) \/ DropRequest(r)
    \/ Terminated \/ Stuck

\* The runtime keeps polling (StartWave, CompleteWave are what the driver and
\* the batch loader do once the task is polled); the request is never dropped
\* by fairness.
Spec == Init /\ [][Next]_vars
        /\ \A r \in Reqs : WF_vars(StartWave(r)) /\ WF_vars(CompleteWave(r)) /\ WF_vars(Finish(r))

-----------------------------------------------------------------------------
\* Waves never mix requests: a request's wave holds only its own keys and
\* only while it is executing (separate registries; the model keys are
\* per-request by construction, so this checks the bookkeeping).
WavesBelongToLiveRequests == \A r \in Reqs : inflight[r] /= {} => phase[r] = "executing"
\* A finished request has nothing it awaited left unresolved.
DoneMeansResolved == \A r \in Reqs : phase[r] = "done" => awaiting[r] \subseteq resolved[r]
\* Every load awaited on the request's own registry resolves, unless the
\* request is dropped (the PR #12 property, lifted to the server).
OwnLoadsResolve ==
    \A r \in Reqs, k \in Keys :
        (k \in awaiting[r]) ~> (k \in resolved[r] \/ phase[r] = "dropped")
\* Every request finishes or is dropped, unless it awaits a foreign loader.
RequestsFinish ==
    \A r \in Reqs : (phase[r] = "executing" /\ ~foreign[r])
        ~> (phase[r] /= "executing" \/ foreign[r])

ProbeNestedKeyDispatched == \A r \in Reqs : "b" \notin resolved[r]
ProbeEntityAndFieldInOneWave == \A r \in Reqs : ~({"a", "e"} \subseteq inflight[r])
ProbeInterleaved == ~(inflight[1] /= {} /\ inflight[2] /= {})
ProbeDroppedWithQueued == ~(\E r \in Reqs : phase[r] = "dropped" /\ awaiting[r] \ resolved[r] /= {})
ProbeDone == \A r \in Reqs : phase[r] /= "done"
\* Accepted limitation: a resolver awaiting a loader outside its registry
\* is never dispatched by the executor (it waits forever unless the code
\* dispatches it itself). Reachable, documented on Ctx::loader / app_data.
ProbeForeignLoaderStuck == ~(\E r \in Reqs : phase[r] = "executing" /\ foreign[r] /\ queued[r] = {} /\ inflight[r] = {})
=============================================================================
