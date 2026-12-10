//! Shared fixtures and synthetic workload builders for `artemis-test`'s
//! in-process benchmarks (`overhead` and `overhead_allocs`).

#![allow(dead_code, unreachable_pub)]

use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;
use std::task::{Context, Poll, Waker};
use std::thread;

use artemis_bench::corpora::federation::{EntityMix, PRODUCTS_SDL};
use artemis_core::incremental::{
    CompletedResult, IncrementalParts, IncrementalResult, PendingResult,
};
use artemis_core::{OrderedMap, PathSegment};
use artemis_server::{Error, Response, Server, Value, stream};
use artemis_test::{EntityRepresentation, block_on};

pub const QUERY: &str = "query($n: Int!) { products(n: $n) { sku stock } }";
pub const ERROR_QUERY: &str = "{ fail count }";
pub const INCREMENTAL: &str =
    "{ products(n: 10) @stream(initialCount: 2) { sku } ... @defer { count } }";
pub const INCREMENTAL_LARGE: &str =
    "{ products(n: 200) @stream(initialCount: 2) { sku stock } ... @defer { count } }";
pub const SUBSCRIPTION_QUERY: &str = "subscription($to: Int!) { count(to: $to) }";
pub const ENTITIES_SELECTION: &str = "\
__typename \
... on Product { id sku package } \
... on User { email averageProductsCreatedPerYear } \
... on ProductResearch { study { caseNumber } outcome }";

/// The main server used across execute, subscription and incremental benches.
pub fn server() -> Server {
    Server::builder()
        .sdl(
            "type Query { products(n: Int!): [Product!]! count: Int! fail: Int }
             type Product { sku: String! stock: Int! }
             type Subscription { count(to: Int!): Int! }",
        )
        .incremental_delivery(true)
        .query("products", |ctx| {
            let n: i64 = ctx.arg("n")?;
            Ok(stream::iter((0..n).map(|i| {
                Value::object([
                    ("sku", Value::from(format!("sku-{i}"))),
                    ("stock", Value::from(i)),
                ])
            })))
        })
        .query("count", |_| Ok(10))
        .query("fail", |_| -> artemis_server::Result<Value> {
            Err(Error::new("product missing").with_code("NOT_FOUND"))
        })
        .subscription("count", |ctx| {
            let to: i64 = ctx.arg("to")?;
            Ok(stream::iter(0..to))
        })
        .build()
        .expect("valid server")
}

/// The compatibility-suite `products` federation subgraph from `artemis-bench`.
pub fn federation_server() -> Server {
    Server::builder()
        .sdl(PRODUCTS_SDL)
        .query("product", |_| Ok(Value::Null))
        .query("deprecatedProduct", |_| Ok(Value::Null))
        .resolver("User", "averageProductsCreatedPerYear", |ctx| {
            let obj = ctx.parent_value().as_object();
            let total = obj
                .and_then(|o| o.get("totalProductsCreated"))
                .and_then(Value::as_i64);
            let years = obj
                .and_then(|o| o.get("yearsOfEmployment"))
                .and_then(Value::as_i64);
            Ok(match (total, years) {
                (Some(t), Some(y)) if y != 0 => Value::Int(t / y),
                _ => Value::Null,
            })
        })
        .entity("Product", |_ctx, rep| {
            let mut fields = rep.into_fields();
            if !fields.contains_key("id") {
                let id = fields
                    .get("sku")
                    .and_then(Value::as_str)
                    .map_or_else(String::new, |s| format!("id-{s}"));
                fields.insert("id".to_owned(), Value::String(id));
            }
            Ok(Value::Object(fields))
        })
        .entity("ProductResearch", |_ctx, rep| Ok(rep.into_value()))
        .entity("User", |_ctx, rep| Ok(rep.into_value()))
        .entity("DeprecatedProduct", |_ctx, rep| Ok(rep.into_value()))
        .entity("Inventory", |_ctx, rep| Ok(rep.into_value()))
        .build()
        .expect("valid federation server")
}

