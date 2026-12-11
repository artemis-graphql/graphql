//! An adapter between the [graphql-tla] conformance kit and `artemis-server`.
//!
//! The kit sends newline-delimited JSON on stdin: a schema, a document and,
//! one at a time, what each resolver should produce. The adapter builds a
//! [`Server`] for the schema with one resolver on every field. Each resolver
//! reports that it was called (`call`) and waits on a oneshot channel that
//! the main loop completes on the kit's `settle`.
//!
//! Everything runs on one thread, on the small executor in this file, and
//! nothing but a message from the kit can wake a task. So after each message
//! the adapter polls every woken task until none is left, at which point the
//! engine is blocked on the kit, and says `idle`.
//!
//! See `README.md` for the capabilities claimed and how to run the kit.
//!
//! [graphql-tla]: https://github.com/JoviDeCroock/graphql-tla

use std::collections::{BTreeMap, HashMap};
use std::future::{Future, poll_fn};
use std::io::{BufRead, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use artemis_core::{TypeDef, TypeRef, json};
use artemis_parser::{Definition, Directive, Selection, SelectionSet};
use artemis_server::stream::Stream;
use artemis_server::{Ctx, Error, PathSegment, Request, Requirements, Response, Server, Value};
use futures_channel::{mpsc, oneshot};
use futures_util::StreamExt;

/// The key of the value the adapter returns for `uncoercible` at a custom
/// scalar, which every custom scalar's result coercion rejects.
const UNREPRESENTABLE: &str = "unrepresentable";

/// The key used to attach the kit's `parent-values` token to root values,
/// subscription events and resolved objects.
const TOKEN_KEY: &str = "__token";

const BUILTIN_SCALARS: [&str; 5] = ["Int", "Float", "String", "Boolean", "ID"];

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// Write one line to the kit. U+2028 and U+2029 can only occur inside JSON
/// strings, where some line readers take them for line endings, so they are
/// escaped.
fn send_line(line: &str) {
    let line = line
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn send<const N: usize>(pairs: [(&str, Value); N]) {
    send_line(&Value::object(pairs).to_json_string());
}

fn send_error(id: &Value, message: impl Into<String>) {
    send([
        ("type", "error".into()),
        ("id", id.clone()),
        ("message", Value::String(message.into())),
    ]);
}

/// A `response` message carrying the response exactly as Artemis serializes
/// it: the kit also reads the line as text.
fn send_response(id: &Value, response: &Response) {
    send_result("response", id, response);
}

/// A `response`, or an `update`: a later result of an incremental stream.
fn send_result(kind: &str, id: &Value, response: &Response) {
    send_line(&format!(
        "{{\"type\":\"{kind}\",\"id\":{},\"response\":{}}}",
        id.to_json_string(),
        response.to_json_string()
    ));
}

fn member<'a>(message: &'a Value, key: &str) -> Option<&'a Value> {
    message.as_object().and_then(|o| o.get(key))
}

fn text<'a>(message: &'a Value, key: &str) -> &'a str {
    member(message, key).and_then(Value::as_str).unwrap_or("")
}

// ---------------------------------------------------------------------------
// One execution
// ---------------------------------------------------------------------------

/// What the kit's source stream does next.
enum Action {
    Emit(Option<Value>),
    Complete,
    Fail(String),
}

/// One `execute`: its pending calls and, for a streamed subscription, the
/// channels the kit drives it through. Resolvers find it in the request data.
struct Execution {
    id: Value,
    next_call: AtomicI64,
    /// Settles applied so far, for each call's `after` stamp.
    applied: AtomicI64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Value>>>,
    ended: AtomicBool,
    /// Whether the kit asked for `parent-values` tokens on this execution.
    parent_values: bool,
    /// The one event's token for a non-streamed subscription with `parent-values`.
    event_token: Option<Value>,
    /// Whether the kit drives the source stream.
    streamed: bool,
    source: Mutex<Option<mpsc::UnboundedReceiver<Action>>>,
    source_tx: Mutex<Option<mpsc::UnboundedSender<Action>>>,
    /// The client's `cancel` of the response stream.
    cancel_tx: Mutex<Option<oneshot::Sender<()>>>,
    cancel_rx: Mutex<Option<oneshot::Receiver<()>>>,
}

impl Execution {
    /// Report a call and return the channel its `settle` arrives on.
    fn call(
        &self,
        path: &[PathSegment],
        return_type: &TypeRef,
        parent: Option<Value>,
    ) -> oneshot::Receiver<Value> {
        let call = self.next_call.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(call, tx);
        let path = path
            .iter()
            .map(|segment| match segment {
                PathSegment::Field(name) => Value::String(name.clone()),
                PathSegment::Index(index) => Value::Int(i64::try_from(*index).unwrap_or(i64::MAX)),
            })
            .collect();
        let mut fields = vec![
            ("type", "call".into()),
            ("id", self.id.clone()),
            ("call", Value::Int(call)),
            ("path", Value::List(path)),
            ("returnType", Value::String(return_type.to_string())),
            ("after", Value::Int(self.applied.load(Ordering::SeqCst))),
        ];
        if let Some(parent) = parent {
            fields.push(("parent", parent));
        }
        send_line(&Value::object(fields).to_json_string());
        rx
    }
}

