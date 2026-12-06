//! Merging the payloads of an incremental response (`@defer` / `@stream`)
//! into the complete result.

use std::fmt;

use artemis_core::incremental::IncrementalResult;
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
/// It also checks the payloads' protocol (spec/IncrementalMerge.tla): the
/// first payload carries `data` and announces work (`pending`), but no
/// `incremental` or `completed` entries; later ones carry no `data` and no
/// top-level `errors`; every id is announced once, at a path present in
/// the data; every result and completion refers to a pending id, and an id
/// completes once; a field is delivered once (deferred data never replaces
/// a value already in the data); nothing follows `hasNext: false`; the last
/// payload has `hasNext: false`; every pending id completes.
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
                    "the initial payload carries `incremental` or `completed` entries".to_owned(),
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
        // An id announced by this payload sits in the data delivered by now
        // (its parent is delivered first, at the latest in this payload).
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

/// Where the response is (spec/IncrementalMerge.tla, the payload level).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Phase {
    /// No payload yet.
    #[default]
    Initial,
    /// The last payload had `hasNext: true`.
    Open,
    /// The last payload had `hasNext: false`.
    Closed,
}

/// A payload with its `hasNext`, or the end of the payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadEvent {
    Payload { has_next: bool },
    End,
}

/// The only place the payload phase changes.
pub(crate) fn payload_transition(phase: Phase, event: PayloadEvent) -> Result<Phase, &'static str> {
    match (phase, event) {
        (Phase::Initial | Phase::Open, PayloadEvent::Payload { has_next: true }) => Ok(Phase::Open),
        (Phase::Initial | Phase::Open, PayloadEvent::Payload { has_next: false }) => {
            Ok(Phase::Closed)
        }
        (Phase::Closed, PayloadEvent::Payload { .. }) => Err("a payload follows `hasNext: false`"),
        (Phase::Initial, PayloadEvent::End) => Err("there are no payloads"),
        (Phase::Open, PayloadEvent::End) => Err("the last payload has `hasNext: true`"),
        (Phase::Closed, PayloadEvent::End) => Ok(Phase::Closed),
    }
}

/// One id's lifecycle (spec/IncrementalMerge.tla, `cState`). `Unknown`
/// ids are the ones absent from the checker's table; ids are never
/// removed, so an id cannot be announced again (M-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdState {
    Unknown,
    Pending,
    Completed,
}

/// What a payload does to an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdEvent {
    /// A `pending` entry.
    Announce,
    /// An `incremental` entry (deferred data or stream items).
    Result,
    /// A `completed` entry.
    Complete,
}

/// Why an id event is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdError {
    AnnouncedTwice,
    AnnouncedBefore,
    Unknown,
    AlreadyCompleted,
    CompletedTwice,
}

impl IdError {
    fn describe(self, id: &str, what: &str) -> String {
        match self {
            Self::AnnouncedTwice => format!("id {id:?} is announced twice"),
            Self::AnnouncedBefore => format!("id {id:?} was announced before"),
            Self::Unknown if what == "completed" => {
                format!("completed refers to unknown id {id:?}")
            }
            Self::Unknown if what == "streamed items" => {
                format!("streamed items refer to unknown id {id:?}")
            }
            Self::Unknown => format!("{what} refers to unknown id {id:?}"),
            Self::AlreadyCompleted if what == "streamed items" => {
                format!("streamed items refer to id {id:?}, which already completed")
            }
            Self::AlreadyCompleted => {
                format!("{what} refers to id {id:?}, which already completed")
            }
            Self::CompletedTwice => format!("id {id:?} is completed twice"),
        }
    }
}

