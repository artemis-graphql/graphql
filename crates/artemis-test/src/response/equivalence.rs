//! PR #47 made three response helpers allocation-free on the passing
//! path: `path::lookup` walks the dotted path without collecting its
//! segments, `assert_json` compares the response with the expected value
//! in place (`response_eq_value`) instead of building `to_value()`, and
//! `assert_error` / `assert_errors` test `ExpectedError::matches` instead
//! of `mismatches().is_empty()`. This suite compares each with PR #46's
//! ([`reference`], a test-only copy, or the general implementation still
//! in the tree): the same value or the same `PathError`, the same verdict
//! and panic text, on hand-written and seeded random cases.

use artemis_core::{ErrorLocation, OrderedMap};

use super::*;
use crate::test_support::{Rng, gen_value, outcome, quietly, settings};

/// PR #46's `path::lookup` (`origin/stack/36-test-implicit-states`,
/// `src/path.rs`).
mod reference {
    use artemis_core::{PathSegment, Value};

    use crate::path::{PathError, describe, render, segments};

    pub(super) fn lookup<'v>(root: &'v Value, path: &str) -> Result<&'v Value, PathError> {
        let segs = segments(path);
        let mut current = root;
        for (i, seg) in segs.iter().enumerate() {
            let next = match (seg, current) {
                (PathSegment::Field(name), Value::Object(map)) => {
                    map.get(name.as_str()).ok_or_else(|| {
                        let keys: Vec<&str> = map.keys().map(String::as_str).collect();
                        format!(
                            "the object has no field `{name}` (fields: {})",
                            keys.join(", ")
                        )
                    })
                }
                (PathSegment::Index(n), Value::List(items)) => items.get(*n).ok_or_else(|| {
                    format!(
                        "index {n} is out of bounds (the list has {} items)",
                        items.len()
                    )
                }),
                (seg, other) => Err(format!(
                    "`{}` cannot be applied to {}",
                    render(std::slice::from_ref(seg)),
                    describe(other)
                )),
            };
            match next {
                Ok(v) => current = v,
                Err(reason) => {
                    return Err(PathError {
                        path: path.to_owned(),
                        resolved: render(&segs[..i]),
                        reason,
                    });
                }
            }
        }
        Ok(current)
    }
}

// ---------------------------------------------------------------------------
// Path lookup.

fn lookup_difference(root: &Value, path: &str) -> Option<String> {
    let new = path::lookup(root, path).map(std::ptr::from_ref::<Value>);
    let old = reference::lookup(root, path).map(std::ptr::from_ref::<Value>);
    (new != old).then(|| {
        format!(
            "{path:?} in {}: {:?}\n  PR #46: {:?}",
            root.to_json_string(),
            path::lookup(root, path),
            reference::lookup(root, path)
        )
    })
}

#[test]
fn paths_resolve_as_pr46_resolved_them() {
    let root = Value::from_json(
        r#"{"a":[{"b":1},null,[2,{"c":"x"}]],"n":null,"s":"str","i":3,"f":1.5,"t":true,
           "":{"":1},"0":{"x":1},"007":2,"-1":3,"e":{},"l":[],"long":"
           aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#
            .replace('\n', "")
            .as_str(),
    )
    .unwrap();
    let paths = [
        "",
        ".",
        "..",
        "a",
        "a.",
        ".a",
        "a..0",
        "a.0",
        "a.0.b",
        "a.0.c",
        "a.1",
        "a.1.b",
        "a.1.0",
        "a.2.1.c",
        "a.2.1.c.0",
        "a.3",
        "a.99999999999999999999999",
        "a.18446744073709551615",
        "a.-1",
        "a.+1",
        "a.01",
        "a.007",
        "a. 0",
        "a.0x1",
        "a.1e1",
        "n",
        "n.x",
        "n.0",
        "s.0",
        "s.x",
        "i.0",
        "f.x",
        "t.x",
        "0",
        "0.x",
        "007",
        "-1",
        "e.x",
        "e.0",
        "l.0",
        "l.x",
        "long.x",
        "missing",
        "missing.deeper",
        "é",
        "a.0.b.c.d",
    ];
    for p in paths {
        assert_eq!(lookup_difference(&root, p), None);
    }
    for scalar in ["null", "1", "\"s\"", "[]", "{}", "[1]"] {
        let v = Value::from_json(scalar).unwrap();
        for p in paths {
            assert_eq!(lookup_difference(&v, p), None);
        }
    }
}