// ---------------------------------------------------------------------------
// Outcomes
// ---------------------------------------------------------------------------

/// What a field's named type is, as far as the outcomes need to know.
#[derive(Clone)]
enum Kind {
    Int,
    Float,
    Boolean,
    /// An enum, with its first value.
    Enum(String),
    CustomScalar,
    /// String, ID and the composite types.
    Other,
}

fn kind_of(ctx: &Ctx<'_>) -> Kind {
    let name = ctx.field().ty.type_name();
    match name {
        "Int" => Kind::Int,
        "Float" => Kind::Float,
        "Boolean" => Kind::Boolean,
        "String" | "ID" => Kind::Other,
        _ => match ctx.schema().type_def(name) {
            Some(TypeDef::Enum(e)) => {
                Kind::Enum(e.values.keys().next().cloned().unwrap_or_default())
            }
            Some(TypeDef::Scalar(_)) => Kind::CustomScalar,
            _ => Kind::Other,
        },
    }
}

fn unrepresentable() -> Value {
    Value::object([(UNREPRESENTABLE, Value::Boolean(true))])
}

/// The value a resolver returns for an outcome other than `error`.
fn value_for(ty: &TypeRef, kind: &Kind, outcome: &Value) -> Value {
    let ty = ty.nullable_type();
    match text(outcome, "kind") {
        // A leaf at a list position (a wrong shape) is the number 1.
        "leaf" if ty.is_list() => Value::Int(1),
        // The internal value the kit names, as it is: the integer 4 for an
        // ID, 2147483648 for an Int.
        "leaf" if member(outcome, "value").is_some() => {
            member(outcome, "value").cloned().unwrap_or(Value::Null)
        }
        "leaf" => match kind {
            Kind::Int => Value::Int(1),
            Kind::Float => Value::Float(1.5),
            Kind::Boolean => Value::Boolean(true),
            Kind::Enum(first) => Value::Enum(first.clone()),
            Kind::CustomScalar | Kind::Other => Value::String("v".into()),
        },
        // A value the leaf type can't represent.
        "uncoercible" => match kind {
            Kind::Int => Value::Float(1.2),
            Kind::Float => Value::Float(f64::INFINITY),
            Kind::Enum(_) => Value::Enum("NOT_A_VALUE_OF_THIS_ENUM".into()),
            Kind::Boolean | Kind::CustomScalar | Kind::Other => unrepresentable(),
        },
        // Abstract types resolve through `__typename`, Artemis's default.
        "object" => {
            let typename = Value::String(text(outcome, "type").into());
            match member(outcome, "token") {
                Some(token) => {
                    Value::object([("__typename", typename), (TOKEN_KEY, token.clone())])
                }
                None => Value::object([("__typename", typename)]),
            }
        }
        "list" => {
            let item_ty = match ty {
                TypeRef::List(inner) => inner,
                other => other,
            };
            let items = member(outcome, "items").and_then(Value::as_list);
            Value::List(
                items
                    .unwrap_or_default()
                    .iter()
                    .map(|item| value_for(item_ty, kind, item))
                    .collect(),
            )
        }
        _ => Value::Null,
    }
}

/// The resolver installed on every field: report the call, then complete
/// however the kit says.
fn resolve(ctx: &Ctx<'_>) -> Result<impl Future<Output = Result<Value, Error>> + use<>, Error> {
    let exec = ctx.data_arc::<Execution>()?;
    let ty = ctx.field().ty.clone();
    let kind = kind_of(ctx);
    let path = ctx.path().to_vec();
    let parent = exec.parent_values.then(|| {
        ctx.parent_field_value(TOKEN_KEY)
            .cloned()
            .unwrap_or(Value::Null)
    });
    let rx = exec.call(&path, &ty, parent);
    Ok(async move {
        let outcome = rx
            .await
            .map_err(|_| Error::new("the kit abandoned this call"))?;
        if text(&outcome, "kind") == "error" {
            let path: Vec<String> = path.iter().map(ToString::to_string).collect();
            return Err(Error::new(format!("resolver at {} failed", path.join("."))));
        }
        Ok(value_for(&ty, &kind, &outcome))
    })
}

// ---------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------

/// Says `source-cancelled` when Artemis drops a source stream that had not
/// completed or failed.
struct SourceGuard {
    exec: Arc<Execution>,
    over: bool,
}

impl Drop for SourceGuard {
    fn drop(&mut self) {
        if !self.over && !self.exec.ended.load(Ordering::SeqCst) {
            send([
                ("type", "source-cancelled".into()),
                ("id", self.exec.id.clone()),
            ]);
        }
    }
}

