//! PR #47 made [`response_from_json`] stream the top-level members
//! (`artemis_core::json::parse_object_members`) instead of decoding a
//! `Value` and converting it, and moved the shared checks of both
//! decoders into `finish_response`. This suite compares both decoders with
//! PR #46's ([`reference`], a test-only copy): the same response (its
//! `Debug` form: data, errors, extensions, incremental parts) or the same
//! error text, on a hand-written corpus and on seeded random responses and
//! byte-level mutations of them.

use super::*;
use crate::test_support::{Rng, gen_string, gen_value, mutate, settings, shrink};

/// PR #46's decoders (`origin/stack/36-test-implicit-states`,
/// `src/decode.rs`); the helpers they call are unchanged.
pub(crate) mod reference {
    use super::super::{completed_result, errors, incremental_result, list, pending_result};
    use artemis_core::incremental::IncrementalParts;
    use artemis_core::{OrderedMap, Value};
    use artemis_server::Response;

    pub(crate) fn response_from_json(json: &str) -> Result<Response, String> {
        let value = Value::from_json(json).map_err(|e| format!("not JSON ({e})"))?;
        response_from_value(value)
    }

    pub(crate) fn response_from_value(value: Value) -> Result<Response, String> {
        let Value::Object(mut obj) = value else {
            return Err("a response must be a JSON object".to_owned());
        };
        let data = obj.shift_remove("data");
        let errors = match obj.shift_remove("errors") {
            None => Vec::new(),
            Some(v) => errors(v, "errors")?,
        };
        let extensions = match obj.shift_remove("extensions") {
            None => OrderedMap::new(),
            Some(Value::Object(m)) => m,
            Some(_) => return Err("`extensions` must be an object".to_owned()),
        };
        let has_next = obj.shift_remove("hasNext");
        let pending = obj.shift_remove("pending");
        let incremental = obj.shift_remove("incremental");
        let completed = obj.shift_remove("completed");
        if let Some(key) = obj.keys().next() {
            return Err(format!("unexpected response key `{key}`"));
        }
        let mut response = Response::new(data, errors);
        response.extensions = extensions;
        if has_next.is_none() && (pending.is_some() || incremental.is_some() || completed.is_some())
        {
            return Err("incremental delivery fields without `hasNext`".to_owned());
        }
        if let Some(has_next) = has_next {
            let Value::Boolean(has_next) = has_next else {
                return Err("`hasNext` must be a boolean".to_owned());
            };
            response.incremental = Some(Box::new(IncrementalParts {
                pending: list(pending, "pending")?
                    .into_iter()
                    .map(pending_result)
                    .collect::<Result<_, _>>()?,
                incremental: list(incremental, "incremental")?
                    .into_iter()
                    .map(incremental_result)
                    .collect::<Result<_, _>>()?,
                completed: list(completed, "completed")?
                    .into_iter()
                    .map(completed_result)
                    .collect::<Result<_, _>>()?,
                has_next,
            }));
        }
        Ok(response)
    }
}

fn show(r: Result<Response, String>) -> Result<String, String> {
    r.map(|r| format!("{r:?}"))
}

/// The first difference between the decoders and PR #46's on `json`.
fn difference(json: &str) -> Option<String> {
    let (new, old) = (
        show(response_from_json(json)),
        show(reference::response_from_json(json)),
    );
    if new != old {
        return Some(format!("response_from_json: {new:?}\n  PR #46: {old:?}"));
    }
    if let Ok(value) = Value::from_json(json) {
        let (new, old) = (
            show(response_from_value(value.clone())),
            show(reference::response_from_value(value)),
        );
        if new != old {
            return Some(format!("response_from_value: {new:?}\n  PR #46: {old:?}"));
        }
    }
    None
}

#[track_caller]
fn assert_same(json: &str) {
    if let Some(d) = difference(json) {
        let chars: Vec<char> = json.chars().collect();
        let small: String = shrink(&chars, |c| {
            difference(&c.iter().collect::<String>()).is_some()
        })
        .into_iter()
        .collect();
        panic!("{d}\n  input: {json:?}\n  shrunk: {small:?}");
    }
}

