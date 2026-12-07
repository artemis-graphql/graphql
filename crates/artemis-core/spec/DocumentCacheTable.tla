--------------------------- MODULE DocumentCacheTable ---------------------------
\* One shard of `DocumentCache` (src/cache.rs, `ShardState`): a flat
\* open-addressing table with linear probing that is also the CLOCK ring,
\* resized by `ensure_capacity_for_one_more`, with cluster repair after a
\* removal (`repair_after_clear`, which re-places every entry after the hole
\* until the next empty slot), single- and multi-victim CLOCK eviction
\* (`evict_for_admission`), the in-place update of a resident key, and
\* `TinyLFU` admission (`insert_inner`).
\*
\* Every operation runs under the shard's write lock (`get` under the read
\* lock only touches the entry's atomic `meta`), so each is one atomic step
\* here; the loops are RECURSIVE operators that copy the code's loops. The
\* environment is hostile: any key is inserted (with any weight), looked up,
\* removed, or the shard cleared, in any order; the TinyLFU sketch is
\* abstracted to "any candidate frequency" and "any time ages".
\*
\* The model found no violation: the table as written keeps every property
\* below. There is no Rust transition table to pin (the machine is the data
\* structure). The committed bound (`NKeys = 3`) is too small to tell a
\* repair of only the first hole of a multi-victim eviction from the real
\* one (a broken variant passes too); `NKeys = 4` is out of reach for the
\* checker in reasonable time. That case is covered by
\* `cache::tests::multi_victim_eviction_keeps_every_resident_findable`,
\* which checks `Findable`, `LenAccurate`, `BytesAccurate` and
\* `WithinBounds` on the real `ShardState` after every insert of a
\* 20,000-step colliding workload and fails if only the first hole is
\* repaired.
EXTENDS Integers, Sequences, FiniteSets

\* Up to four documents whose hashes collide at every table size the model
\* reaches (homes mod 4 and mod 8: 0, 0, 1, 7), so a key can sit past two
\* holes of one multi-victim eviction.
Hash == <<0, 8, 1, 7>>

CONSTANTS
    NKeys,       \* number of documents (<= 4)
    Weights,     \* possible source byte lengths of an insert
    MaxEntries,  \* `ShardState::max_entries`
    MaxBytes,    \* `ShardState::max_bytes`
    MaxFreq      \* saturating frequency (15 in the code)

None == 0
Keys == 1..NKeys
Max(a, b) == IF a > b THEN a ELSE b
Min(a, b) == IF a < b THEN a ELSE b
RECURSIVE Pow2AtLeast(_, _)
Pow2AtLeast(n, p) == IF p >= n THEN p ELSE Pow2AtLeast(n, 2 * p)
\* `max_entries.saturating_mul(2).next_power_of_two().max(2)`
MaxCap == Max(Pow2AtLeast(MaxEntries * 2, 1), 2)
Idx == 0..(MaxCap - 1)

VARIABLES
    cap,      \* slots.len() (0 or a power of two)
    slots,    \* [Idx -> Keys \cup {None}] (only 0..cap-1 used)
    weight,   \* [Keys -> Nat]: weight of the resident entry of each key
    visited,  \* [Keys -> BOOLEAN]: CLOCK visited bit (meta)
    freq,     \* [Keys -> 0..MaxFreq]: frequency (meta)
    len,
    bytes,
    hand,     \* clock_hand
    last      \* the last operation's outcome, for probes

vars == <<cap, slots, weight, visited, freq, len, bytes, hand, last>>

Home(k, c) == Hash[k] % c

\* Probing: index of `k`, -1 when an empty slot ends the cluster, -2 when the
\* probe wraps the whole table without an empty slot (no termination).
RECURSIVE Scan(_, _, _, _, _)
Scan(s, c, k, i, n) ==
    IF n = 0 THEN -2
    ELSE IF s[i] = None THEN -1
    ELSE IF s[i] = k THEN i
    ELSE Scan(s, c, k, (i + 1) % c, n - 1)
Find(s, c, k) == IF c = 0 THEN -1 ELSE Scan(s, c, k, Home(k, c), c)

RECURSIVE FirstEmpty(_, _, _, _)
FirstEmpty(s, c, i, n) ==
    IF n = 0 \/ s[i] = None THEN i ELSE FirstEmpty(s, c, (i + 1) % c, n - 1)
\* place_entry
Place(s, c, k) == [s EXCEPT ![FirstEmpty(s, c, Home(k, c), c)] = k]

\* repair_after_clear(hole)
RECURSIVE Walk(_, _, _, _)
Walk(s, c, j, n) ==
    IF n = 0 \/ s[j] = None THEN s
    ELSE Walk(Place([s EXCEPT ![j] = None], c, s[j]), c, (j + 1) % c, n - 1)