/// The source stream of a subscription root field. In Artemis the field's
/// per-event step (`subscription_event`) runs on each event, as a root
/// field's resolver does in graphql-js, so an event is only an empty object.
///
/// Streamed, it follows the kit's `source` actions: `emit` yields an event,
/// `complete` ends the stream and `fail` yields an `Err` item, which is how
/// an Artemis source stream fails. Otherwise it yields one event and stays
/// open.
fn token_object(token: Option<&Value>) -> Value {
    match token {
        Some(token) => Value::object([(TOKEN_KEY, token.clone())]),
        None => Value::object::<&str>([]),
    }
}

fn source(exec: Arc<Execution>) -> impl Stream<Item = Result<Value, Error>> + Send + 'static {
    let actions = exec.source.lock().unwrap().take();
    let streamed = exec.streamed;
    let event_token = exec.event_token.clone();
    let guard = SourceGuard {
        exec,
        over: !streamed,
    };
    futures_util::stream::unfold(
        (guard, actions, event_token, false),
        move |(mut guard, mut actions, event_token, emitted)| async move {
            if !streamed {
                if emitted {
                    return std::future::pending().await;
                }
                let ev = token_object(event_token.as_ref());
                return Some((Ok(ev), (guard, actions, event_token, true)));
            }
            if guard.over {
                return None;
            }
            let action = match actions.as_mut() {
                Some(actions) => actions.next().await,
                None => None,
            };
            match action {
                Some(Action::Emit(token)) => {
                    let ev = token_object(token.as_ref());
                    Some((Ok(ev), (guard, actions, event_token, true)))
                }
                Some(Action::Fail(message)) => {
                    guard.over = true;
                    Some((
                        Err(Error::new(message)),
                        (guard, actions, event_token, true),
                    ))
                }
                Some(Action::Complete) | None => {
                    guard.over = true;
                    drop(guard);
                    None
                }
            }
        },
    )
}

// ---------------------------------------------------------------------------
// Servers
// ---------------------------------------------------------------------------

/// Whether a selection set has a `@defer` or a `@stream`.
fn selections_use_incremental(set: &SelectionSet) -> bool {
    let incremental = |directives: &[Directive]| {
        directives
            .iter()
            .any(|d| matches!(&*d.name.value, "defer" | "stream"))
    };
    set.selections.iter().any(|selection| match selection {
        Selection::Field(field) => {
            incremental(&field.directives)
                || field
                    .selection_set
                    .as_ref()
                    .is_some_and(selections_use_incremental)
        }
        Selection::FragmentSpread(spread) => incremental(&spread.directives),
        Selection::InlineFragment(fragment) => {
            incremental(&fragment.directives) || selections_use_incremental(&fragment.selection_set)
        }
    })
}

/// Whether a document has a `@defer` or a `@stream`. Only a fixture that
/// requires `incremental-defer` or `incremental-stream` does.
fn uses_incremental(document: &str) -> bool {
    artemis_parser::parse_executable(document)
        .document
        .definitions
        .iter()
        .any(|definition| match definition {
            Definition::Operation(operation) => {
                selections_use_incremental(&operation.selection_set)
            }
            Definition::Fragment(fragment) => selections_use_incremental(&fragment.selection_set),
            _ => false,
        })
}