/// The only place an id's state changes.
#[allow(clippy::match_same_arms)] // one row per rule
pub(crate) fn id_transition(state: IdState, event: IdEvent) -> Result<IdState, IdError> {
    match (state, event) {
        (IdState::Unknown, IdEvent::Announce) => Ok(IdState::Pending),
        (IdState::Unknown, IdEvent::Result | IdEvent::Complete) => Err(IdError::Unknown),
        (IdState::Pending, IdEvent::Announce) => Err(IdError::AnnouncedTwice),
        (IdState::Pending, IdEvent::Result) => Ok(IdState::Pending),
        (IdState::Pending, IdEvent::Complete) => Ok(IdState::Completed),
        (IdState::Completed, IdEvent::Announce) => Err(IdError::AnnouncedBefore),
        (IdState::Completed, IdEvent::Result) => Err(IdError::AlreadyCompleted),
        (IdState::Completed, IdEvent::Complete) => Err(IdError::CompletedTwice),
    }
}

/// The protocol state of one incremental response: its phase and every
/// id it announced, with the id's path.
#[derive(Debug, Default)]
pub(crate) struct Checker {
    phase: Phase,
    ids: OrderedMap<String, (IdState, Vec<PathSegment>)>,
}

impl Checker {
    fn payload(&mut self, has_next: bool) -> Result<(), &'static str> {
        self.phase = payload_transition(self.phase, PayloadEvent::Payload { has_next })?;
        Ok(())
    }

    /// Apply `event` to `id` (with the announced `path`); the id's path.
    fn on(
        &mut self,
        id: &str,
        event: IdEvent,
        path: Option<&[PathSegment]>,
    ) -> Result<&[PathSegment], IdError> {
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
        self.phase = payload_transition(self.phase, PayloadEvent::End).map_err(str::to_owned)?;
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

/// Merge `fields` into `target` (at path `at`): new keys are appended and
/// objects present on both sides are merged recursively; any other value
/// already present is a field delivered twice (its path is returned).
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

#[cfg(test)]
mod tests {
    use super::*;

    /// spec/IncrementalMerge.tla's `cState` moves, row by row.
    #[test]
    fn id_transition_agrees_with_the_model_on_every_pair() {
        use IdEvent::{Announce, Complete, Result as Res};
        use IdState::{Completed, Pending, Unknown};
        let rows = [
            (Unknown, Announce, Ok(Pending)),
            (Unknown, Res, Err(IdError::Unknown)),
            (Unknown, Complete, Err(IdError::Unknown)),
            (Pending, Announce, Err(IdError::AnnouncedTwice)),
            (Pending, Res, Ok(Pending)),
            (Pending, Complete, Ok(Completed)),
            (Completed, Announce, Err(IdError::AnnouncedBefore)),
            (Completed, Res, Err(IdError::AlreadyCompleted)),
            (Completed, Complete, Err(IdError::CompletedTwice)),
        ];
        for (state, event, expected) in rows {
            assert_eq!(
                id_transition(state, event),
                expected,
                "{state:?} x {event:?}"
            );
        }
    }

    /// The payload level (`lastNext` / `Stop` in the model), row by row.
    #[test]
    fn payload_transition_agrees_with_the_model_on_every_pair() {
        use PayloadEvent::{End, Payload};
        use Phase::{Closed, Initial, Open};
        let rows = [
            (Initial, Payload { has_next: true }, Ok(Open)),
            (Initial, Payload { has_next: false }, Ok(Closed)),
            (Initial, End, Err("there are no payloads")),
            (Open, Payload { has_next: true }, Ok(Open)),
            (Open, Payload { has_next: false }, Ok(Closed)),
            (Open, End, Err("the last payload has `hasNext: true`")),
            (
                Closed,
                Payload { has_next: true },
                Err("a payload follows `hasNext: false`"),
            ),
            (
                Closed,
                Payload { has_next: false },
                Err("a payload follows `hasNext: false`"),
            ),
            (Closed, End, Ok(Closed)),
        ];
        for (phase, event, expected) in rows {
            assert_eq!(
                payload_transition(phase, event),
                expected,
                "{phase:?} x {event:?}"
            );
        }
    }
}
