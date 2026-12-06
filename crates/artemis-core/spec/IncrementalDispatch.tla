-------------------------- MODULE IncrementalDispatch --------------------------
\* Dataloader dispatch for incremental work: the publisher loop
\* (src/incremental/publisher.rs, `publish`) and the request's
\* `BatchDispatcher`, driven by a consumer that polls or stops polling.
\*
\* After the initial payload, a deferred grouped field set `g` waits on a
\* load (its key is queued on the request's loaders) and a stream `s`
\* (an async list) may have its next item ready at every poll (`Endless`)
\* or wait for it like any source. The loop, as in the code:
\*   top     (I-6, Fixes) if a stream is about to resume, units are
\*           running and keys are queued, run a wave first
\*           (`dispatcher.dispatch().await`);
\*           then resumed streams restart;
\*   start   poll every running unit once (`poll_once`, outside the
\*           driver): the stream's batch takes its item if one is ready;
\*           `g` finishes if its key was loaded;
\*   decide  a payload with entries is emitted (YieldOnce: suspended until
\*           the consumer polls again); else, with a stream to resume, back
\*           to top; else wait;
\*   wait    `drive(NextCompletions)`: DispatchDriver.tla's driver, which
\*           starts a wave when every running unit is pending with keys
\*           queued, and otherwise returns Pending with the units' wakers
\*           registered.
\* A wave (`dispatch()`) resolves on its own (the batch loader's I/O,
\* `WaveDone`), waking the task that polls it.
\*
\* Re-derived for PR #42's inline paths (`start_and_poll_task`): a resumed
\* stream batch is started and polled in `start`, and when its item plan
\* is always synchronous (no resolvers: it queues no keys) it completes
\* there without entering `running` (`start_stream_batch`); when its
\* source is pending it enters `running` without a second poll (its waker
\* is registered by the first). A resolver-free deferred group completes
\* the same way and queues no keys either. So `start` is unchanged: the
\* stream takes its item if one is ready, whichever way it runs, and the
\* top-of-loop wave's `!running.is_empty()` is `GRunning` (only `g` can
\* hold keys: a unit that completed inline never queued any).
\*
\* `Fixes = FALSE` (asis/IncrementalDispatchAsIs.cfg) is the loop without
\* the top-of-loop wave: an endless ready stream keeps the loop from ever
\* reaching `wait`, so `g`'s key is never dispatched (`DeferredLoadResolves`
\* fails). `Fixes = TRUE` (IncrementalDispatch.cfg) passes.
EXTENDS Naturals

CONSTANT Fixes

VARIABLES pc, gst, sst, resume, entries, consumer, woken, endless, emitted

vars == <<pc, gst, sst, resume, entries, consumer, woken, endless, emitted>>

\* gst: "computing" (has not queued its key yet: it does at its next
\*      poll), "queued" (pending, key queued), "inflight" (in a wave), "loaded"
\*      (its waker fired: finishes when polled), "done" (delivered).
\* sst: "running" (batch waiting for an item), "ready" (an item is ready
\*      for the running batch), "resume" (batch done, in `graph.resume`).
\* consumer: "polling" (inside poll_next), "waiting" (got Pending, awaits
\*      its waker), "away" (holds the payload, not polling yet).
TypeOK ==
    /\ pc \in {"top", "dispatching", "start", "decide", "wait", "waveInWait", "emitted", "dropped"}
    /\ gst \in {"computing", "queued", "inflight", "loaded", "done"}
    /\ sst \in {"running", "ready", "resume"}
    /\ resume \in BOOLEAN /\ entries \in BOOLEAN /\ woken \in BOOLEAN /\ endless \in BOOLEAN
    /\ consumer \in {"polling", "waiting", "away"}
    /\ emitted \in 0..3

\* Right after the initial payload was taken: g is waiting on its key, the
\* stream's first batch is queued to start.
Init ==
    /\ pc = "top" /\ gst \in {"computing", "queued"} /\ sst = "resume" /\ resume = TRUE
    /\ entries = FALSE /\ consumer = "polling" /\ woken = FALSE
    /\ endless \in BOOLEAN /\ emitted = 0

KeysQueued == gst = "queued"
GRunning == gst /= "done"

Top ==
    /\ pc = "top" /\ consumer = "polling"
    /\ IF Fixes /\ resume /\ GRunning /\ KeysQueued
       THEN /\ pc' = "dispatching" /\ gst' = "inflight"
            /\ UNCHANGED <<sst, resume, entries, consumer, woken, endless, emitted>>
       ELSE /\ pc' = "start"
            /\ sst' = IF resume THEN "running" ELSE sst
            /\ resume' = FALSE
            /\ UNCHANGED <<gst, entries, consumer, woken, endless, emitted>>

\* `dispatcher.dispatch().await` at the top: Pending until the wave is done.
DispatchPending ==
    /\ pc = "dispatching" /\ consumer = "polling" /\ gst = "inflight"
    /\ consumer' = "waiting"
    /\ UNCHANGED <<pc, gst, sst, resume, entries, woken, endless, emitted>>
DispatchDone ==
    /\ pc = "dispatching" /\ consumer = "polling" /\ gst = "loaded"
    /\ pc' = "top"
    /\ UNCHANGED <<gst, sst, resume, entries, consumer, woken, endless, emitted>>

\* The batch loader finishes the wave: g's load resolves, its waker (and the
\* task polling the wave) is woken.
WaveDone ==
    /\ gst = "inflight"
    /\ gst' = "loaded"
    /\ woken' = TRUE
    /\ UNCHANGED <<pc, sst, resume, entries, consumer, endless, emitted>>