/// A server for `sdl` with the kit's resolver on every field. With
/// `incremental`, its schema also provides `@defer` and `@stream`, which the
/// kit's SDL doesn't declare.
fn build_server(sdl: &str, incremental: bool) -> Result<Server, String> {
    let schema = artemis_core::Schema::from_sdl(sdl).map_err(|e| e.to_string())?;
    let subscription = schema.subscription_type_name().map(str::to_owned);
    let mut builder = Server::builder()
        .sdl(sdl)
        .incremental_delivery(incremental)
        .requirements(Requirements::none());
    for (name, def) in schema.types() {
        if name.starts_with("__") {
            continue;
        }
        match def {
            TypeDef::Scalar(_) if !BUILTIN_SCALARS.contains(&name.as_str()) => {
                builder = builder.scalar(
                    name.clone(),
                    |value| match value.as_object() {
                        Some(o) if o.contains_key(UNREPRESENTABLE) => {
                            Err(Error::new("this scalar cannot represent the value"))
                        }
                        _ => Ok(value.clone()),
                    },
                    |value| Ok(value.clone()),
                );
            }
            TypeDef::Object(object) if Some(name) == subscription.as_ref() => {
                for field in object.fields.keys() {
                    builder = builder
                        .subscription(field.clone(), |ctx| ctx.data_arc::<Execution>().map(source))
                        .subscription_event(field.clone(), |ctx| resolve(&ctx));
                }
            }
            TypeDef::Object(object) => {
                for field in object.fields.keys() {
                    builder = builder.resolver(name.clone(), field.clone(), |ctx| resolve(&ctx));
                }
            }
            _ => {}
        }
    }
    builder.build().map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// The vector areas: parse, validate, schema, introspect
// ---------------------------------------------------------------------------

/// Servers without resolvers, by SDL: what `schema`, `validate` and
/// `introspect` build, the way a service would before serving the schema.
#[derive(Default)]
struct Plain(HashMap<String, Result<Server, String>>);

impl Plain {
    fn get(&mut self, sdl: &str) -> &Result<Server, String> {
        if !self.0.contains_key(sdl) {
            let built = Server::builder()
                .sdl(sdl)
                .requirements(Requirements::none())
                .build()
                .map_err(|e| e.to_string());
            self.0.insert(sdl.to_owned(), built);
        }
        &self.0[sdl]
    }
}

/// Recorded calls of one `coerce` vector.
struct CoerceRun {
    subscribe_raise: bool,
    calls: Mutex<Vec<Value>>,
    source_calls: Mutex<Vec<Value>>,
}

/// Convert a coerced argument [`Value`] to JSON for `calls` / `sourceCalls`.
/// Enum values become strings and non-finite floats become strings
/// (`"Infinity"`, `"-Infinity"`, `"NaN"`).
fn arg_to_json(value: &Value) -> Value {
    match value {
        Value::Float(f) if !f.is_finite() => {
            let text = if f.is_nan() {
                "NaN"
            } else if f.is_sign_negative() {
                "-Infinity"
            } else {
                "Infinity"
            };
            Value::String(text.into())
        }
        Value::Enum(s) => Value::String(s.clone()),
        Value::List(items) => Value::List(items.iter().map(arg_to_json).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), arg_to_json(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn path_to_value(path: &[PathSegment]) -> Value {
    Value::List(
        path.iter()
            .map(|segment| match segment {
                PathSegment::Field(name) => Value::String(name.clone()),
                PathSegment::Index(index) => Value::Int(i64::try_from(*index).unwrap_or(i64::MAX)),
            })
            .collect(),
    )
}

/// What a `coerce` resolver returns by field type: `"ok"` for a leaf, `{}` for
/// an object, and `[{}, {}]` for a list of objects.
fn coerce_value_for(ty: &TypeRef, schema: &artemis_core::Schema) -> Value {
    match ty.nullable_type() {
        TypeRef::List(inner) => {
            let item = coerce_value_for(inner, schema);
            if matches!(item, Value::Object(_)) {
                Value::List(vec![item.clone(), item])
            } else {
                Value::List(vec![item])
            }
        }
        TypeRef::Named(name) => {
            if matches!(schema.type_def(name), Some(TypeDef::Object(_))) {
                Value::object::<&str>([])
            } else {
                Value::String("ok".into())
            }
        }
        TypeRef::NonNull(_) => unreachable!(),
    }
}

/// Servers for the `coerce` area, cached by SDL.
#[derive(Default)]
struct CoerceServers(HashMap<String, Result<Server, String>>);

impl CoerceServers {
    fn get(&mut self, sdl: &str) -> &Result<Server, String> {
        if !self.0.contains_key(sdl) {
            let built = build_coerce_server(sdl);
            self.0.insert(sdl.to_owned(), built);
        }
        &self.0[sdl]
    }
}

fn build_coerce_server(sdl: &str) -> Result<Server, String> {
    let schema = artemis_core::Schema::from_sdl(sdl).map_err(|e| e.to_string())?;
    let subscription = schema.subscription_type_name().map(str::to_owned);
    let mut builder = Server::builder()
        .sdl(sdl)
        .requirements(Requirements::none());
    for (name, def) in schema.types() {
        if name.starts_with("__") {
            continue;
        }
        let TypeDef::Object(object) = def else {
            continue;
        };
        if Some(name) == subscription.as_ref() {
            for (field_name, field_def) in &object.fields {
                let return_val = coerce_value_for(&field_def.ty, &schema);
                let fname = field_name.clone();
                builder = builder
                    .subscription(field_name.clone(), move |ctx| {
                        let run = ctx.data_arc::<CoerceRun>()?;
                        let args = Value::Object(
                            ctx.args()
                                .iter()
                                .map(|(k, v)| (k.clone(), arg_to_json(v)))
                                .collect(),
                        );
                        run.source_calls.lock().unwrap().push(Value::object([
                            ("field", Value::String(fname.clone())),
                            ("arguments", args),
                        ]));
                        if run.subscribe_raise {
                            return Err(Error::new("the source stream can't be established"));
                        }
                        Ok(futures_util::stream::once(std::future::ready(
                            Ok::<_, Error>(Value::object::<&str>([])),
                        )))
                    })
                    .subscription_event(field_name.clone(), move |ctx| {
                        let run = ctx.data_arc::<CoerceRun>()?;
                        let args = Value::Object(
                            ctx.args()
                                .iter()
                                .map(|(k, v)| (k.clone(), arg_to_json(v)))
                                .collect(),
                        );
                        run.calls.lock().unwrap().push(Value::object([
                            ("path", path_to_value(ctx.path())),
                            ("arguments", args),
                        ]));
                        Ok(return_val.clone())
                    });
            }
        } else {
            for (field_name, field_def) in &object.fields {
                let return_val = coerce_value_for(&field_def.ty, &schema);
                builder = builder.resolver(name.clone(), field_name.clone(), move |ctx| {
                    let run = ctx.data_arc::<CoerceRun>()?;
                    let args = Value::Object(
                        ctx.args()
                            .iter()
                            .map(|(k, v)| (k.clone(), arg_to_json(v)))
                            .collect(),
                    );
                    run.calls.lock().unwrap().push(Value::object([
                        ("path", path_to_value(ctx.path())),
                        ("arguments", args),
                    ]));
                    Ok(return_val.clone())
                });
            }
        }
    }
    builder.build().map_err(|e| e.to_string())
}

fn messages(errors: impl IntoIterator<Item = String>) -> Value {
    Value::List(
        errors
            .into_iter()
            .map(|message| Value::object([("message", Value::String(message))]))
            .collect(),
    )
}

/// Whether `source` is a document of the grammar the kit names: an
/// executable document when it names none.
fn parse_ok(source: &str, grammar: &str) -> bool {
    let output = match grammar {
        "" | "executable" => artemis_parser::parse_executable(source),
        "typeSystem" | "typeSystemExtension" => artemis_parser::parse_type_system(source),
        _ => artemis_parser::parse(source),
    };
    if !output.errors.is_empty() {
        return false;
    }
    // Artemis has one type system grammar, which takes extensions too.
    grammar != "typeSystem"
        || !output.document.definitions.iter().any(|definition| {
            matches!(
                definition,
                Definition::SchemaExtension(_)
                    | Definition::TypeExtension(_)
                    | Definition::DirectiveExtension(_)
            )
        })
}

/// Run a future that nothing outside it has to wake.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
}

/// The fields of the `result` for a vector, or `None` if `message` isn't a
/// vector area's request.
fn answer(
    plain: &mut Plain,
    coerce: &mut CoerceServers,
    message: &Value,
) -> Option<Vec<(&'static str, Value)>> {
    Some(match text(message, "type") {
        "parse" => vec![(
            "ok",
            parse_ok(text(message, "source"), text(message, "grammar")).into(),
        )],
        "schema" => match plain.get(text(message, "sdl")) {
            Ok(_) => vec![("valid", true.into())],
            Err(e) => vec![("valid", false.into()), ("errors", messages([e.clone()]))],
        },
        "validate" => {
            let document = text(message, "document");
            let errors: Vec<String> = match plain.get(text(message, "schema")) {
                Ok(server) => {
                    let parsed = artemis_parser::parse_executable(document);
                    if parsed.errors.is_empty() {
                        artemis_core::validation::validate(server.schema(), &parsed.document)
                            .iter()
                            .map(ToString::to_string)
                            .collect()
                    } else {
                        parsed.errors.iter().map(ToString::to_string).collect()
                    }
                }
                // The kit's schemas are valid: not building one is the
                // implementation's failure, not a verdict on the document.
                Err(e) => panic!("the schema did not build: {e}"),
            };
            vec![
                ("valid", errors.is_empty().into()),
                ("errors", messages(errors)),
            ]
        }
        "introspect" => {
            let response = match plain.get(text(message, "sdl")) {
                Ok(server) => {
                    let response = block_on(server.execute(Request::new(text(message, "query"))));
                    json::parse(&response.to_json_string()).unwrap_or(Value::Null)
                }
                // A schema that doesn't build is a request error.
                Err(e) => Value::object([("errors", messages([e.clone()]))]),
            };
            vec![("response", response)]
        }
        "coerce" => answer_coerce(coerce, message),
        _ => return None,
    })
}

enum JsonMapError {
    LoneSurrogate(String),
    RequestError(String),
}

fn parse_json_object(
    raw: &str,
    label: &str,
) -> Result<artemis_core::OrderedMap<String, Value>, JsonMapError> {
    match json::parse(raw) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(JsonMapError::RequestError(format!(
            "{label} must be a JSON object"
        ))),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("surrogate") {
                Err(JsonMapError::LoneSurrogate(msg))
            } else {
                Err(JsonMapError::RequestError(format!(
                    "invalid {label} JSON: {msg}"
                )))
            }
        }
    }
}

fn coerce_error_result(err: JsonMapError) -> Vec<(&'static str, Value)> {
    match err {
        JsonMapError::LoneSurrogate(msg) => {
            vec![(
                "unsupported",
                Value::String(format!("lone surrogate: {msg}")),
            )]
        }
        JsonMapError::RequestError(msg) => vec![
            ("response", Value::object([("errors", messages([msg]))])),
            ("calls", Value::List(Vec::new())),
        ],
    }
}

fn answer_coerce(coerce: &mut CoerceServers, message: &Value) -> Vec<(&'static str, Value)> {
    let server = match coerce.get(text(message, "schema")) {
        Ok(server) => server.clone(),
        Err(e) => panic!("the schema did not build: {e}"),
    };
    let subscribe = member(message, "subscribe").and_then(Value::as_str);
    let variables = match parse_json_object(text(message, "variables"), "variables") {
        Ok(map) => map,
        Err(err) => return coerce_error_result(err),
    };
    let extensions = match member(message, "extensions").and_then(Value::as_str) {
        Some(ext_str) => match parse_json_object(ext_str, "extensions") {
            Ok(map) => Some(map),
            Err(err) => return coerce_error_result(err),
        },
        None => None,
    };

    let run = Arc::new(CoerceRun {
        subscribe_raise: subscribe == Some("raise"),
        calls: Mutex::new(Vec::new()),
        source_calls: Mutex::new(Vec::new()),
    });
    let mut request = Request::new(text(message, "document"))
        .variables(variables)
        .data_arc(Arc::clone(&run));
    if let Some(op_name) = member(message, "operationName").and_then(Value::as_str) {
        request = request.operation_name(op_name);
    }
    if let Some(ext) = extensions {
        request = request.extensions(ext);
    }

    let response = if subscribe.is_some() {
        block_on(async {
            match server.subscribe(request).await {
                Ok(mut stream) => {
                    let first = stream
                        .next()
                        .await
                        .expect("response stream ended without a result");
                    stream.close();
                    first
                }
                Err(resp) => resp,
            }
        })
    } else {
        block_on(server.execute(request))
    };

    let response = json::parse(&response.to_json_string()).unwrap_or(Value::Null);
    let calls = std::mem::take(&mut *run.calls.lock().unwrap());
    let mut out = vec![("response", response), ("calls", Value::List(calls))];
    if subscribe.is_some() {
        let source_calls = std::mem::take(&mut *run.source_calls.lock().unwrap());
        out.push(("sourceCalls", Value::List(source_calls)));
    }
    out
}

/// Answer a vector: its `result`, or `error` if Artemis panicked on it,
/// which the kit records as a crash.
fn answer_vector(
    plain: &mut Plain,
    coerce: &mut CoerceServers,
    id: &Value,
    message: &Value,
) -> bool {
    let answered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        answer(plain, coerce, message)
    }));
    match answered {
        Ok(None) => return false,
        Ok(Some(fields)) => {
            let mut result = vec![("type", "result".into()), ("id", id.clone())];
            result.extend(fields);
            send_line(&Value::object(result).to_json_string());
        }
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("panic");
            send_error(id, message.lines().next().unwrap_or("panic"));
        }
    }
    true
}

