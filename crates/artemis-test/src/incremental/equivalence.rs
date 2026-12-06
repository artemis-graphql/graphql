//! PR #47 rewrote `merge_incremental` as `merge_incremental_refs` (an
//! iterator of borrowed payloads, so `collect_incremental` no longer
//! clones them), with a borrowing `Checker<'a>`, path navigation without
//! intermediate vectors, and the "delivered again" path rebuilt only on
//! failure. This suite compares it with PR #46's ([`reference`], a
//! test-only copy) on the payloads of a real server (and corruptions of
//! them) and on seeded random payload sequences: the same merged response
//! or the same `MergeError` (payload index and reason).

use super::*;
use crate::decode::response_from_json;
use crate::test_support::{Rng, outcome, quietly, settings, shrink};

/// PR #46's `merge_incremental` (`origin/stack/36-test-implicit-states`,
/// `src/incremental.rs`): the same transitions, owned paths and ids.
mod reference {
    use super::super::{
        IdEvent, IdState, MergeError, PayloadEvent, Phase, id_transition, payload_transition,
    };
    use crate::path;
    use artemis_core::incremental::IncrementalResult;
    use artemis_core::{OrderedMap, PathSegment, Value};
    use artemis_server::Response;

    #[allow(clippy::too_many_lines)] // a verbatim copy
    pub(super) fn merge_incremental(payloads: &[Response]) -> Result<Response, MergeError> {
        let err = |payload: usize, reason: String| MergeError { payload, reason };
        let Some(first) = payloads.first() else {
            return Err(err(0, "there are no payloads".to_owned()));
        };
        let mut merged = Response::new(first.data.clone(), first.errors.clone());
        merged.extensions.clone_from(&first.extensions);
        if first.incremental.is_none() {
            if payloads.len() > 1 {
                return Err(err(
                    1,
                    "the first payload is a complete result, yet more payloads follow".to_owned(),
                ));
            }
            return Ok(merged);
        }
        if merged.data.is_none() {
            return Err(err(0, "the initial payload has no `data`".to_owned()));
        }
        let mut checker = Checker::default();
        for (i, payload) in payloads.iter().enumerate() {
            let Some(parts) = payload.incremental.as_deref() else {
                return Err(err(i, "the payload has no incremental parts".to_owned()));
            };
            checker
                .payload(parts.has_next)
                .map_err(|r| err(i, r.to_owned()))?;
            if i == 0 {
                if !parts.incremental.is_empty() || !parts.completed.is_empty() {
                    return Err(err(
                        0,
                        "the initial payload carries `incremental` or `completed` entries"
                            .to_owned(),
                    ));
                }
            } else {
                if payload.data.is_some() {
                    return Err(err(i, "a subsequent payload carries `data`".to_owned()));
                }
                if !payload.errors.is_empty() {
                    return Err(err(
                        i,
                        "a subsequent payload carries top-level `errors`".to_owned(),
                    ));
                }
                for (k, v) in &payload.extensions {
                    merged.extensions.insert(k.clone(), v.clone());
                }
            }
            for p in &parts.pending {
                checker
                    .on(&p.id, IdEvent::Announce, Some(&p.path))
                    .map_err(|e| err(i, e.describe(&p.id, "")))?;
            }
            let data = merged.data.as_mut().expect("checked above");
            for result in &parts.incremental {
                match result {
                    IncrementalResult::Defer {
                        id,
                        data: fields,
                        sub_path,
                        errors,
                    } => {
                        let at = checker
                            .on(id, IdEvent::Result, None)
                            .map_err(|e| err(i, e.describe(id, "a deferred result")))?;
                        let mut full = at.to_vec();
                        full.extend(sub_path.iter().cloned());
                        let target = navigate(data, &full).map_err(|r| err(i, r))?;
                        let Value::Object(target) = target else {
                            return Err(err(
                                i,
                                format!(
                                    "deferred data for id {id:?} targets `{}`, which is {}",
                                    path::render(&full),
                                    path::describe(target)
                                ),
                            ));
                        };
                        let Value::Object(fields) = fields else {
                            return Err(err(
                                i,
                                format!("deferred data for id {id:?} is not an object"),
                            ));
                        };
                        merge_object(target, fields, &mut full).map_err(|again| {
                            err(
                                i,
                                format!(
                                    "deferred data for id {id:?} delivers `{}` again (already in the data)",
                                    path::render(&again)
                                ),
                            )
                        })?;
                        merged.errors.extend(errors.iter().cloned());
                    }
                    IncrementalResult::Stream { id, items, errors } => {
                        let at = checker
                            .on(id, IdEvent::Result, None)
                            .map_err(|e| err(i, e.describe(id, "streamed items")))?
                            .to_vec();
                        let target = navigate(data, &at).map_err(|r| err(i, r))?;
                        let Value::List(list) = target else {
                            return Err(err(
                                i,
                                format!(
                                    "streamed items for id {id:?} target `{}`, which is {}",
                                    path::render(&at),
                                    path::describe(target)
                                ),
                            ));
                        };
                        list.extend(items.iter().cloned());
                        merged.errors.extend(errors.iter().cloned());
                    }
                }
            }
            for c in &parts.completed {
                checker
                    .on(&c.id, IdEvent::Complete, None)
                    .map_err(|e| err(i, e.describe(&c.id, "completed")))?;
                merged.errors.extend(c.errors.iter().cloned());
            }
            for p in &parts.pending {
                if navigate(data, &p.path).is_err() {
                    return Err(err(
                        i,
                        format!(
                            "id {:?} is announced at `{}`, which is not in the data",
                            p.id,
                            path::render(&p.path)
                        ),
                    ));
                }
            }
        }
        let last = payloads.len() - 1;
        checker.end().map_err(|r| err(last, r))?;
        Ok(merged)
    }