fn gen_path(rng: &mut Rng) -> String {
    let segs = [
        "a",
        "data",
        "type",
        "id",
        "x\\n",
        "é",
        "0",
        "1",
        "2",
        "3",
        "00",
        "-1",
        "",
        "99999999999999999999",
    ];
    (0..rng.below(5))
        .map(|_| *rng.pick(&segs))
        .collect::<Vec<_>>()
        .join(".")
}

#[test]
fn random_paths_resolve_as_pr46_resolved_them() {
    let (seed, cases) = settings();
    for case in 0..cases * 4 {
        let mut rng = Rng::for_case(seed, "path", case);
        let Ok(root) = Value::from_json(&gen_value(&mut rng, 4)) else {
            continue;
        };
        let p = gen_path(&mut rng);
        if let Some(d) = lookup_difference(&root, &p) {
            panic!("seed {seed:#x} case {case}: {d}");
        }
    }
}

// ---------------------------------------------------------------------------
// assert_json.

/// PR #46's comparison: the response as a value, compared whole.
fn reference_eq(r: &Response, expected: &Value) -> bool {
    r.to_value() == *expected
}

fn gen_error(rng: &mut Rng) -> GraphQLError {
    let mut e = GraphQLError::new(*rng.pick(&["boom", "", "é", "m\n"]));
    for _ in 0..rng.below(3) {
        e.locations
            .push(ErrorLocation::new(1 + rng.below(3), 1 + rng.below(3)));
    }
    for _ in 0..rng.below(3) {
        e.path.push(if rng.chance(50) {
            PathSegment::Field((*rng.pick(&["a", "b", "0"])).to_owned())
        } else {
            PathSegment::Index(rng.below(3))
        });
    }
    for _ in 0..rng.below(3) {
        e.extensions.insert(
            (*rng.pick(&["code", "x"])).to_owned(),
            Value::from_json(&gen_value(rng, 2)).unwrap_or(Value::Null),
        );
    }
    e
}

fn gen_response(rng: &mut Rng) -> Response {
    let data = if rng.chance(80) {
        Some(Value::from_json(&gen_value(rng, 3)).unwrap_or(Value::Null))
    } else {
        None
    };
    let errors = (0..rng.below(3)).map(|_| gen_error(rng)).collect();
    let mut r = Response::new(data, errors);
    for _ in 0..rng.below(2) {
        r.extensions.insert(
            (*rng.pick(&["cost", "trace"])).to_owned(),
            Value::from_json(&gen_value(rng, 2)).unwrap_or(Value::Null),
        );
    }
    if rng.chance(10) {
        r.incremental = Some(Box::new(artemis_core::incremental::IncrementalParts {
            pending: Vec::new(),
            incremental: Vec::new(),
            completed: Vec::new(),
            has_next: rng.chance(50),
        }));
    }
    r
}

/// Change `v` a little, somewhere: a reordered object, `1` as `1.0`, a
/// null, a dropped or added key, a changed scalar.
fn perturb(rng: &mut Rng, v: &mut Value) {
    match v {
        Value::Object(map) if !map.is_empty() => {
            let n = map.len();
            match rng.below(6) {
                0 if n > 1 => {
                    let mut entries: Vec<(String, Value)> =
                        std::mem::take(map).into_iter().collect();
                    let k = rng.below(n);
                    entries.swap(k, (k + 1) % n);
                    *map = entries.into_iter().collect();
                }
                1 => {
                    let k = map.keys().nth(rng.below(n)).cloned().unwrap_or_default();
                    map.shift_remove(k.as_str());
                }
                2 => {
                    map.insert("extra".to_owned(), Value::Null);
                }
                _ => {
                    let k = rng.below(n);
                    if let Some((_, child)) = map.iter_mut().nth(k) {
                        perturb(rng, child);
                    }
                }
            }
        }
        Value::List(items) if !items.is_empty() => {
            if rng.chance(15) {
                items.pop();
            } else {
                let k = rng.below(items.len());
                perturb(rng, &mut items[k]);
            }
        }
        Value::Int(n) => {
            #[allow(clippy::cast_precision_loss)] // small test integers
            let f = *n as f64;
            *v = match rng.below(3) {
                0 => Value::Float(f),
                1 => Value::Int(*n + 1),
                _ => Value::String(n.to_string()),
            };
        }
        Value::Float(f) if f.fract() == 0.0 && f.abs() < 1e15 => {
            #[allow(clippy::cast_possible_truncation)] // checked above
            let i = *f as i64;
            *v = Value::Int(i);
        }
        Value::Null => *v = Value::Object(OrderedMap::new()),
        Value::String(s) => s.push('x'),
        Value::Boolean(b) => *b = !*b,
        _ => *v = Value::Null,
    }
}