/// The `id` of a line the adapter's JSON parser refused. The kit writes
/// `type` and `id` first, before any string that could hold this text.
fn id_of_unreadable(line: &str) -> Option<Value> {
    let rest = &line[line.find("\"id\":")? + 5..];
    let end = rest.find([',', '}'])?;
    json::parse(rest[..end].trim()).ok()
}

// ---------------------------------------------------------------------------
// A single-threaded executor
// ---------------------------------------------------------------------------

struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct Task {
    exec: Arc<Execution>,
    future: Option<Pin<Box<dyn Future<Output = ()>>>>,
    woken: Arc<Flag>,
}

/// Poll every woken task until none is: each unfinished execution is then
/// parked on a channel only the kit can complete.
fn run_until_stalled(tasks: &mut BTreeMap<String, Task>) {
    loop {
        let mut progressed = false;
        for task in tasks.values_mut() {
            let Some(future) = task.future.as_mut() else {
                continue;
            };
            if !task.woken.0.swap(false, Ordering::SeqCst) {
                continue;
            }
            progressed = true;
            let waker = Waker::from(Arc::clone(&task.woken));
            if future
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_ready()
            {
                task.future = None;
            }
        }
        if !progressed {
            return;
        }
    }
}

/// What the client of a response stream sees next.
enum Step {
    Response(Response),
    Finished,
    Cancelled,
}

