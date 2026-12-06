---------------------------- MODULE LinkResolution ----------------------------
\* Model of @link resolution in artemis-federation after making it explicit
\* (the as-is model that found the bugs is asis/LinkResolutionAsIs.tla).
\*
\* src/link.rs Links::collect makes two passes over the schema-level
\* directive applications, each abstracted to (name, url kind, as:):
\*   bootstrap  the first application whose url is the link spec names the
\*              link directive after its own `as:` (BootstrapName; default
\*              "link"), whatever that application is called
\*   collect    every application goes through one table,
\*              classify_application (= Classify below):
\*                named like the link directive  -> Link (parsed)
\*                link/federation url, other name -> Misnamed (diagnostic)
\*                anything else                   -> Other (user directive)
\* src/spec.rs FederationSpec::from_links then resolves the Linkage: V1 when
\* no federation link was collected, V2 for exactly one, an error for two.
\* Any diagnostic fails the transform (transform.rs: spec is only used when
\* there are no diagnostics). The link spec's namespace (link__Import) is the
\* link directive's name by construction.
\*
\* Pinned to the code by link::tests::classify_application_agrees_with_the_model
\* and link::tests::bootstrap_and_url_kind_agree_with_the_model.
EXTENDS Naturals

CONSTANTS MaxApps

Names == {"link", "lk"}
Urls == {"linkspec", "fed", "other"}
Aliases == {"none", "lk"}
App == [name : Names, url : Urls, as : Aliases]
Pad == [name |-> "link", url |-> "other", as |-> "none"]

VARIABLES n, apps, phase, pos, linkName, fedCount, misnamed, ns, outcome

vars == <<n, apps, phase, pos, linkName, fedCount, misnamed, ns, outcome>>

BootstrapName(as) == IF as = "none" THEN "link" ELSE as

\* classify_application(is_link_name, url)
Classify(isLinkName, url) ==
    CASE isLinkName                    -> "Link"
      [] url \in {"linkspec", "fed"}   -> "Misnamed"
      [] OTHER                         -> "Other"

TypeOK ==
    /\ n \in 1..MaxApps
    /\ apps \in [1..MaxApps -> App]
    /\ phase \in {"bootstrap", "collect", "resolve", "done"}
    /\ pos \in 1..(MaxApps + 1)
    /\ linkName \in Names
    /\ fedCount \in 0..MaxApps
    /\ misnamed \in 0..MaxApps
    /\ ns \in {"unset", "link", "lk"}
    /\ outcome \in {"pending", "fed1", "fed2", "error"}

Init ==
    /\ n \in 1..MaxApps
    /\ apps \in [1..MaxApps -> App]
    /\ \A i \in 1..MaxApps : i > n => apps[i] = Pad
    /\ phase = "bootstrap" /\ pos = 1
    /\ linkName = "link"                       \* link.rs:337
    /\ fedCount = 0 /\ misnamed = 0 /\ ns = "unset" /\ outcome = "pending"

\* Links::collect, bootstrap pass.
Bootstrap ==
    /\ phase = "bootstrap"
    /\ IF pos > n
         THEN /\ phase' = "collect" /\ pos' = 1 /\ UNCHANGED linkName
         ELSE IF apps[pos].url = "linkspec"
           THEN /\ linkName' = BootstrapName(apps[pos].as)
                /\ phase' = "collect" /\ pos' = 1
           ELSE /\ pos' = pos + 1 /\ UNCHANGED <<phase, linkName>>
    /\ UNCHANGED <<n, apps, fedCount, misnamed, ns, outcome>>

\* Links::collect, collection pass: one classify_application per application.
Collect ==
    /\ phase = "collect"
    /\ IF pos > n
         THEN /\ phase' = "resolve" /\ UNCHANGED <<pos, fedCount, misnamed, ns>>
         ELSE LET a == apps[pos]
                  role == Classify(a.name = linkName, a.url) IN
              /\ pos' = pos + 1
              /\ IF role = "Link"
                   THEN /\ fedCount' = IF a.url = "fed" THEN fedCount + 1 ELSE fedCount
                        /\ ns' = IF a.url = "linkspec" /\ ns = "unset"
                                   THEN BootstrapName(a.as) ELSE ns
                        /\ UNCHANGED misnamed
                   ELSE /\ misnamed' = IF role = "Misnamed" THEN misnamed + 1 ELSE misnamed
                        /\ UNCHANGED <<fedCount, ns>>
              /\ UNCHANGED phase
    /\ UNCHANGED <<n, apps, linkName, outcome>>

\* FederationSpec::from_links, gated by transform on "no diagnostics".
Resolve ==
    /\ phase = "resolve"
    /\ outcome' = CASE misnamed > 0 \/ fedCount > 1 -> "error"
                    [] fedCount = 1 -> "fed2"
                    [] OTHER        -> "fed1"
    /\ phase' = "done"
    /\ UNCHANGED <<n, apps, pos, linkName, fedCount, misnamed, ns>>

Terminated == phase = "done" /\ UNCHANGED vars

Next == Bootstrap \/ Collect \/ Resolve \/ Terminated

Spec == Init /\ [][Next]_vars /\ WF_vars(Bootstrap \/ Collect \/ Resolve)

-----------------------------------------------------------------------------
Accepted == phase = "done" /\ outcome \in {"fed1", "fed2"}

\* Same properties as asis/LinkResolutionAsIs.tla.
\* An application of the link or federation spec is either a link or an
\* error: it is never dropped without a word (L-1).
NoIgnoredSpecLink ==
    Accepted => \A i \in 1..n :
        apps[i].url \in {"linkspec", "fed"} => apps[i].name = linkName

\* The link directive is named after the link spec's own `as:` (default
\* "link"), so `directive @<linkName>(..., for: <ns>__Purpose)` agrees (L-2).
LinkNameMatchesNamespace ==
    (Accepted /\ ns /= "unset") => linkName = ns

Finishes == <>(phase = "done")

ProbeFed2Renamed == ~(phase = "done" /\ outcome = "fed2" /\ linkName = "lk")
ProbeFed2 == ~(phase = "done" /\ outcome = "fed2")
ProbeFed1WithOtherLink == ~(phase = "done" /\ outcome = "fed1" /\ \E i \in 1..n : apps[i].url = "other")
ProbeFed1 == ~(phase = "done" /\ outcome = "fed1")
ProbeMisnamed == ~(phase = "done" /\ misnamed > 0)
ProbeDuplicate == ~(phase = "done" /\ outcome = "error" /\ misnamed = 0)
=============================================================================