\* The source produces an item for the running batch (an endless ready
\* source has one at every poll; see Start).
ItemArrives ==
    /\ sst = "running" /\ ~endless
    /\ sst' = "ready" /\ woken' = TRUE
    /\ UNCHANGED <<pc, gst, resume, entries, consumer, endless, emitted>>

\* poll_once over the running units.
Start ==
    /\ pc = "start" /\ consumer = "polling"
    /\ LET sDone == sst = "ready" \/ (sst = "running" /\ endless)
           gDone == gst = "loaded"
       IN /\ sst' = IF sDone THEN "resume" ELSE sst
          /\ resume' = sDone
          /\ gst' = CASE gDone -> "done" [] gst = "computing" -> "queued" [] OTHER -> gst
          /\ entries' = (sDone \/ gDone)
    /\ pc' = "decide"
    /\ UNCHANGED <<consumer, woken, endless, emitted>>

Decide ==
    /\ pc = "decide" /\ consumer = "polling"
    /\ IF entries
       THEN /\ pc' = "emitted" /\ entries' = FALSE /\ consumer' = "away"
            /\ emitted' = IF emitted < 3 THEN emitted + 1 ELSE emitted
            /\ UNCHANGED <<gst, sst, resume, woken, endless>>
       ELSE IF resume
            THEN /\ pc' = "top" /\ UNCHANGED <<gst, sst, resume, entries, consumer, woken, endless, emitted>>
            ELSE /\ pc' = "wait" /\ UNCHANGED <<gst, sst, resume, entries, consumer, woken, endless, emitted>>

\* drive(NextCompletions): a unit that can finish finishes; else, every unit
\* pending with keys queued starts a wave; else Pending (wakers registered).
Wait ==
    /\ pc = "wait" /\ consumer = "polling"
    /\ IF sst = "ready" \/ gst = "loaded"
       THEN /\ pc' = "start" /\ UNCHANGED <<gst, sst, resume, entries, consumer, woken, endless, emitted>>
       ELSE IF KeysQueued
            THEN /\ pc' = "waveInWait" /\ gst' = "inflight"
                 /\ UNCHANGED <<sst, resume, entries, consumer, woken, endless, emitted>>
            ELSE /\ consumer' = "waiting"
                 /\ UNCHANGED <<pc, gst, sst, resume, entries, woken, endless, emitted>>
WaveInWait ==
    /\ pc = "waveInWait" /\ consumer = "polling"
    /\ IF gst = "loaded"
       THEN pc' = "wait" /\ UNCHANGED <<gst, sst, resume, entries, consumer, woken, endless, emitted>>
       ELSE consumer' = "waiting"
            /\ UNCHANGED <<pc, gst, sst, resume, entries, woken, endless, emitted>>

\* `woken` is the task's wake-up flag: set by a waker, cleared when a poll
\* starts (a wake that fires during a poll is not lost: the runtime polls
\* the task again).
\* The consumer: takes a payload and polls again (when it chooses to), is
\* woken and polls, or drops the stream.
TakeAndPoll ==
    /\ consumer = "away" /\ pc = "emitted"
    /\ consumer' = "polling" /\ pc' = "top" /\ woken' = FALSE
    /\ UNCHANGED <<gst, sst, resume, entries, endless, emitted>>
WokenPoll ==
    /\ consumer = "waiting" /\ woken
    /\ consumer' = "polling" /\ woken' = FALSE
    /\ UNCHANGED <<pc, gst, sst, resume, entries, endless, emitted>>
Drop ==
    /\ pc /= "dropped"
    /\ pc' = "dropped"
    /\ UNCHANGED <<gst, sst, resume, entries, consumer, woken, endless, emitted>>

Finished == (pc = "dropped" \/ gst = "done") /\ UNCHANGED vars

Next ==
    \/ Top \/ DispatchPending \/ DispatchDone \/ WaveDone \/ ItemArrives \/ Start \/ Decide
    \/ Wait \/ WaveInWait \/ TakeAndPoll \/ WokenPoll \/ Drop \/ Finished

\* The consumer keeps polling and the world makes progress; it may still
\* stop polling (Drop is not fair, and holding a payload is allowed:
\* TakeAndPoll is only weakly fair, i.e. it happens if it stays possible).
Fairness ==
    /\ WF_vars(Top) /\ WF_vars(DispatchPending) /\ WF_vars(DispatchDone) /\ WF_vars(WaveDone)
    /\ WF_vars(ItemArrives) /\ WF_vars(Start) /\ WF_vars(Decide) /\ WF_vars(Wait)
    /\ WF_vars(WaveInWait) /\ WF_vars(TakeAndPoll) /\ WF_vars(WokenPoll)
Spec == Init /\ [][Next]_vars /\ Fairness

-----------------------------------------------------------------------------
\* A waiting consumer is never left without a wake-up while something it
\* waits for has happened: the wave finished, or an item arrived while the
\* units are polled. (During a wave the driver polls only the wave, as in
\* DispatchDriver.tla: an item that arrives then is taken once the wave's
\* own wake-up resumes polling the units.)
NoLostWakeup ==
    (consumer = "waiting" /\ (gst = "loaded" \/ (sst = "ready" /\ pc \notin {"dispatching", "waveInWait", "dropped"})))
        => woken

\* A deferred unit's load is dispatched and the unit delivered, unless the
\* stream is dropped, as long as the consumer keeps polling.
DeferredLoadResolves == <>(gst = "done" \/ pc = "dropped")

ProbeEndlessItemsEmitted == ~(endless /\ emitted >= 2)
ProbeWaveAtTop == pc /= "dispatching"
ProbeWaveInWait == pc /= "waveInWait"
ProbeConsumerParked == ~(consumer = "waiting" /\ gst = "inflight")
ProbeDeferredDone == gst /= "done"
=============================================================================