/// How an `execute` is run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// A query or mutation without `@defer` or `@stream`: one response.
    Single,
    /// A query or mutation with `@defer` or `@stream`: one response, or an
    /// incremental stream.
    Incremental,
    Subscription,
}

/// Run a document with `@defer` or `@stream`. An incremental stream is
/// reported as its initial result (`response`), an `update` for each later
/// result, then `done`. When Artemis acted on no directive the stream holds
/// one complete result, which is the `response` and nothing follows it.
async fn run_incremental(server: Server, request: Request, exec: Arc<Execution>) {
    let ended = || exec.ended.load(Ordering::SeqCst);
    let mut stream = match server.execute_incremental(request).await {
        Ok(stream) => stream,
        // A request error.
        Err(response) => {
            send_response(&exec.id, &response);
            return;
        }
    };
    let Some(initial) = stream.next().await else {
        send([
            ("type", "stream-error".into()),
            ("id", exec.id.clone()),
            (
                "message",
                "the incremental stream ended without a result".into(),
            ),
        ]);
        return;
    };
    if ended() {
        return;
    }
    send_response(&exec.id, &initial);
    if initial.is_last() {
        return;
    }
    while let Some(update) = stream.next().await {
        if ended() {
            return;
        }
        send_result("update", &exec.id, &update);
    }
    if !ended() {
        send([("type", "done".into()), ("id", exec.id.clone())]);
    }
}