/// Build `count` representations of `mix` as [`EntityRepresentation`]s (matching
/// `artemis_bench::corpora::federation::representations`).
#[allow(clippy::cast_possible_wrap)]
pub fn build_reps(count: usize, mix: EntityMix) -> Vec<EntityRepresentation> {
    let mut reps = Vec::with_capacity(count);
    for i in 0..count {
        let kind = match mix {
            EntityMix::SingleType => 0,
            EntityMix::MixedTypes => i % 4,
            EntityMix::Requires => 3,
        };
        let rep = match kind {
            0 => EntityRepresentation::new("Product").field("id", format!("p-{i}")),
            1 => EntityRepresentation::new("Product")
                .field("sku", format!("sku-{i}"))
                .field("package", format!("pkg-{i}")),
            2 => EntityRepresentation::new("ProductResearch").field(
                "study",
                Value::object([("caseNumber", Value::from(format!("c-{i}")))]),
            ),
            _ => EntityRepresentation::new("User")
                .field("email", format!("u{i}@example.com"))
                .field("totalProductsCreated", (100 + i) as i64)
                .field("yearsOfEmployment", (1 + i % 20) as i64),
        };
        reps.push(rep);
    }
    reps
}

/// Build `count` representations of `mix` directly as `Value::List`, as a user
/// calling `Server::execute` by hand would.
#[allow(clippy::cast_possible_wrap)]
pub fn build_rep_values(count: usize, mix: EntityMix) -> Value {
    let mut list = Vec::with_capacity(count);
    for i in 0..count {
        let kind = match mix {
            EntityMix::SingleType => 0,
            EntityMix::MixedTypes => i % 4,
            EntityMix::Requires => 3,
        };
        let v = match kind {
            0 => Value::object([
                ("__typename", Value::from("Product")),
                ("id", Value::from(format!("p-{i}"))),
            ]),
            1 => Value::object([
                ("__typename", Value::from("Product")),
                ("sku", Value::from(format!("sku-{i}"))),
                ("package", Value::from(format!("pkg-{i}"))),
            ]),
            2 => Value::object([
                ("__typename", Value::from("ProductResearch")),
                (
                    "study",
                    Value::object([("caseNumber", Value::from(format!("c-{i}")))]),
                ),
            ]),
            _ => Value::object([
                ("__typename", Value::from("User")),
                ("email", Value::from(format!("u{i}@example.com"))),
                ("totalProductsCreated", Value::Int((100 + i) as i64)),
                ("yearsOfEmployment", Value::Int((1 + i % 20) as i64)),
            ]),
        };
        list.push(v);
    }
    Value::List(list)
}

/// Many deferred groups: 1 initial payload announcing `groups` deferred
/// fragments at `items.<i>`, followed by `groups` payloads each delivering
/// fields + completing its id.
#[allow(clippy::cast_possible_wrap)]
pub fn deferred_payloads(groups: usize) -> Vec<Response> {
    let mut payloads = Vec::with_capacity(groups + 1);
    let initial_items: Vec<Value> = (0..groups)
        .map(|i| Value::object([("id", Value::Int(i as i64))]))
        .collect();
    let pending: Vec<PendingResult> = (0..groups)
        .map(|i| PendingResult {
            id: i.to_string(),
            path: vec![
                PathSegment::Field("items".to_owned()),
                PathSegment::Index(i),
            ],
            label: None,
        })
        .collect();
    let mut init = Response::new(
        Some(Value::object([("items", Value::List(initial_items))])),
        Vec::new(),
    );
    init.incremental = Some(Box::new(IncrementalParts {
        pending,
        incremental: Vec::new(),
        completed: Vec::new(),
        has_next: groups > 0,
    }));
    payloads.push(init);

    for i in 0..groups {
        let mut r = Response::new(None, Vec::new());
        r.incremental = Some(Box::new(IncrementalParts {
            pending: Vec::new(),
            incremental: vec![IncrementalResult::Defer {
                id: i.to_string(),
                data: Value::object([
                    ("name", Value::from(format!("item-{i}"))),
                    (
                        "meta",
                        Value::object([
                            ("stock", Value::Int((i * 3) as i64)),
                            ("active", Value::Boolean(i % 2 == 0)),
                        ]),
                    ),
                ]),
                sub_path: Vec::new(),
                errors: Vec::new(),
            }],
            completed: vec![CompletedResult {
                id: i.to_string(),
                errors: Vec::new(),
            }],
            has_next: i + 1 < groups,
        }));
        payloads.push(r);
    }
    payloads
}