/// `text`: the expected JSON, as a test writes it.
fn assert_json_difference(r: &Response, text: &str) -> Option<String> {
    let expected = &Value::from_json(text).unwrap();
    let new = response_eq_value(r, expected);
    let old = reference_eq(r, expected);
    if new != old {
        return Some(format!(
            "response_eq_value: {new}, PR #46: {old}\n  response: {}\n  expected: {}",
            r.to_json_string(),
            expected.to_json_string()
        ));
    }
    // Through the API, with the panic message.
    let t = TestResponse::new(r.clone());
    let got = outcome(|| {
        t.assert_json(text);
    });
    let want = if old {
        Ok(())
    } else {
        let actual = r.to_value();
        let expected = Value::from_json(text).unwrap();
        Err(format!(
            "the response differs at `{}`\n  expected: {}\n    actual: {}",
            first_difference(&actual, &expected),
            expected.to_json_string(),
            actual.to_json_string()
        ))
    };
    (got != want).then(|| format!("assert_json: {got:?}\n  PR #46: {want:?}"))
}

#[test]
fn assert_json_decides_as_pr46_did() {
    let (seed, cases) = settings();
    let mut equal = 0u64;
    quietly(|| {
        for case in 0..cases * 2 {
            let mut rng = Rng::for_case(seed, "assert-json", case);
            let r = gen_response(&mut rng);
            let mut expected = r.to_value();
            if rng.chance(70) {
                for _ in 0..=rng.below(2) {
                    perturb(&mut rng, &mut expected);
                }
            }
            // On the value itself (`1` and `1.0` stay apart: the encoder
            // writes a whole `Float` without a fraction)...
            assert_eq!(
                response_eq_value(&r, &expected),
                reference_eq(&r, &expected),
                "seed {seed:#x} case {case}: {} vs {expected:?}",
                r.to_json_string()
            );
            // ...and through JSON text, as a test writes it.
            let text = expected.to_json_string();
            equal += u64::from(reference_eq(&r, &Value::from_json(&text).unwrap()));
            if let Some(d) = assert_json_difference(&r, &text) {
                panic!("seed {seed:#x} case {case}: {d}");
            }
        }
    });
    assert!(
        equal > cases / 4 && equal < cases * 2 - cases / 4,
        "{equal}"
    );
}