    #[derive(Debug, Default)]
    struct Checker {
        phase: Phase,
        ids: OrderedMap<String, (IdState, Vec<PathSegment>)>,
    }

    impl Checker {
        fn payload(&mut self, has_next: bool) -> Result<(), &'static str> {
            self.phase = payload_transition(self.phase, PayloadEvent::Payload { has_next })?;
            Ok(())
        }

        fn on(
            &mut self,
            id: &str,
            event: IdEvent,
            path: Option<&[PathSegment]>,
        ) -> Result<&[PathSegment], super::super::IdError> {
            let state = self.ids.get(id).map_or(IdState::Unknown, |(s, _)| *s);
            let next = id_transition(state, event)?;
            if state == IdState::Unknown {
                self.ids
                    .insert(id.to_owned(), (next, path.unwrap_or_default().to_vec()));
            }
            let entry = self.ids.get_mut(id).expect("inserted above");
            entry.0 = next;
            Ok(&entry.1)
        }

        fn end(&mut self) -> Result<(), String> {
            self.phase =
                payload_transition(self.phase, PayloadEvent::End).map_err(str::to_owned)?;
            let open: Vec<&str> = self
                .ids
                .iter()
                .filter(|(_, (s, _))| *s == IdState::Pending)
                .map(|(id, _)| id.as_str())
                .collect();
            if open.is_empty() {
                Ok(())
            } else {
                Err(format!("ids never completed: {}", open.join(", ")))
            }
        }
    }

    fn merge_object(
        target: &mut OrderedMap<String, Value>,
        fields: &OrderedMap<String, Value>,
        at: &mut Vec<PathSegment>,
    ) -> Result<(), Vec<PathSegment>> {
        for (k, v) in fields {
            at.push(PathSegment::Field(k.clone()));
            match (target.get_mut(k.as_str()), v) {
                (Some(Value::Object(existing)), Value::Object(more)) => {
                    merge_object(existing, more, at)?;
                }
                (Some(_), _) => return Err(at.clone()),
                (None, _) => {
                    target.insert(k.clone(), v.clone());
                }
            }
            at.pop();
        }
        Ok(())
    }

    fn navigate<'v>(root: &'v mut Value, at: &[PathSegment]) -> Result<&'v mut Value, String> {
        let mut current = root;
        for (i, seg) in at.iter().enumerate() {
            current = match (seg, current) {
                (PathSegment::Field(f), Value::Object(map)) => map.get_mut(f.as_str()),
                (PathSegment::Index(n), Value::List(items)) => items.get_mut(*n),
                _ => None,
            }
            .ok_or_else(|| {
                format!(
                    "path `{}` does not exist in the data (stopped after `{}`)",
                    path::render(at),
                    path::render(&at[..i])
                )
            })?;
        }
        Ok(current)
    }
}