/// Long `@stream` list: 1 initial payload with 2 items, followed by `items`
/// incremental payloads appending 1 item each, completed on the last payload.
#[allow(clippy::cast_possible_wrap)]
pub fn stream_payloads(items: usize) -> Vec<Response> {
    let mut payloads = Vec::with_capacity(items + 1);
    let initial_list = vec![
        Value::object([("sku", Value::from("init-0")), ("stock", Value::Int(0))]),
        Value::object([("sku", Value::from("init-1")), ("stock", Value::Int(1))]),
    ];
    let mut init = Response::new(
        Some(Value::object([("products", Value::List(initial_list))])),
        Vec::new(),
    );
    init.incremental = Some(Box::new(IncrementalParts {
        pending: vec![PendingResult {
            id: "0".to_owned(),
            path: vec![PathSegment::Field("products".to_owned())],
            label: None,
        }],
        incremental: Vec::new(),
        completed: Vec::new(),
        has_next: items > 0,
    }));
    payloads.push(init);

    for i in 0..items {
        let is_last = i + 1 == items;
        let mut r = Response::new(None, Vec::new());
        r.incremental = Some(Box::new(IncrementalParts {
            pending: Vec::new(),
            incremental: vec![IncrementalResult::Stream {
                id: "0".to_owned(),
                items: vec![Value::object([
                    ("sku", Value::from(format!("sku-{i}"))),
                    ("stock", Value::Int(i as i64)),
                ])],
                errors: Vec::new(),
            }],
            completed: if is_last {
                vec![CompletedResult {
                    id: "0".to_owned(),
                    errors: Vec::new(),
                }]
            } else {
                Vec::new()
            },
            has_next: !is_last,
        }));
        payloads.push(r);
    }
    payloads
}

/// Nested `@defer` inside `@defer` (with `subPath`) and `@stream` inside a
/// deferred object: `depth` levels deep, repeated across `branches` branches.
#[allow(clippy::cast_possible_wrap, clippy::too_many_lines)]
pub fn nested_payloads(depth: usize, branches: usize) -> Vec<Response> {
    let mut payloads = Vec::new();
    let mut root_branches = Vec::with_capacity(branches);
    let mut init_pending = Vec::with_capacity(branches);
    let mut next_id = 0usize;

    let mut branch_ids = Vec::with_capacity(branches);
    for b in 0..branches {
        root_branches.push(Value::object([("id", Value::Int(b as i64))]));
        let id = next_id;
        next_id += 1;
        branch_ids.push(id);
        init_pending.push(PendingResult {
            id: id.to_string(),
            path: vec![
                PathSegment::Field("branches".to_owned()),
                PathSegment::Index(b),
            ],
            label: None,
        });
    }

    let mut init = Response::new(
        Some(Value::object([("branches", Value::List(root_branches))])),
        Vec::new(),
    );
    init.incremental = Some(Box::new(IncrementalParts {
        pending: init_pending,
        incremental: Vec::new(),
        completed: Vec::new(),
        has_next: true,
    }));
    payloads.push(init);

    // Grow `depth` levels of nested deferred objects on every branch, announcing
    // the child defer in the same payload that delivers its parent object.
    let mut current_ids = branch_ids;
    for level in 0..depth {
        let mut next_level_ids = Vec::with_capacity(branches);
        let mut pending = Vec::with_capacity(branches);
        let mut incremental = Vec::with_capacity(branches);
        let mut completed = Vec::with_capacity(branches);
        for (b, &id) in current_ids.iter().enumerate() {
            let child_id = next_id;
            next_id += 1;
            next_level_ids.push(child_id);
            let mut child_path = vec![
                PathSegment::Field("branches".to_owned()),
                PathSegment::Index(b),
            ];
            for l in 0..=level {
                child_path.push(PathSegment::Field(format!("lvl{l}")));
            }
            let field_name = format!("lvl{level}");
            let child_obj = if level + 1 == depth {
                Value::object([("items", Value::List(vec![Value::Int(0)]))])
            } else {
                Value::object([("depth", Value::Int(level as i64))])
            };
            if level + 1 == depth {
                child_path.push(PathSegment::Field("items".to_owned()));
            }
            pending.push(PendingResult {
                id: child_id.to_string(),
                path: child_path,
                label: None,
            });
            incremental.push(IncrementalResult::Defer {
                id: id.to_string(),
                data: Value::object([(field_name, child_obj)]),
                sub_path: Vec::new(),
                errors: Vec::new(),
            });
            completed.push(CompletedResult {
                id: id.to_string(),
                errors: Vec::new(),
            });
        }
        let mut r = Response::new(None, Vec::new());
        r.incremental = Some(Box::new(IncrementalParts {
            pending,
            incremental,
            completed,
            has_next: true,
        }));
        payloads.push(r);
        current_ids = next_level_ids;
    }

    // Final leaf stream payloads: 3 items per leaf list, delivered in 3 payloads.
    for step in 0..3 {
        let is_last = step == 2;
        let mut incremental = Vec::with_capacity(branches);
        let mut completed = Vec::new();
        for &id in &current_ids {
            incremental.push(IncrementalResult::Stream {
                id: id.to_string(),
                items: vec![Value::Int(i64::from(step + 1))],
                errors: Vec::new(),
            });
            if is_last {
                completed.push(CompletedResult {
                    id: id.to_string(),
                    errors: Vec::new(),
                });
            }
        }
        let mut r = Response::new(None, Vec::new());
        r.incremental = Some(Box::new(IncrementalParts {
            pending: Vec::new(),
            incremental,
            completed,
            has_next: !is_last,
        }));
        payloads.push(r);
    }

    payloads
}

