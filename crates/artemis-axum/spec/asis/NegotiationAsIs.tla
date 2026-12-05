----------------------------- MODULE NegotiationAsIs -----------------------------
\* Decision table for the response media type: `negotiate` in
\* src/lifecycle.rs (also behind ResponseFormat::negotiate). One scan of
\* every `Accept` header computes, per media type, the match of the most
\* specific range (RFC 9110 §12.5.1: "the most specific reference has
\* precedence"), as <<q, specificity>> with specificity 3 = exact,
\* 2 = `type/*`, 1 = `*/*`, 0 = no range matches; `decide` then picks one of
\*   "page"  the GraphiQL page (feature `graphiql`)
\*   "gql"   application/graphql-response+json
\*   "json"  application/json
\*   "none"  406 Not Acceptable
\* The as-is table (graphiql::wants_page + ResponseFormat::negotiate) is
\* asis/NegotiationAsIs.tla.
\*
\* An Accept header is abstracted to which of six ranges it lists and with
\* which q (-1 = not listed; 0, 1, 2 = qualities in increasing order):
\*   gqlR    application/graphql-response+json
\*   jsonR   application/json
\*   appR    application/*
\*   anyR    */*
\*   htmlR   text/html
\*   other   any range matching none of the types (e.g. application/xml)
\* A range whose charset is not UTF-8 counts as q = 0 (format.rs MediaRange).
\* `candidate` is whether the page may be served at all: the page is on, the
\* method is GET or HEAD, and the decoded query string has no `query`.
\* Pinned row by row by lifecycle::tests::negotiation_agrees_with_the_model,
\* which builds a real header for each of the 2 x 4^5 x 2 rows.
EXTENDS Integers

QR == -1..2

VARIABLES gqlR, jsonR, appR, anyR, htmlR, other, candidate, choice

vars == <<gqlR, jsonR, appR, anyR, htmlR, other, candidate, choice>>

\* The match for a type with an exact range `exact` under `top/*` = `top`.
Match(exact, top) ==
    IF exact >= 0 THEN <<exact, 3>>
    ELSE IF top >= 0 THEN <<top, 2>>
    ELSE IF anyR >= 0 THEN <<anyR, 1>>
    ELSE <<0, 0>>

Gql == Match(gqlR, appR)
Json == Match(jsonR, appR)
SeenAny == gqlR >= 0 \/ jsonR >= 0 \/ appR >= 0 \/ anyR >= 0 \/ htmlR >= 0 \/ other

Greater(a, b) == a[1] > b[1] \/ (a[1] = b[1] /\ a[2] > b[2])

\* lifecycle.rs decide_format: no Accept -> json (the draft lets the server
\* choose, §4.2 Note); neither acceptable -> none; the higher <<q, specificity>>
\* wins; on a tie, two exact ranges prefer graphql-response+json and two
\* wildcards application/json (what legacy clients sending */* expect).
Format ==
    IF ~SeenAny THEN "json"
    ELSE IF Gql[1] = 0 /\ Json[1] = 0 THEN "none"
    ELSE IF Greater(Gql, Json) THEN "gql"
    ELSE IF Greater(Json, Gql) THEN "json"
    ELSE IF Gql[2] = 3 THEN "gql" ELSE "json"

\* lifecycle.rs decide: the page needs an explicit text/html with q > 0 at
\* least as high as both GraphQL types (a tie goes to the page, as browsers
\* list text/html first).
Page == candidate /\ htmlR > 0   \* graphiql.rs:73 wants_page: any text/html with q > 0

Decide == IF Page THEN "page" ELSE Format

Init ==
    /\ gqlR \in QR /\ jsonR \in QR /\ appR \in QR /\ anyR \in QR /\ htmlR \in QR
    /\ other \in BOOLEAN /\ candidate \in BOOLEAN
    /\ choice = Decide

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Same properties as asis/NegotiationAsIs.tla.
QOf(c) == IF c = "gql" THEN Gql[1] ELSE IF c = "json" THEN Json[1] ELSE htmlR
MaxQ == IF Gql[1] > Json[1] THEN Gql[1] ELSE Json[1]

TypeOK == choice \in {"page", "gql", "json", "none"}
\* §5.1 "attempt to encode the response in the highest priority media type
\* listed that is supported by the server".
ChoiceIsAcceptable == (SeenAny /\ choice \in {"gql", "json", "page"}) => QOf(choice) > 0
ChoiceIsHighest == (SeenAny /\ choice \in {"gql", "json", "page"}) => QOf(choice) >= MaxQ
PageRespectsAccept == choice = "page" => (htmlR > 0 /\ htmlR >= MaxQ)
PageOnlyForCandidates == choice = "page" => candidate
\* §5.1: 406 only when nothing supported is acceptable.
NoneIffNothingAcceptable ==
    (choice = "none") <=> (SeenAny /\ MaxQ = 0 /\ ~Page)
NoAcceptIsJson == ~SeenAny => choice = "json"
\* RFC 9110 §12.5.1: an exact range overrides a wildcard for that type, so
\* `*/*, application/json;q=0` does not accept application/json.
SpecificRangeDecides == (jsonR = 0 /\ SeenAny) => choice /= "json"

ProbePage == choice /= "page"
ProbeGql == choice /= "gql"
ProbeJson == ~(SeenAny /\ choice = "json")
ProbeNone == choice /= "none"
ProbeWildcardTie == ~(choice = "json" /\ Gql = Json /\ Gql[2] = 1)
ProbeHtmlLoses == ~(candidate /\ htmlR > 0 /\ choice \in {"gql", "json"})
=============================================================================