fn show(r: Result<Response, MergeError>) -> Result<String, String> {
    r.map(|m| format!("{} {m:?}", m.to_json_string()))
        .map_err(|e| format!("{e} {e:?}"))
}

/// The first difference between the merges on `payloads`.
fn difference(payloads: &[Response]) -> Option<String> {
    let old = show(reference::merge_incremental(payloads));
    let new = show(merge_incremental(payloads));
    if new != old {
        return Some(format!("merge_incremental: {new:?}\n  PR #46: {old:?}"));
    }
    let refs = show(merge_incremental_refs(payloads.iter()));
    if refs != old {
        return Some(format!(
            "merge_incremental_refs: {refs:?}\n  PR #46: {old:?}"
        ));
    }
    // `collect_incremental` / `multipart`: the same verdict and reason.
    let wrapped: Vec<TestResponse> = payloads.iter().cloned().map(TestResponse::new).collect();
    let location = std::panic::Location::caller();
    let via_stream = outcome(|| {
        crate::stream::incremental_or_panic(wrapped, location)
            .merged()
            .response()
            .to_json_string()
    });
    match (&via_stream, reference::merge_incremental(payloads)) {
        (Ok(json), Ok(m)) if *json == m.to_json_string() => None,
        (Err(message), Err(e)) if message.contains(&format!(": {e}\n")) => None,
        _ => Some(format!(
            "incremental_or_panic: {via_stream:?}\n  PR #46: {old:?}"
        )),
    }
}

fn payloads(json: &[String]) -> Vec<Response> {
    json.iter()
        .map(|j| response_from_json(j).unwrap_or_else(|e| panic!("{e}: {j}")))
        .collect()
}

#[track_caller]
fn assert_same(json: &[String]) {
    let ps = payloads(json);
    if let Some(d) = difference(&ps) {
        let small = shrink(json, |j| difference(&payloads(j)).is_some());
        panic!("{d}\n  payloads: {json:#?}\n  shrunk: {small:#?}");
    }
}

/// Paths of every object and list in `v` (as JSON arrays), and their kind.
fn containers(v: &Value, at: &mut Vec<String>, out: &mut Vec<(String, bool)>) {
    match v {
        Value::Object(map) => {
            out.push((format!("[{}]", at.join(",")), true));
            for (k, child) in map {
                at.push(Value::from(k.as_str()).to_json_string());
                containers(child, at, out);
                at.pop();
            }
        }
        Value::List(items) => {
            out.push((format!("[{}]", at.join(",")), false));
            for (i, child) in items.iter().enumerate() {
                at.push(i.to_string());
                containers(child, at, out);
                at.pop();
            }
        }
        _ => {}
    }
}