/// Hand-written manual extraction of `products.<idx>.stock` (direct baseline).
pub fn manual_extract_stock(response: &Response, idx: usize) -> i64 {
    let data = response.data.as_ref().expect("data");
    let Value::Object(root) = data else {
        panic!("root object");
    };
    let Value::List(products) = root.get("products").expect("products") else {
        panic!("products list");
    };
    let Value::Object(item) = &products[idx] else {
        panic!("product object");
    };
    let Value::Int(stock) = item.get("stock").expect("stock") else {
        panic!("stock int");
    };
    *stock
}

/// A future that wakes itself `remaining` times before returning `Ready(42)`.
pub struct SelfWake {
    pub remaining: usize,
}

impl Future for SelfWake {
    type Output = usize;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<usize> {
        if self.remaining == 0 {
            Poll::Ready(42)
        } else {
            self.remaining -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// A background responder thread that immediately wakes every `Waker` sent to
/// it, exercising `block_on`'s `Parked -> Polling` path with no timers.
pub struct CrossThreadWaker {
    tx: Option<mpsc::Sender<Waker>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CrossThreadWaker {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel::<Waker>();
        let handle = thread::spawn(move || {
            while let Ok(waker) = rx.recv() {
                waker.wake();
            }
        });
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    pub fn future(&self) -> impl Future<Output = usize> + '_ {
        let tx = self.tx.as_ref().expect("alive");
        let mut sent = false;
        std::future::poll_fn(move |cx| {
            if sent {
                Poll::Ready(42)
            } else {
                sent = true;
                tx.send(cx.waker().clone()).expect("responder alive");
                Poll::Pending
            }
        })
    }
}

impl Drop for CrossThreadWaker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Deeply nested async futures (boxed recursion to prevent inlining collapse).
pub fn nested_async(depth: usize) -> Pin<Box<dyn Future<Output = usize>>> {
    Box::pin(async move {
        if depth == 0 {
            SelfWake { remaining: 1 }.await
        } else {
            nested_async(depth - 1).await + 1
        }
    })
}

/// Nested `block_on` calls (`depth` frames deep on the same thread).
pub fn nested_block_on(depth: usize) -> usize {
    if depth == 0 {
        block_on(SelfWake { remaining: 1 })
    } else {
        block_on(async move { nested_block_on(depth - 1) + 1 })
    }
}

/// Baseline helper: manual poll loop with a noop waker for self-waking futures.
pub fn manual_poll_loop<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = future.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

/// Baseline helper: build a `Request` with variables directly.
pub fn direct_entities_request(reps: Value) -> artemis_server::Request {
    let mut vars = OrderedMap::with_capacity(1);
    vars.insert("representations".to_owned(), reps);
    artemis_server::Request::new(artemis_bench::corpora::federation::ENTITIES_QUERY).variables(vars)
}