#[test]
fn assert_json_hand_written_cases() {
    let mut error = GraphQLError::new("boom");
    error.locations.push(ErrorLocation::new(1, 2));
    error.path = vec![PathSegment::Field("a".into()), PathSegment::Index(0)];
    let mut with_ext = error.clone();
    with_ext.extensions.insert("code".into(), Value::from("X"));
    let cases: Vec<(Response, &str)> = vec![
        (
            Response::new(Some(Value::from_json(r#"{"a":1}"#).unwrap()), vec![]),
            r#"{"data":{"a":1}}"#,
        ),
        (
            Response::new(Some(Value::from_json(r#"{"a":1}"#).unwrap()), vec![]),
            r#"{"data":{"a":1.0}}"#,
        ),
        (
            Response::new(Some(Value::from_json(r#"{"a":1.0}"#).unwrap()), vec![]),
            r#"{"data":{"a":1}}"#,
        ),
        (
            Response::new(Some(Value::from_json(r#"{"a":null}"#).unwrap()), vec![]),
            r#"{"data":{"a":null}}"#,
        ),
        (
            Response::new(
                Some(Value::from_json(r#"{"a":{"b":null}}"#).unwrap()),
                vec![],
            ),
            r#"{"data":{"a":{}}}"#,
        ),
        (
            Response::new(Some(Value::from_json(r#"{"a":1,"b":2}"#).unwrap()), vec![]),
            r#"{"data":{"b":2,"a":1}}"#,
        ),
        (Response::new(None, vec![]), "{}"),
        (Response::new(None, vec![]), r#"{"data":null}"#),
        (Response::new(Some(Value::Null), vec![]), r#"{"data":null}"#),
        (Response::new(Some(Value::Null), vec![]), "{}"),
        (
            Response::new(None, vec![error.clone()]),
            r#"{"errors":[{"message":"boom","locations":[{"line":1,"column":2}],"path":["a",0]}]}"#,
        ),
        (
            Response::new(None, vec![error.clone()]),
            r#"{"errors":[{"message":"boom","locations":[{"column":2,"line":1}],"path":["a",0]}]}"#,
        ),
        (
            Response::new(None, vec![error.clone()]),
            r#"{"errors":[{"message":"boom","locations":[{"line":1.0,"column":2}],"path":["a",0]}]}"#,
        ),
        (
            Response::new(None, vec![error.clone()]),
            r#"{"errors":[{"message":"boom","locations":[{"line":1,"column":2}],"path":["a",0.0]}]}"#,
        ),
        (
            Response::new(None, vec![error.clone()]),
            r#"{"errors":[{"message":"boom","locations":[{"line":1,"column":2,"x":1}],"path":["a",0]}]}"#,
        ),
        (
            Response::new(None, vec![error.clone()]),
            r#"{"errors":[{"message":"boom","path":["a",0]}]}"#,
        ),
        (
            Response::new(None, vec![error.clone()]),
            r#"{"errors":[{"message":"boom","locations":[{"line":1,"column":2}],"path":["a","0"]}]}"#,
        ),
        (
            Response::new(None, vec![error.clone()]),
            r#"{"errors":[{"message":"boom","locations":[{"line":1,"column":2}],"path":["a",0],"extensions":{}}]}"#,
        ),
        (
            Response::new(None, vec![with_ext.clone()]),
            r#"{"errors":[{"message":"boom","locations":[{"line":1,"column":2}],"path":["a",0],"extensions":{"code":"X"}}]}"#,
        ),
        (
            Response::new(None, vec![with_ext.clone()]),
            r#"{"errors":[{"message":"boom","locations":[{"line":1,"column":2}],"path":["a",0]}]}"#,
        ),
        (
            Response::new(Some(Value::from_json("{}").unwrap()), vec![with_ext]),
            r#"{"data":{},"errors":[]}"#,
        ),
        (
            Response::new(Some(Value::from_json("{}").unwrap()), vec![error]),
            r#"{"data":{},"errors":[{"message":"boom","locations":[{"line":1,"column":2}],"path":["a",0]}]}"#,
        ),
        (
            Response::new(Some(Value::from_json("{}").unwrap()), vec![]),
            r#"{"data":{},"extensions":{}}"#,
        ),
        (
            Response::new(Some(Value::from_json("{}").unwrap()), vec![]),
            "[]",
        ),
    ];
    quietly(|| {
        for (r, expected) in cases {
            assert_eq!(assert_json_difference(&r, expected), None, "{expected}");
        }
    });
}

// ---------------------------------------------------------------------------
// Error matching.

fn gen_expected(rng: &mut Rng) -> ExpectedError {
    let mut x = match rng.below(4) {
        0 => ExpectedError::any(),
        1 => ExpectedError::message(*rng.pick(&["boom", "", "é", "bo"])),
        _ => ExpectedError::containing(*rng.pick(&["boom", "", "o", "x"])),
    };
    if rng.chance(40) {
        x = x.path(rng.pick::<&str>(&["", "a", "a.0", "0", "a.b", "b.1.a"]));
    }
    for _ in 0..rng.below(3) {
        x = x.extension(
            *rng.pick(&["code", "x"]),
            Value::from_json(&gen_value(rng, 1)).unwrap_or(Value::Null),
        );
    }
    x
}

#[test]
fn error_matching_decides_as_pr46_did() {
    let (seed, cases) = settings();
    let mut matched = 0u64;
    quietly(|| {
        for case in 0..cases * 4 {
            let mut rng = Rng::for_case(seed, "matches", case);
            let x = gen_expected(&mut rng);
            let e = gen_error(&mut rng);
            let new = x.matches(&e);
            let old = x.mismatches(&e).is_empty();
            matched += u64::from(old);
            assert_eq!(new, old, "seed {seed:#x} case {case}: {x} vs {e:?}");
            // Through `assert_error` / `assert_errors`, with their messages
            // (the same code builds them; the verdict picks the branch).
            let r = TestResponse::new(Response::new(None, vec![e.clone(), gen_error(&mut rng)]));
            let one = outcome(|| {
                r.assert_error(x.clone());
            });
            let any = r.response.errors.iter().any(|e| x.mismatches(e).is_empty());
            assert_eq!(one.is_ok(), any, "seed {seed:#x} case {case}");
            let all = outcome(|| {
                r.assert_errors(&[x.clone(), ExpectedError::any()]);
            });
            assert_eq!(all.is_ok(), old, "seed {seed:#x} case {case}: {all:?}");
            if let Err(m) = &all {
                assert!(
                    m.starts_with("error [0] does not match"),
                    "seed {seed:#x} case {case}: {m}"
                );
            }
        }
    });
    assert!(matched > cases / 4, "{matched}");
}