fn gen_data(rng: &mut Rng, depth: usize) -> String {
    let keys = ["a", "b", "c", "x"];
    let members: Vec<String> = (0..=rng.below(3))
        .map(|_| {
            let v = match rng.below(5) {
                0 if depth > 0 => gen_data(rng, depth - 1),
                1 if depth > 0 => format!(
                    "[{}]",
                    (0..rng.below(3))
                        .map(|_| gen_data(rng, depth - 1))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                2 => "[1,2]".to_owned(),
                3 => "null".to_owned(),
                _ => rng.below(9).to_string(),
            };
            format!("\"{}\":{v}", rng.pick(&keys))
        })
        .collect();
    format!("{{{}}}", members.join(","))
}

/// A random payload sequence a server could send: ids announced at paths
/// that exist (objects for deferred data, lists for streams), results with
/// new keys or items, every id completed, `hasNext` false at the end.
fn gen_valid(rng: &mut Rng) -> Vec<String> {
    let data = gen_data(rng, 3);
    let mut paths = Vec::new();
    containers(
        &Value::from_json(&data).expect("generated JSON"),
        &mut Vec::new(),
        &mut paths,
    );
    // (id, path, is an object, completed)
    let mut ids: Vec<(String, String, bool, bool)> = Vec::new();
    let announce = |rng: &mut Rng, ids: &mut Vec<(String, String, bool, bool)>| {
        let mut out = Vec::new();
        for _ in 0..rng.below(3) {
            let (path, object) = rng.pick(&paths).clone();
            let id = ids.len().to_string();
            let label = if rng.chance(20) {
                r#","label":"L""#
            } else {
                ""
            };
            out.push(format!(r#"{{"id":"{id}","path":{path}{label}}}"#));
            ids.push((id, path, object, false));
        }
        out
    };
    let first = announce(rng, &mut ids);
    let errors = if rng.chance(15) {
        r#","errors":[{"message":"e0","path":["a"]}]"#
    } else {
        ""
    };
    let mut out = vec![format!(
        r#"{{"data":{data},"pending":[{}],"hasNext":true{errors}}}"#,
        first.join(",")
    )];
    let rounds = 1 + rng.below(4);
    for n in 1..=rounds {
        let last = n == rounds;
        let mut members = Vec::new();
        let pending = if last {
            Vec::new()
        } else {
            announce(rng, &mut ids)
        };
        let mut incremental = Vec::new();
        let mut completed = Vec::new();
        for (id, _, object, done) in &mut ids {
            if *done
                || pending
                    .iter()
                    .any(|p| p.contains(&format!(r#""id":"{id}""#)))
            {
                continue;
            }
            if rng.chance(70) {
                let errors = if rng.chance(15) {
                    format!(r#","errors":[{{"message":"r{n}"}}]"#)
                } else {
                    String::new()
                };
                incremental.push(if *object {
                    format!(r#"{{"id":"{id}","data":{{"d{n}_{id}":{{"v":{n}}}}}{errors}}}"#)
                } else {
                    format!(r#"{{"id":"{id}","items":[{n},{{"i":{n}}}]{errors}}}"#)
                });
            }
            if last || rng.chance(50) {
                *done = true;
                completed.push(if rng.chance(10) {
                    format!(r#"{{"id":"{id}","errors":[{{"message":"c{n}"}}]}}"#)
                } else {
                    format!(r#"{{"id":"{id}"}}"#)
                });
            }
        }
        if !pending.is_empty() {
            members.push(format!(r#""pending":[{}]"#, pending.join(",")));
        }
        if !incremental.is_empty() {
            members.push(format!(r#""incremental":[{}]"#, incremental.join(",")));
        }
        if !completed.is_empty() {
            members.push(format!(r#""completed":[{}]"#, completed.join(",")));
        }
        if rng.chance(10) {
            members.push(format!(r#""extensions":{{"n":{n}}}"#));
        }
        members.push(format!(r#""hasNext":{}"#, !last));
        out.push(format!("{{{}}}", members.join(",")));
    }
    out
}

/// `gen_valid`, then (often) one thing a wrong server would do.
fn gen_payloads(rng: &mut Rng) -> Vec<String> {
    let mut out = gen_valid(rng);
    if rng.chance(55) {
        let i = rng.below(out.len());
        let original = out[i].clone();
        let p = original.clone();
        out[i] = match rng.below(12) {
            0 => p.replace(r#""id":"0""#, r#""id":"1""#),
            1 => p.replace(r#""id":"1""#, r#""id":"0""#),
            2 => p.replacen("\"d", "\"a", 1),
            3 => p.replace(r#""hasNext":false"#, r#""hasNext":true"#),
            4 => p.replace(r#""hasNext":true"#, r#""hasNext":false"#),
            5 => p.replacen("\"path\":[", "\"path\":[\"nope\",", 1),
            6 => p.replacen("\"items\":", "\"data\":", 1),
            7 => p
                .replacen("\"items\":[", "\"items\":{\"x\":[", 1)
                .replacen("]}", "]}}", 1),
            8 => p.replacen('{', r#"{"errors":[{"message":"late"}],"#, 1),
            9 => p.replacen('{', r#"{"data":{},"#, 1),
            10 => {
                out.remove(i);
                return out;
            }
            _ => {
                out.insert(i, p.clone());
                p
            }
        };
        // A corruption that broke the JSON (or the response shape) is not
        // the point here: keep the payload as it was.
        if response_from_json(&out[i]).is_err() {
            out[i] = original;
        }
    }
    out
}

#[test]
fn random_payload_sequences_merge_as_pr46_merged_them() {
    let (seed, cases) = settings();
    let mut accepted = 0u64;
    quietly(|| {
        for case in 0..cases * 3 {
            let mut rng = Rng::for_case(seed, "merge", case);
            let json = gen_payloads(&mut rng);
            let ps = payloads(&json);
            accepted += u64::from(merge_incremental(&ps).is_ok());
            if let Some(d) = difference(&ps) {
                let small = shrink(&json, |j| difference(&payloads(j)).is_some());
                panic!(
                    "seed {seed:#x} case {case}: {d}\n  payloads: {json:#?}\n  shrunk: {small:#?}"
                );
            }
        }
    });
    // Both verdicts are well represented.
    assert!(
        accepted > cases / 2 && accepted < cases * 3 - cases / 2,
        "{accepted} of {} accepted",
        cases * 3
    );
}

/// The rules PR #46 added (M-1…M-5) and the messages of every check, each
/// broken on its own.
#[test]
fn every_rule_broken_alone_is_reported_as_pr46_did() {
    let s = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let cases = [
        s(&[]),
        s(&[r#"{"data":{"a":1}}"#]),
        s(&[r#"{"data":{"a":1}}"#, r#"{"hasNext":false}"#]),
        s(&[r#"{"pending":[],"hasNext":false}"#]),
        s(&[r#"{"data":{},"pending":[{"id":"0","path":[]}],"hasNext":false}"#]),
        // M-1: announced again after completing.
        s(&[
            r#"{"data":{},"pending":[{"id":"0","path":[]}],"hasNext":true}"#,
            r#"{"incremental":[{"id":"0","data":{"b":1}}],"completed":[{"id":"0"}],"hasNext":true}"#,
            r#"{"pending":[{"id":"0","path":[]}],"hasNext":true}"#,
        ]),
        // M-2: results in the initial payload.
        s(&[r#"{"data":{},"incremental":[{"id":"0","items":[1]}],"hasNext":true}"#]),
        // M-3: a field delivered twice, nested.
        s(&[
            r#"{"data":{"a":{"b":{"c":1}}},"pending":[{"id":"0","path":["a"]}],"hasNext":true}"#,
            r#"{"incremental":[{"id":"0","data":{"b":{"c":2}}}],"completed":[{"id":"0"}],"hasNext":false}"#,
        ]),
        s(&[
            r#"{"data":{"a":{"b":{"c":1}}},"pending":[{"id":"0","path":[]}],"hasNext":true}"#,
            r#"{"incremental":[{"id":"0","data":{"c":2},"subPath":["a","b"]}],"completed":[{"id":"0"}],"hasNext":false}"#,
        ]),
        // M-4: later top-level errors.
        s(&[
            r#"{"data":{},"pending":[{"id":"0","path":[]}],"hasNext":true}"#,
            r#"{"errors":[{"message":"m"}],"completed":[{"id":"0"}],"hasNext":false}"#,
        ]),
        // M-5: a pending path not in the data.
        s(&[r#"{"data":{},"pending":[{"id":"0","path":["nope",3]}],"hasNext":true}"#]),
        // Targets of the wrong kind, a sub-path that does not exist.
        s(&[
            r#"{"data":{"a":[1]},"pending":[{"id":"0","path":["a"]}],"hasNext":true}"#,
            r#"{"incremental":[{"id":"0","data":{"b":1}}],"completed":[{"id":"0"}],"hasNext":false}"#,
        ]),
        s(&[
            r#"{"data":{"a":{}},"pending":[{"id":"0","path":["a"]}],"hasNext":true}"#,
            r#"{"incremental":[{"id":"0","items":[1]}],"completed":[{"id":"0"}],"hasNext":false}"#,
        ]),
        s(&[
            r#"{"data":{"a":{}},"pending":[{"id":"0","path":["a"]}],"hasNext":true}"#,
            r#"{"incremental":[{"id":"0","data":{"b":1},"subPath":["x",0]}],"completed":[{"id":"0"}],"hasNext":false}"#,
        ]),
        s(&[
            r#"{"data":{"a":{}},"pending":[{"id":"0","path":["a"]}],"hasNext":true}"#,
            r#"{"incremental":[{"id":"0","data":[1]}],"completed":[{"id":"0"}],"hasNext":false}"#,
        ]),
        // Unknown ids, completed twice, never completed, hasNext order.
        s(&[
            r#"{"data":{},"pending":[],"hasNext":true}"#,
            r#"{"incremental":[{"id":"9","items":[1]}],"hasNext":false}"#,
        ]),
        s(&[
            r#"{"data":{},"pending":[{"id":"0","path":[]}],"hasNext":true}"#,
            r#"{"completed":[{"id":"0"},{"id":"0"}],"hasNext":false}"#,
        ]),
        s(&[
            r#"{"data":{},"pending":[{"id":"0","path":[]},{"id":"1","path":[]}],"hasNext":true}"#,
            r#"{"completed":[{"id":"1"}],"hasNext":false}"#,
        ]),
        s(&[
            r#"{"data":{},"pending":[],"hasNext":false}"#,
            r#"{"hasNext":false}"#,
        ]),
        s(&[r#"{"data":{},"pending":[],"hasNext":true}"#]),
        s(&[
            r#"{"data":{},"pending":[],"hasNext":true}"#,
            r#"{"data":{"a":1}}"#,
        ]),
    ];
    quietly(|| {
        for json in &cases {
            assert_same(json);
        }
    });
}

/// The payloads of a real server for `Publisher.tla`'s shapes, whole and
/// corrupted (a payload dropped, repeated, or two swapped).
#[test]
fn real_server_payloads_and_corruptions_merge_as_pr46_merged_them() {
    let server = artemis_server::Server::builder()
        .sdl(
            r"
            type Query { a: A items: [Int!]! list: [A!]! }
            type A { b: Int c: B }
            type B { d: Int e: Int }
            ",
        )
        .incremental_delivery(true)
        .query("a", |_| {
            Ok(Value::object([
                ("b", Value::from(1)),
                (
                    "c",
                    Value::object([("d", Value::from(2)), ("e", Value::from(3))]),
                ),
            ]))
        })
        .query("items", |_| {
            Ok(Value::List((1..=4).map(Value::from).collect()))
        })
        .query("list", |_| {
            Ok(Value::List(
                (0..3)
                    .map(|i| Value::object([("b", Value::from(i)), ("c", Value::Null)]))
                    .collect(),
            ))
        })
        .build()
        .expect("valid server");
    let queries = [
        "{ a { b ... @defer { c { d } } } }",
        "{ a { ... @defer { b c { ... @defer { e } } } } }",
        "{ a { b } ... @defer { a { c { d } } } }",
        "{ items @stream(initialCount: 1) }",
        "{ ... @defer { items @stream(initialCount: 0) } }",
        "{ list @stream(initialCount: 1) { b ... @defer { c { d } } } }",
        "{ a { ... @defer(label: \"x\") { b } ... @defer(label: \"y\") { b c { d } } } }",
    ];
    let mut sequences = Vec::new();
    for q in queries {
        let stream = crate::block_on(server.execute_incremental(artemis_server::Request::new(q)))
            .unwrap_or_else(|r| panic!("{q}: {}", r.to_json_string()));
        let ps: Vec<Response> = crate::block_on(crate::TestStream::new(stream).collect())
            .into_iter()
            .map(|r| r.response().clone())
            .collect();
        assert!(ps.len() > 1, "{q}");
        assert!(reference::merge_incremental(&ps).is_ok(), "{q}");
        sequences.push(ps);
    }
    quietly(|| {
        for ps in &sequences {
            assert_eq!(difference(ps), None);
            for i in 0..ps.len() {
                let mut dropped = ps.clone();
                dropped.remove(i);
                assert_eq!(difference(&dropped), None);
                let mut repeated = ps.clone();
                repeated.insert(i, ps[i].clone());
                assert_eq!(difference(&repeated), None);
                for j in i + 1..ps.len() {
                    let mut swapped = ps.clone();
                    swapped.swap(i, j);
                    assert_eq!(difference(&swapped), None);
                }
            }
        }
    });
}