/// The checks in the order PR #46 made them: a bad `errors` or
/// `extensions` is reported before an unexpected key.
#[test]
fn errors_and_extensions_are_checked_before_unexpected_keys() {
    for json in [
        r#"{"errors":5,"foo":1}"#,
        r#"{"foo":1,"errors":5}"#,
        r#"{"errors":[{"nope":1}],"foo":1}"#,
        r#"{"errors":[{"message":"m","path":[-1]}],"foo":1}"#,
        r#"{"extensions":[],"foo":1}"#,
        r#"{"foo":1,"extensions":1}"#,
        r#"{"foo":1,"hasNext":1}"#,
        r#"{"foo":1,"pending":[]}"#,
        r#"{"foo":1,"bar":2}"#,
        r#"{"bar":1,"foo":2,"bar":3}"#,
    ] {
        assert_same(json);
    }
}

#[test]
fn the_corpus_decodes_as_pr46_did() {
    let corpus = [
        "",
        "null",
        "[]",
        "1",
        "\"x\"",
        "{}",
        "{",
        "{} x",
        "\u{feff}{}",
        r#"{"data":null}"#,
        r#"{"data":{"a":1}}"#,
        r#"{"data":1}"#,
        r#"{"data":{"a":1},"data":{"b":2}}"#,
        r#"{"errors":[]}"#,
        r#"{"errors":[{"message":"m"}],"data":null}"#,
        r#"{"errors":[{"message":"m","locations":[{"line":1,"column":2}],"path":["a",0],"extensions":{"code":"X"}}]}"#,
        r#"{"errors":[{"message":"m","locations":[{"line":-1,"column":2}]}]}"#,
        r#"{"errors":[{"message":"m","locations":[{"line":1.0,"column":2}]}]}"#,
        r#"{"errors":[{"message":"m","locations":[{"line":1}]}]}"#,
        r#"{"errors":[{"message":"m","path":["a",1.5]}]}"#,
        r#"{"errors":[{"message":"m","path":"a"}]}"#,
        r#"{"errors":[{"message":"m","extensions":[]}]}"#,
        r#"{"errors":[{"message":"m","other":1}]}"#,
        r#"{"errors":[{"message":1}]}"#,
        r#"{"errors":[{"message":"a"}],"errors":[{"message":"b"}]}"#,
        r#"{"errors":{}}"#,
        r#"{"extensions":{"a":1}}"#,
        r#"{"extensions":null}"#,
        r#"{"hasNext":true}"#,
        r#"{"hasNext":"true"}"#,
        r#"{"hasNext":false,"hasNext":true}"#,
        r#"{"pending":[]}"#,
        r#"{"data":{},"pending":[{"id":"0","path":[]}],"hasNext":true}"#,
        r#"{"data":{},"pending":[{"id":0,"path":[]}],"hasNext":true}"#,
        r#"{"data":{},"pending":[{"id":"0","path":[],"label":1}],"hasNext":true}"#,
        r#"{"data":{},"pending":{},"hasNext":true}"#,
        r#"{"incremental":[{"id":"0","data":{"b":2},"subPath":["x"]}],"completed":[{"id":"0"}],"hasNext":false}"#,
        r#"{"incremental":[{"id":"0","items":[1,2],"errors":[{"message":"m"}]}],"hasNext":true}"#,
        r#"{"incremental":[{"id":"0"}],"hasNext":true}"#,
        r#"{"incremental":[{"id":"0","items":3}],"hasNext":true}"#,
        r#"{"completed":[{"id":"0","errors":[{"message":"m"}]}],"hasNext":false}"#,
        r#"{"completed":[{"id":"0","errors":5}],"hasNext":false}"#,
        r#"{"completed":[1],"hasNext":false}"#,
        r#"{"extensions":{},"errors":[{"message":"m"}],"data":{"a":[1,{"b":null}]},"hasNext":false}"#,
        r#"{"data":{"n":1e999}}"#,
        r#"{"data":{"s":"\ud800"}}"#,
        r#"{"data":[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]}"#,
    ];
    for json in corpus {
        assert_same(json);
    }
    // Nesting at and past the core decoder's limit (the top level counts).
    for depth in 125..=130 {
        assert_same(&format!(
            r#"{{"data":{}{}}}"#,
            "[".repeat(depth),
            "]".repeat(depth)
        ));
    }
}