Repair(s, c, hole) == Walk(s, c, (hole + 1) % c, c)

RECURSIVE RepairAll(_, _, _)
RepairAll(s, c, holes) ==
    IF holes = <<>> THEN s ELSE RepairAll(Repair(s, c, Head(holes)), c, Tail(holes))

Resident(s, c) == {s[i] : i \in {j \in Idx : j < c /\ s[j] # None}}

\* ensure_capacity_for_one_more: rehash in old slot order, hand reset.
RECURSIVE Rehash(_, _, _, _)
Rehash(old, oc, s, c) ==
    IF oc = 0 THEN s
    ELSE LET i == oc - 1
             rest == Rehash(old, i, s, c)
         IN IF old[i] = None THEN rest ELSE Place(rest, c, old[i])
\* (re-placed in increasing old index: Rehash recurses to index 0 first)

EmptyTable == [i \in Idx |-> None]

Grown(c, n) ==
    IF (n + 1) * 2 <= c THEN c
    ELSE IF c = 0 THEN Min(4, MaxCap) ELSE Min(c * 2, MaxCap)

\* The CLOCK sweep of evict_for_admission. st = [hand, steps, vis, victims,
\* count, freed]; returns the final st.
RECURSIVE Sweep(_, _, _, _, _, _, _, _)
Sweep(st, s, c, n, b, fr, w, cf) ==
    IF st.steps = 0
       \/ (n - st.count < MaxEntries /\ b - st.freed + w <= MaxBytes)
    THEN st
    ELSE LET idx == st.hand
             st1 == [st EXCEPT !.hand = (idx + 1) % c, !.steps = @ - 1]
         IN IF s[idx] = None THEN Sweep(st1, s, c, n, b, fr, w, cf)
            ELSE LET k == s[idx] IN
                 IF st.vis[k] THEN Sweep([st1 EXCEPT !.vis[k] = FALSE], s, c, n, b, fr, w, cf)
                 ELSE IF cf > fr[k] /\ ~(\E v \in 1..Len(st.victims) : st.victims[v] = idx)
                      THEN Sweep([st1 EXCEPT !.victims = Append(@, idx),
                                             !.count = @ + 1,
                                             !.freed = @ + weight[k]], s, c, n, b, fr, w, cf)
                      ELSE Sweep(st1, s, c, n, b, fr, w, cf)

TypeOK ==
    /\ cap \in {0} \cup {Pow2AtLeast(4, 1), Pow2AtLeast(8, 1), MaxCap}
    /\ slots \in [Idx -> Keys \cup {None}]
    /\ len \in 0..MaxCap
    /\ hand \in Idx

Init ==
    /\ cap = 0
    /\ slots = EmptyTable
    /\ weight = [k \in Keys |-> 0]
    /\ visited = [k \in Keys |-> FALSE]
    /\ freq = [k \in Keys |-> 0]
    /\ len = 0
    /\ bytes = 0
    /\ hand = 0
    /\ last = "none"

\* store_new(key, freq) on a table without `k`.
StoreNew(s, c, k, w, f, n, b, h, vis, fr, outcome) ==
    LET nc == Grown(c, n)
        s1 == IF nc = c THEN s ELSE Rehash(s, c, EmptyTable, nc)
    IN /\ cap' = nc
       /\ slots' = Place(s1, nc, k)
       /\ len' = n + 1
       /\ bytes' = b + w
       /\ weight' = [weight EXCEPT ![k] = w]
       /\ visited' = [vis EXCEPT ![k] = TRUE]
       /\ freq' = [fr EXCEPT ![k] = Max(1, Min(f, MaxFreq))]
       /\ hand' = IF nc = c THEN h ELSE 0
       /\ last' = outcome

\* insert_inner after the resident check: the cold path, then admission.
Admit(s, c, k, w, n, b, cf, aged) ==
    IF n < MaxEntries /\ b + w <= MaxBytes
    THEN StoreNew(s, c, k, w, 1, n, b, hand, visited, freq, "admitted_cold")
    ELSE LET fr == IF aged
                   THEN [x \in Keys |-> IF x \in Resident(s, c)
                                         THEN Max(1, freq[x] \div 2) ELSE freq[x]]
                   ELSE freq
         IN IF cf <= 1
            THEN /\ freq' = fr
                 /\ last' = "rejected_one_shot"
                 /\ UNCHANGED <<cap, slots, weight, visited, len, bytes, hand>>
            ELSE LET st == Sweep([hand |-> hand % Max(c, 1), steps |-> 2 * c, vis |-> visited,
                                  victims |-> <<>>, count |-> 0, freed |-> 0],
                                 s, c, n, b, fr, w, cf)
                 IN IF n - st.count >= MaxEntries \/ b - st.freed + w > MaxBytes
                    THEN /\ freq' = fr
                         /\ visited' = st.vis
                         /\ hand' = st.hand
                         /\ last' = "rejected_cold_victims"
                         /\ UNCHANGED <<cap, slots, weight, len, bytes>>
                    ELSE LET cleared == [i \in Idx |->
                                IF \E v \in 1..Len(st.victims) : st.victims[v] = i
                                THEN None ELSE s[i]]
                             s2 == RepairAll(cleared, c, st.victims)
                         IN StoreNew(s2, c, k, w, cf, n - st.count, b - st.freed,
                                     st.hand, st.vis, fr,
                                     IF st.count > 1 THEN "admitted_multi_victim"
                                     ELSE "admitted_evicting")

\* `insert_by_key` / `insert_source_str` (weight already within
\* max_document_bytes and the shard's max_bytes).
Insert(k, w, cf, aged) ==
    /\ w <= MaxBytes
    /\ LET i == Find(slots, cap, k) IN
       IF i >= 0
       THEN IF bytes - weight[k] + w <= MaxBytes
            THEN \* update in place (+ record_hit)
                 /\ bytes' = bytes - weight[k] + w
                 /\ weight' = [weight EXCEPT ![k] = w]
                 /\ visited' = [visited EXCEPT ![k] = TRUE]
                 /\ freq' = [freq EXCEPT ![k] = Min(@ + 1, MaxFreq)]
                 /\ last' = "updated"
                 /\ UNCHANGED <<cap, slots, len, hand>>
            ELSE \* remove the old copy, then the normal admission
                 Admit(Repair([slots EXCEPT ![i] = None], cap, i), cap, k, w,
                       len - 1, bytes - weight[k], cf, aged)
       ELSE Admit(slots, cap, k, w, len, bytes, cf, aged)

\* get / get_by_sha256: record_hit under the read lock.
Get(k) ==
    /\ Find(slots, cap, k) >= 0
    /\ visited' = [visited EXCEPT ![k] = TRUE]
    /\ freq' = [freq EXCEPT ![k] = Min(@ + 1, MaxFreq)]
    /\ last' = "hit"
    /\ UNCHANGED <<cap, slots, weight, len, bytes, hand>>

Remove(k) ==
    LET i == Find(slots, cap, k) IN
    /\ i >= 0
    /\ slots' = Repair([slots EXCEPT ![i] = None], cap, i)
    /\ len' = len - 1
    /\ bytes' = bytes - weight[k]
    /\ last' = "removed"
    /\ UNCHANGED <<cap, weight, visited, freq, hand>>

Clear ==
    /\ len > 0
    /\ slots' = EmptyTable
    /\ len' = 0
    /\ bytes' = 0
    /\ hand' = 0
    /\ last' = "cleared"
    /\ UNCHANGED <<cap, weight, visited, freq>>

Next ==
    \/ \E k \in Keys, w \in Weights, cf \in 1..MaxFreq, aged \in BOOLEAN :
          Insert(k, w, cf, aged)
    \/ \E k \in Keys : Get(k) \/ Remove(k)
    \/ Clear

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
Live == {i \in Idx : i < cap /\ slots[i] # None}

\* Every resident key is found by probing from its home (no hole inside its
\* probe sequence), and only once.
Findable == \A i \in Live : Find(slots, cap, slots[i]) = i
NoDuplicates == \A i, j \in Live : i # j => slots[i] # slots[j]
\* Probing always terminates: the load factor stays <= 50%.
ProbingTerminates == cap > 0 => 2 * len <= cap
NoSlotsBeyondCap == \A i \in Idx : i >= cap => slots[i] = None
\* Accounting.
LenAccurate == len = Cardinality(Live)
BytesAccurate ==
    LET RECURSIVE SumW(_)
        SumW(S) == IF S = {} THEN 0
                   ELSE LET i == CHOOSE x \in S : TRUE IN weight[slots[i]] + SumW(S \ {i})
    IN bytes = SumW(Live)
\* Bounds.
WithinBounds == len <= MaxEntries /\ bytes <= MaxBytes
\* Admission never stores a frequency-0 entry (a one-shot can never win).
ResidentFreqPositive == \A i \in Live : freq[slots[i]] >= 1
HandInRing == cap > 0 => hand < cap

ProbeGrown        == cap < MaxCap
ProbeMultiVictim  == last # "admitted_multi_victim"
ProbeEvicting     == last # "admitted_evicting"
ProbeRejectedCold == last # "rejected_cold_victims"
ProbeUpdated      == last # "updated"
ProbeFull         == len < MaxEntries
=============================================================================