/// Run one `execute` to its response, or its response stream to its end,
/// reporting what a client would see.
async fn run(server: Server, request: Request, exec: Arc<Execution>, mode: Mode) {
    match mode {
        Mode::Single => {
            let response = server.execute(request).await;
            if !exec.ended.load(Ordering::SeqCst) {
                send_response(&exec.id, &response);
            }
            return;
        }
        Mode::Incremental => return run_incremental(server, request, exec).await,
        Mode::Subscription => {}
    }
    let mut stream = match server.subscribe(request).await {
        Ok(stream) => stream,
        // Subscribe gave a single result instead of a stream.
        Err(response) => {
            send_response(&exec.id, &response);
            return;
        }
    };
    if !exec.streamed {
        // One event: the response is the result for that event.
        match stream.next().await {
            Some(response) => send_response(&exec.id, &response),
            None => send([
                ("type", "stream-error".into()),
                ("id", exec.id.clone()),
                (
                    "message",
                    "the response stream ended without a result".into(),
                ),
            ]),
        }
        return;
    }
    let mut cancel_rx = exec.cancel_rx.lock().unwrap().take();
    loop {
        let step = poll_fn(|cx| {
            if let Some(rx) = cancel_rx.as_mut()
                && let Poll::Ready(Ok(())) = Pin::new(rx).poll(cx)
            {
                return Poll::Ready(Step::Cancelled);
            }
            match Pin::new(&mut stream).poll_next(cx) {
                Poll::Ready(Some(response)) => Poll::Ready(Step::Response(response)),
                Poll::Ready(None) => Poll::Ready(Step::Finished),
                Poll::Pending => Poll::Pending,
            }
        })
        .await;
        match step {
            Step::Response(response) => {
                if exec.ended.load(Ordering::SeqCst) {
                    return;
                }
                send_response(&exec.id, &response);
            }
            Step::Finished => break,
            // The client cancels by dropping the response stream.
            Step::Cancelled => {
                stream.close();
                break;
            }
        }
    }
    if !exec.ended.load(Ordering::SeqCst) {
        send([("type", "done".into()), ("id", exec.id.clone())]);
    }
}

const CAPABILITIES: [&str; 24] = [
    "idle",
    "invalid-results",
    "uncoercible-results",
    "custom-scalar-results",
    "scalar-results",
    "mutation",
    "subscription",
    "subscription-stream",
    "parent-values",
    "incremental-defer",
    "incremental-stream",
    "parse",
    "parse-sdl",
    "validate",
    "custom-scalar-literals",
    "custom-directives",
    "schema",
    "schema-extensions",
    "introspect",
    "coerce",
    "absent-vs-null",
    "nested-fields",
    "subscription-source",
    "request-extensions",
];

type Tasks = BTreeMap<String, Task>;

/// The execution servers, by SDL and whether they provide `@defer` and
/// `@stream`.
type Servers = HashMap<(String, bool), Server>;

/// Start an `execute`: the task that runs it, not yet polled.
fn start(servers: &mut Servers, id: &Value, message: &Value) -> Result<Task, String> {
    let sdl = text(message, "schema");
    let subscription = text(message, "operationType") == "subscription";
    let mode = if subscription {
        Mode::Subscription
    } else if uses_incremental(text(message, "document")) {
        Mode::Incremental
    } else {
        Mode::Single
    };
    // Only a document that uses the directives gets a schema that provides
    // them: every other fixture runs on the schema as the SDL has it.
    let key = (sdl.to_owned(), mode == Mode::Incremental);
    if !servers.contains_key(&key) {
        servers.insert(key.clone(), build_server(sdl, key.1)?);
    }
    let server = servers[&key].clone();
    let streamed = subscription && member(message, "stream") == Some(&Value::Boolean(true));
    let initial_value = member(message, "initialValue").cloned();
    let parent_values = initial_value.is_some();
    let event_token = member(message, "event").cloned();
    let (source_tx, source) = mpsc::unbounded();
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let exec = Arc::new(Execution {
        id: id.clone(),
        next_call: AtomicI64::new(0),
        applied: AtomicI64::new(0),
        pending: Mutex::new(HashMap::new()),
        ended: AtomicBool::new(false),
        parent_values,
        event_token,
        streamed,
        source: Mutex::new(streamed.then_some(source)),
        source_tx: Mutex::new(streamed.then_some(source_tx)),
        cancel_tx: Mutex::new(streamed.then_some(cancel_tx)),
        cancel_rx: Mutex::new(streamed.then_some(cancel_rx)),
    });
    let mut request = Request::new(text(message, "document")).data_arc(Arc::clone(&exec));
    if let Some(token) = initial_value {
        request = request.root_value(token_object(Some(&token)));
    }
    if let Some(variables) = member(message, "variables").and_then(Value::as_object) {
        request = request.variables(variables.clone());
    }
    Ok(Task {
        exec: Arc::clone(&exec),
        future: Some(Box::pin(run(server, request, exec, mode))),
        woken: Arc::new(Flag(AtomicBool::new(true))),
    })
}

