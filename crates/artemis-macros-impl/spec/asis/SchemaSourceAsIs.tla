-------------------------- MODULE SchemaSourceAsIs --------------------------
\* Where a macro gets its schema, and how long it believes it, as it was
\* before this pass (PR #24), kept as evidence: `SchemaSource::from_args` /
\* `load`, `crate_schema` (the per-process cache of the Cargo.toml config)
\* and `load_cached` (the per-process cache of parsed SDL, stamped with each
\* file's mtime and size) in src/sdl.rs, plus `Schema::tracking` (the
\* `include_str!` of every schema file, which is all Cargo learns about the
\* macro's inputs).
\*
\* One crate, one macro, whose schema comes from `schema = "a.graphql"`
\* (src = "explicit") or from `[package.metadata.artemis] schema` (src =
\* "crate"), with or without CARGO_MANIFEST_DIR (mdir). The environment
\* edits Cargo.toml's metadata (absent / "a" / "b") and the SDL files, and
\* runs two kinds of expansion:
\*   Cargo  `cargo build`: a fresh rustc process (empty caches), run only
\*          when Cargo thinks the crate is dirty: never built, last build
\*          failed, or a file in its dep-info (the tracked files) changed.
\*          A `[package.metadata]` edit does not dirty a crate (checked
\*          with cargo 1.100: the crate stays `Fresh`).
\*   Ide    a long-lived proc-macro server (rust-analyzer) re-expanding
\*          the macro with its caches kept.
\* Every edit is assumed to change the file's (mtime, size) stamp: the same
\* assumption Cargo's own mtime fingerprints make.
EXTENDS Integers, FiniteSets

Files == {"a", "b"}
Cfgs == {"absent", "a", "b"}
MaxEdits == 3

VARIABLES src, mdir, cfg, sdl, edits,
          cfgCache,     \* the process's cached config: "none" or a Cfgs value
          sdlCache,     \* the process's cached SDL version per file (-1: none)
          cargo,        \* the last Cargo build: result + what Cargo tracks
          ide,          \* the last IDE expansion's result
          last          \* the last step: "init", "edit", "cargo", "ide"

vars == <<src, mdir, cfg, sdl, edits, cfgCache, sdlCache, cargo, ide, last>>

\* A result: kind "unchecked" (no SDL checks), "checked" (against file
\* `path` at version `ver`) or "error" (a compile error).
Unchecked == [kind |-> "unchecked", path |-> "none", ver |-> -1]
Checked(f, v) == [kind |-> "checked", path |-> f, ver |-> v]
Error == [kind |-> "error", path |-> "none", ver |-> -1]

\* What the macro should check against now (the fixed semantics).
Want ==
    IF src = "explicit" THEN (IF mdir THEN Checked("a", sdl["a"]) ELSE Error)
    ELSE IF ~mdir \/ cfg = "absent" THEN Unchecked
    ELSE Checked(cfg, sdl[cfg])

\* SchemaSource::load with the given caches. Returns the result, the new
\* caches and the tracked files (`Schema::tracking`; Cargo.toml never).
Expand(cc, sc) ==
    IF ~mdir THEN                                   \* no CARGO_MANIFEST_DIR => Ok(None)
        [res |-> Unchecked, cc |-> cc, sc |-> sc, tracked |-> {}]
    ELSE LET conf == IF src = "explicit" THEN "a"
                     ELSE IF cc /= "none" THEN cc   \* crate_schema: cached forever
                     ELSE cfg
             cc2 == IF src = "crate" /\ cc = "none" THEN cfg ELSE cc
         IN IF conf = "absent" THEN
                [res |-> Unchecked, cc |-> cc2, sc |-> sc, tracked |-> {}]
            ELSE \* load_cached: hit while the stamp is unchanged
                 [res |-> Checked(conf, sdl[conf]), cc |-> cc2,
                  sc |-> [sc EXCEPT ![conf] = sdl[conf]], tracked |-> {conf}]

NoCache == [f \in Files |-> -1]

Init ==
    /\ src \in {"explicit", "crate"} /\ mdir \in BOOLEAN
    /\ cfg \in Cfgs /\ sdl = [f \in Files |-> 0] /\ edits = 0
    /\ cfgCache = "none" /\ sdlCache = NoCache
    /\ cargo = [built |-> FALSE, res |-> Unchecked, tracked |-> {}, seen |-> sdl]
    /\ ide = Unchecked
    /\ last = "init"

EditCfg(c) ==
    /\ edits < MaxEdits /\ c /= cfg
    /\ cfg' = c /\ edits' = edits + 1 /\ last' = "edit"
    /\ UNCHANGED <<src, mdir, sdl, cfgCache, sdlCache, cargo, ide>>

EditSdl(f) ==
    /\ edits < MaxEdits
    /\ sdl' = [sdl EXCEPT ![f] = @ + 1] /\ edits' = edits + 1 /\ last' = "edit"
    /\ UNCHANGED <<src, mdir, cfg, cfgCache, sdlCache, cargo, ide>>

Dirty ==
    \/ ~cargo.built
    \/ cargo.res.kind = "error"
    \/ \E f \in cargo.tracked : sdl[f] /= cargo.seen[f]

CargoBuild ==
    /\ last' = "cargo"
    /\ IF Dirty
       THEN LET e == Expand("none", NoCache) IN    \* a fresh rustc process
            cargo' = [built |-> TRUE, res |-> e.res, tracked |-> e.tracked, seen |-> sdl]
       ELSE UNCHANGED cargo                         \* `Fresh`: macros do not run
    /\ UNCHANGED <<src, mdir, cfg, sdl, edits, cfgCache, sdlCache, ide>>

IdeExpand ==
    /\ LET e == Expand(cfgCache, sdlCache) IN
       /\ ide' = e.res /\ cfgCache' = e.cc /\ sdlCache' = e.sc
    /\ last' = "ide"
    /\ UNCHANGED <<src, mdir, cfg, sdl, edits, cargo>>

Next == (\E c \in Cfgs : EditCfg(c)) \/ (\E f \in Files : EditSdl(f)) \/ CargoBuild \/ IdeExpand
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* An explicit `schema = ...` is never silently skipped.
ExplicitNeverIgnored ==
    /\ (last = "cargo" /\ src = "explicit") => cargo.res.kind /= "unchecked"
    /\ (last = "ide" /\ src = "explicit") => ide.kind /= "unchecked"
\* Right after a `cargo build` the crate was checked against what is on
\* disk now (else Cargo reports the crate fresh with stale checks).
CargoUpToDate == last = "cargo" => cargo.res = Want
\* Right after an IDE expansion the result reflects the disk.
IdeUpToDate == last = "ide" => ide = Want

ProbeCargoChecked == ~(last = "cargo" /\ cargo.res.kind = "checked" /\ cargo.res.ver > 0)
ProbeCargoUnchecked == ~(last = "cargo" /\ cargo.res.kind = "unchecked")
ProbeIdeCheckedB == ~(last = "ide" /\ ide.kind = "checked" /\ ide.path = "b")
ProbeIdeAfterSdlEdit == ~(last = "ide" /\ ide.kind = "checked" /\ ide.ver > 0)
=============================================================================
