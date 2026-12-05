-------------------------- MODULE LinkResolutionAsIs --------------------------
\* As-is model of @link resolution in artemis-federation, before it was made
\* explicit (the fixed model is ../LinkResolution.tla).
\*
\* The state lived in three places that were written by separate passes over
\* the schema-level directive applications:
\*   Links.directive_name   link.rs:337-350  first application whose `url:` is
\*                          the link spec names the link directive (whatever
\*                          that application's own name and `as:` are)
\*   Links.links            link.rs:352-361  every application named
\*                          directive_name; anything else is skipped silently
\*   FederationSpec.version/link (two Options) + link_namespace
\*                          spec.rs:209-243  no federation link among the
\*                          collected ones => federation v1; two => error;
\*                          link_namespace = first collected link-spec link's
\*                          `as:` (or "link")
\*
\* An application is abstracted to its directive name, the identity of its
\* `url:` argument, and its `as:` argument. Names and aliases range over
\* {"link", "lk"}, which is enough to tell "the default name" from "renamed".
EXTENDS Naturals

CONSTANTS MaxApps

Names == {"link", "lk"}
Urls == {"linkspec", "fed", "other"}
Aliases == {"none", "lk"}
App == [name : Names, url : Urls, as : Aliases]
Pad == [name |-> "link", url |-> "other", as |-> "none"]

VARIABLES n, apps, phase, pos, linkName, fedCount, ns, outcome

vars == <<n, apps, phase, pos, linkName, fedCount, ns, outcome>>

TypeOK ==
    /\ n \in 1..MaxApps
    /\ apps \in [1..MaxApps -> App]
    /\ phase \in {"bootstrap", "collect", "resolve", "done"}
    /\ pos \in 1..(MaxApps + 1)
    /\ linkName \in Names
    /\ fedCount \in 0..MaxApps
    /\ ns \in {"unset", "link", "lk"}
    /\ outcome \in {"pending", "fed1", "fed2", "error"}

Init ==
    /\ n \in 1..MaxApps
    /\ apps \in [1..MaxApps -> App]
    /\ \A i \in 1..MaxApps : i > n => apps[i] = Pad
    /\ phase = "bootstrap" /\ pos = 1
    /\ linkName = "link"                       \* link.rs:337
    /\ fedCount = 0 /\ ns = "unset" /\ outcome = "pending"

\* link.rs:338-350: the first application with a link-spec url names the
\* link directive, no matter what it is called or what its `as:` says.
Bootstrap ==
    /\ phase = "bootstrap"
    /\ IF pos > n
         THEN /\ phase' = "collect" /\ pos' = 1 /\ UNCHANGED linkName
         ELSE IF apps[pos].url = "linkspec"
           THEN /\ linkName' = apps[pos].name
                /\ phase' = "collect" /\ pos' = 1
           ELSE /\ pos' = pos + 1 /\ UNCHANGED <<phase, linkName>>
    /\ UNCHANGED <<n, apps, fedCount, ns, outcome>>

\* link.rs:353-361: only applications named linkName are links; the rest are
\* skipped without a diagnostic. spec.rs:209 counts federation links and
\* spec.rs:217-222 takes the namespace of the first link-spec link.
Collect ==
    /\ phase = "collect"
    /\ IF pos > n
         THEN /\ phase' = "resolve" /\ UNCHANGED <<pos, fedCount, ns>>
         ELSE LET a == apps[pos] IN
              /\ pos' = pos + 1
              /\ IF a.name = linkName
                   THEN /\ fedCount' = IF a.url = "fed" THEN fedCount + 1 ELSE fedCount
                        /\ ns' = IF a.url = "linkspec" /\ ns = "unset"
                                   THEN (IF a.as = "none" THEN "link" ELSE a.as)
                                   ELSE ns
                   ELSE UNCHANGED <<fedCount, ns>>
              /\ UNCHANGED phase
    /\ UNCHANGED <<n, apps, linkName, outcome>>

\* spec.rs:209-243
Resolve ==
    /\ phase = "resolve"
    /\ outcome' = CASE fedCount > 1 -> "error"
                    [] fedCount = 1 -> "fed2"
                    [] OTHER        -> "fed1"
    /\ phase' = "done"
    /\ UNCHANGED <<n, apps, pos, linkName, fedCount, ns>>

Terminated == phase = "done" /\ UNCHANGED vars

Next == Bootstrap \/ Collect \/ Resolve \/ Terminated

Spec == Init /\ [][Next]_vars /\ WF_vars(Bootstrap \/ Collect \/ Resolve)

-----------------------------------------------------------------------------
Accepted == phase = "done" /\ outcome \in {"fed1", "fed2"}

\* An application of the link or federation spec is either a link or an
\* error: it is never dropped without a word (B1).
NoIgnoredSpecLink ==
    Accepted => \A i \in 1..n :
        apps[i].url \in {"linkspec", "fed"} => apps[i].name = linkName

\* The link directive is named after the link spec's own `as:` (default
\* "link"), so `directive @<linkName>(..., for: <ns>__Purpose)` agrees (B2).
LinkNameMatchesNamespace ==
    (Accepted /\ ns /= "unset") => linkName = ns

Finishes == <>(phase = "done")

ProbeFed2Renamed == ~(phase = "done" /\ outcome = "fed2" /\ linkName = "lk")
ProbeFed2 == ~(phase = "done" /\ outcome = "fed2")
ProbeFed1WithOtherLink == ~(phase = "done" /\ outcome = "fed1" /\ \E i \in 1..n : apps[i].url = "other")
ProbeFed1 == ~(phase = "done" /\ outcome = "fed1")
ProbeDuplicate == ~(phase = "done" /\ outcome = "error")
=============================================================================