/// Complete a pending call with the kit's outcome.
fn settle(tasks: &Tasks, key: &str, id: &Value, message: &Value) {
    let call = member(message, "call").and_then(Value::as_i64).unwrap_or(0);
    let sender = tasks.get(key).and_then(|task| {
        let sender = task.exec.pending.lock().unwrap().remove(&call);
        if sender.is_some() {
            task.exec.applied.fetch_add(1, Ordering::SeqCst);
        }
        sender
    });
    match sender {
        // The receiver may be gone: Artemis dropped that future.
        Some(tx) => {
            let outcome = member(message, "outcome").cloned().unwrap_or(Value::Null);
            let _ = tx.send(outcome);
        }
        None => send_error(id, format!("no pending call {call}")),
    }
}

/// Pass the kit's next step to the source stream it drives.
fn drive_source(tasks: &Tasks, key: &str, id: &Value, message: &Value) {
    let action = match text(message, "action") {
        "emit" => Some(Action::Emit(member(message, "token").cloned())),
        "complete" => Some(Action::Complete),
        "fail" => Some(Action::Fail(text(message, "message").to_owned())),
        _ => None,
    };
    let tx = tasks
        .get(key)
        .and_then(|task| task.exec.source_tx.lock().unwrap().clone());
    match (action, tx) {
        // The source may be gone: subscribe gave no stream, and the kit's
        // later steps are then ignored.
        (Some(action), Some(tx)) => {
            let _ = tx.unbounded_send(action);
        }
        (None, _) => send_error(id, "unknown source action"),
        (_, None) => send_error(id, "no streamed subscription to drive"),
    }
}

/// Handle one message of the execution area. Returns whether the adapter
/// says `idle` once the engine has stalled.
fn handle(servers: &mut Servers, tasks: &mut Tasks, id: &Value, message: &Value) -> bool {
    let key = id.to_json_string();
    match text(message, "type") {
        "execute" => match start(servers, id, message) {
            Ok(task) => {
                tasks.insert(key, task);
            }
            Err(e) => {
                send_error(id, format!("the adapter couldn't build the schema: {e}"));
                return false;
            }
        },
        "settle" => settle(tasks, &key, id, message),
        "source" => drive_source(tasks, &key, id, message),
        "cancel" => {
            let tx = tasks
                .get(&key)
                .and_then(|task| task.exec.cancel_tx.lock().unwrap().take());
            // The stream may have ended already, or never started.
            if let Some(tx) = tx {
                let _ = tx.send(());
            }
        }
        "end" => {
            if let Some(task) = tasks.remove(&key) {
                task.exec.ended.store(true, Ordering::SeqCst);
            }
            return false;
        }
        other => eprintln!("artemis adapter: unknown message type {other:?}"),
    }
    true
}

fn main() {
    send([
        ("type", "hello".into()),
        ("protocol", Value::Int(1)),
        (
            "name",
            concat!("artemis-server ", env!("CARGO_PKG_VERSION")).into(),
        ),
        (
            "capabilities",
            Value::List(CAPABILITIES.into_iter().map(Value::from).collect()),
        ),
    ]);

    let mut servers = Servers::new();
    let mut plain = Plain::default();
    let mut coerce = CoerceServers::default();
    let mut tasks = Tasks::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let message = match json::parse(&line) {
            Ok(message) => message,
            // Artemis's JSON parser refuses a lone surrogate, which a Rust
            // string can't hold, so the implementation never sees the vector.
            Err(e) => {
                match id_of_unreadable(&line) {
                    Some(id) => send([
                        ("type", "result".into()),
                        ("id", id),
                        ("unsupported", Value::String(format!("lone surrogate: {e}"))),
                    ]),
                    None => eprintln!("artemis adapter: bad message: {e}"),
                }
                continue;
            }
        };
        let id = member(&message, "id").cloned().unwrap_or(Value::Null);
        if answer_vector(&mut plain, &mut coerce, &id, &message) {
            continue;
        }
        let idle = handle(&mut servers, &mut tasks, &id, &message);
        run_until_stalled(&mut tasks);
        if idle {
            send([("type", "idle".into()), ("id", id)]);
        }
    }
}
