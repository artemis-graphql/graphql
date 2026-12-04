//! Deterministic allocation-counting harness for `artemis-core`.
//!
//! Reports per-phase allocation counts and bytes across schema building,
//! document validation, field collection, query execution (sync, async,
//! introspection, instrumentation on/off), and JSON serialization.
//!
//! Run with:
//! `cargo bench -p artemis-core --bench allocs`

use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Arc;

use artemis_bench::alloc::{CountingAllocator, measure_allocs, print_alloc_table};
use artemis_bench::corpora::graphql;
use artemis_core::{
    ExecutionRequest, FieldTimingInstrumentation, Instrumentation, OrderedMap, Schema,
    SchemaBuilder, Value, collect_fields, execute_document, validate,
};
use artemis_parser::{Definition, parse};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

fn build_list_schema(list_len: usize) -> Schema {
    let items: Vec<Value> = (0..i64::try_from(list_len).unwrap())
        .map(|i| {
            Value::object([
                ("id", Value::Int(i)),
                ("title", Value::String(format!("Item {i}"))),
                ("score", Value::Int(i * 10)),
                ("active", Value::Boolean(i % 2 == 0)),
            ])
        })
        .collect();
    let items_arc = Arc::new(items);

    SchemaBuilder::new()
        .add_sdl(
            r"
            type Query { items: [Item!]! }
            type Item { id: Int! title: String! score: Int! active: Boolean! }
            ",
        )
        .sync_resolver("Query", "items", move |_| {
            Ok(Value::List((*items_arc).clone()))
        })
        .build()
        .expect("valid list schema")
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let medium_sdl = graphql::medium_sdl();
    let medium_schema = Schema::from_sdl(&medium_sdl).expect("valid medium schema");
    let list_schema = build_list_schema(100);

    let intro_doc = parse(graphql::INTROSPECTION_QUERY).into_result().unwrap();
    let list_doc = parse("{ items { id title score active } }")
        .into_result()
        .unwrap();

    let mut rows = Vec::new();

    let (_, r) =
        measure_allocs(|| black_box(Schema::from_sdl(black_box(graphql::SMALL_SDL)).unwrap()));
    rows.push(("schema_build small_sdl", 1, r));

    let (_, r) = measure_allocs(|| black_box(Schema::from_sdl(black_box(&medium_sdl)).unwrap()));
    rows.push(("schema_build medium_sdl", 1, r));

    let (_, r) =
        measure_allocs(|| black_box(validate(black_box(&medium_schema), black_box(&intro_doc))));
    rows.push(("validate introspection_query", 1, r));

    let (_, r) =
        measure_allocs(|| black_box(validate(black_box(&list_schema), black_box(&list_doc))));
    rows.push(("validate list_query", 1, r));

    let empty_frags = HashMap::new();
    let empty_vars = OrderedMap::new();
    let Definition::Operation(ref op) = list_doc.definitions[0] else {
        panic!("expected op");
    };
    let (_, r) = measure_allocs(|| {
        black_box(collect_fields(
            &list_schema,
            &empty_frags,
            &empty_vars,
            list_schema.query_type(),
            &[&op.selection_set],
        ))
    });
    rows.push(("collect_fields root", 1, r));

    let req = ExecutionRequest::new("").validate(false);
    // 1 root field + 100 * 4 item fields = 401 resolved fields
    let (list_resp, r) = measure_allocs(|| {
        rt.block_on(async { black_box(execute_document(&list_schema, &list_doc, &req).await) })
    });
    rows.push(("execute list_100 sync (401 fields)", 401, r));

    let (intro_resp, r) = measure_allocs(|| {
        rt.block_on(async { black_box(execute_document(&medium_schema, &intro_doc, &req).await) })
    });
    rows.push(("execute introspection (medium_sdl)", 1, r));

    let inst_req = ExecutionRequest::new("")
        .validate(false)
        .with_instrumentation(
            Arc::new(FieldTimingInstrumentation::new(false)) as Arc<dyn Instrumentation>
        );
    let (_, r) = measure_allocs(|| {
        rt.block_on(async { black_box(execute_document(&list_schema, &list_doc, &inst_req).await) })
    });
    rows.push(("execute list_100 inst_on (401 fields)", 401, r));

    let (_, r) = measure_allocs(|| black_box(list_resp.to_json_string()));
    rows.push(("serialize list_100 response", 1, r));

    let (_, r) = measure_allocs(|| black_box(intro_resp.to_json_string()));
    rows.push(("serialize introspection response", 1, r));

    println!("\n=== artemis-core deterministic allocation report ===");
    print_alloc_table(&rows);
}