fn gen_error(rng: &mut Rng) -> String {
    let mut members = Vec::new();
    if rng.chance(92) {
        members.push(format!(
            "\"message\":{}",
            if rng.chance(95) {
                gen_string(rng)
            } else {
                "1".to_owned()
            }
        ));
    }
    if rng.chance(30) {
        let line = *rng.pick(&["1", "0", "-1", "1.0", "\"1\"", "99999999999999999999"]);
        let locs = if rng.chance(90) {
            format!(r#"[{{"line":{line},"column":3}}]"#)
        } else {
            (*rng.pick(&["[]", "{}", "[{}]", "[{\"line\":1}]"])).to_owned()
        };
        members.push(format!("\"locations\":{locs}"));
    }
    if rng.chance(40) {
        let seg = *rng.pick(&["\"a\"", "0", "3", "-1", "1.5", "null", "\"\""]);
        members.push(format!("\"path\":[\"a\",{seg}]"));
    }
    if rng.chance(25) {
        members.push(format!(
            "\"extensions\":{}",
            if rng.chance(85) {
                r#"{"code":"X","n":[1]}"#.to_owned()
            } else {
                gen_value(rng, 1)
            }
        ));
    }
    if rng.chance(5) {
        members.push("\"other\":1".to_owned());
    }
    if rng.chance(30) {
        members.reverse();
    }
    format!("{{{}}}", members.join(","))
}

fn gen_list(rng: &mut Rng, item: impl Fn(&mut Rng) -> String) -> String {
    if rng.chance(5) {
        return gen_value(rng, 1);
    }
    let items: Vec<String> = (0..rng.below(3)).map(|_| item(rng)).collect();
    format!("[{}]", items.join(","))
}

/// A random GraphQL response, mostly well-formed.
fn gen_response(rng: &mut Rng) -> String {
    let mut members: Vec<String> = Vec::new();
    for _ in 0..=rng.below(5) {
        let member = match rng.below(11) {
            0 | 1 => format!("\"data\":{}", gen_value(rng, 3)),
            2 | 3 => format!("\"errors\":{}", gen_list(rng, gen_error)),
            4 => format!(
                "\"extensions\":{}",
                if rng.chance(80) {
                    r#"{"cost":1}"#.to_owned()
                } else {
                    gen_value(rng, 1)
                }
            ),
            5 => format!(
                "\"hasNext\":{}",
                rng.pick(&["true", "false", "true", "1", "null"])
            ),
            6 => format!(
                "\"pending\":{}",
                gen_list(rng, |r| {
                    let id = *r.pick(&["\"0\"", "\"1\"", "0"]);
                    let label = if r.chance(20) { ",\"label\":\"L\"" } else { "" };
                    format!(r#"{{"id":{id},"path":["a",0]{label}}}"#)
                })
            ),
            7 => format!(
                "\"incremental\":{}",
                gen_list(rng, |r| match r.below(4) {
                    0 => r#"{"id":"0","items":[1,{"a":2}]}"#.to_owned(),
                    1 => r#"{"id":"0","data":{"b":1},"subPath":["x",1]}"#.to_owned(),
                    2 => format!(r#"{{"id":"0","data":{{}},"errors":[{}]}}"#, gen_error(r)),
                    _ => r#"{"id":"0"}"#.to_owned(),
                })
            ),
            8 => format!(
                "\"completed\":{}",
                gen_list(rng, |r| if r.chance(70) {
                    r#"{"id":"0"}"#.to_owned()
                } else {
                    format!(r#"{{"id":"0","errors":[{}]}}"#, gen_error(r))
                })
            ),
            9 => format!(
                "\"{}\":{}",
                rng.pick(&["foo", "Data", "label"]),
                gen_value(rng, 1)
            ),
            _ => "\"hasNext\":true".to_owned(),
        };
        members.push(member);
    }
    format!("{{{}}}", members.join(","))
}

#[test]
fn random_responses_decode_as_pr46_did() {
    let (seed, cases) = settings();
    let mut accepted = 0u64;
    for case in 0..cases * 2 {
        let mut rng = Rng::for_case(seed, "decode", case);
        let json = gen_response(&mut rng);
        let json = if rng.chance(30) {
            mutate(&mut rng, &json)
        } else {
            json
        };
        accepted += u64::from(response_from_json(&json).is_ok());
        if let Some(d) = difference(&json) {
            let chars: Vec<char> = json.chars().collect();
            let small: String = shrink(&chars, |c| {
                difference(&c.iter().collect::<String>()).is_some()
            })
            .into_iter()
            .collect();
            panic!("seed {seed:#x} case {case}: {d}\n  input: {json:?}\n  shrunk: {small:?}");
        }
    }
    assert!(accepted > cases / 4 && accepted < cases * 2 - cases / 4);
}
