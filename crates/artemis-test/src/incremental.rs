//! Merging the payloads of an incremental response (`@defer` / `@stream`)
//! into the complete result.

use std::fmt;

use artemis_core::incremental::{IncrementalParts, IncrementalResult};
use artemis_core::{OrderedMap, PathSegment, Value};
use artemis_server::Response;

use crate::path;
use crate::response::TestResponse;

/// The payloads of an incremental response and their merge.
#[derive(Debug, Clone)]
pub struct Incremental {
    payloads: Vec<TestResponse>,
    merged: TestResponse,
}

impl Incremental {
    pub(crate) fn new(payloads: Vec<TestResponse>, merged: TestResponse) -> Self {
        Self { payloads, merged }
    }

    /// The payloads as they were delivered.
    pub fn payloads(&self) -> &[TestResponse] {
        &self.payloads
    }

    /// The payloads as compact JSON, one per payload.
    pub fn payloads_json(&self) -> Vec<String> {
        self.payloads.iter().map(TestResponse::json).collect()
    }

    /// The complete result the payloads add up to (see
    /// [`merge_incremental`]).
    pub fn merged(&self) -> &TestResponse {
        &self.merged
    }
}

/// Why payloads do not form a well-formed incremental response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeError {
    /// The payload (0-based) where merging failed.
    pub payload: usize,
    /// What was wrong.
    pub reason: String,
}

impl fmt::Display for MergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "payload {}: {}", self.payload, self.reason)
    }
}

impl std::error::Error for MergeError {}

/// Merge the payloads of an incremental response into the complete result
/// a client reconstructs: deferred fragments' `data` merged into the
/// object at their pending path (plus `subPath`), streamed `items` appended
/// to the list at their pending path, and every error (initial, per result
/// and per completed entry) in delivery order. `extensions` of later
/// payloads are merged over earlier ones.
///
/// A single complete response (no incremental parts) merges to itself.
/// The result has the same values as
/// [`Server::execute`](artemis_server::Server::execute)'s response for the
/// same request (which ignores `@defer` and `@stream`), up to the order of
/// object keys and errors: a deferred fragment's fields are merged after
/// the keys already present, as a client merging the payloads does.
///
/// It also checks the payloads' protocol: the first payload carries
/// `data`, later ones do not; every result and completion refers to a
/// pending id; nothing follows `hasNext: false`; the last payload has
/// `hasNext: false`; every pending id completes.
///
/// ```
/// use artemis_core::ExecutionResponse;
/// use artemis_test::merge_incremental;
///
/// let payloads = [
///     r#"{"data":{"a":1,"list":[1]},"pending":[{"id":"0","path":[]},{"id":"1","path":["list"]}],"hasNext":true}"#,
///     r#"{"incremental":[{"id":"0","data":{"b":2}},{"id":"1","items":[2,3]}],"completed":[{"id":"0"},{"id":"1"}],"hasNext":false}"#,
/// ];
/// let payloads: Vec<ExecutionResponse> = payloads
///     .iter()
///     .map(|p| artemis_test::decode::response_from_json(p).unwrap())
///     .collect();
/// let merged = merge_incremental(&payloads).unwrap();
/// assert_eq!(merged.to_json_string(), r#"{"data":{"a":1,"list":[1,2,3],"b":2}}"#);
/// ```
#[allow(clippy::too_many_lines)] // one pass over the payloads, checking as it goes
pub fn merge_incremental(payloads: &[Response]) -> Result<Response, MergeError> {
    let err = |payload: usize, reason: String| MergeError { payload, reason };
    let Some(first) = payloads.first() else {
        return Err(err(0, "there are no payloads".to_owned()));
    };
    let mut merged = Response::new(first.data.clone(), first.errors.clone());
    merged.extensions.clone_from(&first.extensions);
    let Some(parts) = &first.incremental else {
        if payloads.len() > 1 {
            return Err(err(
                1,
                "the first payload is a complete result, yet more payloads follow".to_owned(),
            ));
        }
        return Ok(merged);
    };
    if merged.data.is_none() {
        return Err(err(0, "the initial payload has no `data`".to_owned()));
    }
    let mut pending: OrderedMap<String, Vec<PathSegment>> = OrderedMap::new();
    let mut has_next = true;
    for (i, payload) in payloads.iter().enumerate() {
        if !has_next {
            return Err(err(i, "a payload follows `hasNext: false`".to_owned()));
        }
        let parts: &IncrementalParts = if i == 0 {
            parts
        } else {
            if payload.data.is_some() {
                return Err(err(i, "a subsequent payload carries `data`".to_owned()));
            }
            merged.errors.extend(payload.errors.iter().cloned());
            match &payload.incremental {
                Some(parts) => parts,
                None => return Err(err(i, "the payload has no incremental parts".to_owned())),
            }
        };
        if i > 0 {
            for (k, v) in &payload.extensions {
                merged.extensions.insert(k.clone(), v.clone());
            }
        }
        for p in &parts.pending {
            if pending.insert(p.id.clone(), p.path.clone()).is_some() {
                return Err(err(i, format!("id {:?} is announced twice", p.id)));
            }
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
                    let Some(at) = pending.get(id.as_str()) else {
                        return Err(err(
                            i,
                            format!("a deferred result refers to unknown id {id:?}"),
                        ));
                    };
                    let mut full = at.clone();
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
                    merge_object(target, fields);
                    merged.errors.extend(errors.iter().cloned());
                }
                IncrementalResult::Stream { id, items, errors } => {
                    let Some(at) = pending.get(id.as_str()) else {
                        return Err(err(i, format!("streamed items refer to unknown id {id:?}")));
                    };
                    let at = at.clone();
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
            if pending.shift_remove(c.id.as_str()).is_none() {
                return Err(err(i, format!("completed refers to unknown id {:?}", c.id)));
            }
            merged.errors.extend(c.errors.iter().cloned());
        }
        has_next = parts.has_next;
    }
    if has_next {
        return Err(err(
            payloads.len() - 1,
            "the last payload has `hasNext: true`".to_owned(),
        ));
    }
    if !pending.is_empty() {
        let ids: Vec<&str> = pending.keys().map(String::as_str).collect();
        return Err(err(
            payloads.len() - 1,
            format!("ids never completed: {}", ids.join(", ")),
        ));
    }
    Ok(merged)
}

/// Merge `fields` into `target`: new keys are appended, objects present on
/// both sides are merged recursively, anything else is replaced.
fn merge_object(target: &mut OrderedMap<String, Value>, fields: &OrderedMap<String, Value>) {
    for (k, v) in fields {
        match (target.get_mut(k.as_str()), v) {
            (Some(Value::Object(existing)), Value::Object(more)) => merge_object(existing, more),
            (Some(slot), _) => *slot = v.clone(),
            (None, _) => {
                target.insert(k.clone(), v.clone());
            }
        }
    }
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
