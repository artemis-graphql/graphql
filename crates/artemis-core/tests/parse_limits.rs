//! Tests for default and configurable request parse limits in `artemis-core`.

use std::sync::Arc;

use artemis_core::{
    DEFAULT_MAX_COMMENTS, DEFAULT_MAX_SOURCE_LENGTH, DEFAULT_MAX_TOKENS, DEFAULT_PARSE_OPTIONS,
    DocumentCache, ExecutionRequest, Instrumentation, ParseOptions, Schema, SchemaBuilder, Value,
    execute, execute_incremental, subscribe, subscription,
};

fn build_schema() -> Schema {
    SchemaBuilder::new()
        .add_sdl(
            r"
            type Query {
                a: Int!
                echo(x: [[Int]]): Int!
            }
            type Subscription {
                ticks: Int!
            }
            ",
        )
        .incremental_delivery(true)
        .sync_resolver("Query", "a", |_| Ok(Value::Int(1)))
        .sync_resolver("Query", "echo", |_| Ok(Value::Int(1)))
        .sync_subscription("Subscription", "ticks", |_| {
            Ok(subscription::event_stream(subscription::iter([Ok(
                Value::Int(1),
            )])))
        })
        .build()
        .expect("valid schema")
}

#[tokio::test]
async fn default_request_rejects_unbounded_tokens_comments_source_and_nesting() {
    let schema = build_schema();

    // Verify `ExecutionRequest::new` starts with `DEFAULT_PARSE_OPTIONS`.
    let req = ExecutionRequest::new("{ a }");
    assert_eq!(req.parse_options, DEFAULT_PARSE_OPTIONS);
    assert_eq!(
        DEFAULT_PARSE_OPTIONS.max_source_bytes,
        Some(DEFAULT_MAX_SOURCE_LENGTH)
    );
    assert_eq!(DEFAULT_PARSE_OPTIONS.max_tokens, Some(DEFAULT_MAX_TOKENS));
    assert_eq!(
        DEFAULT_PARSE_OPTIONS.max_comments,
        Some(DEFAULT_MAX_COMMENTS)
    );

    // 1. Token flood: > DEFAULT_MAX_TOKENS tokens at depth 1.
    let mut many_tokens = String::from("{");
    for _ in 0..=DEFAULT_MAX_TOKENS {
        many_tokens.push_str(" a");
    }
    many_tokens.push_str(" }");
    let resp = execute(&schema, ExecutionRequest::new(many_tokens)).await;
    assert!(
        resp.data.is_none() && !resp.errors.is_empty(),
        "expected token-limit request error, got: {resp:?}"
    );
    assert!(
        resp.errors[0].message.contains("tokens"),
        "expected token limit message, got: {:?}",
        resp.errors
    );

    // 2. Comment flood: > DEFAULT_MAX_COMMENTS comments with only 3 tokens.
    let mut many_comments = String::new();
    for _ in 0..=DEFAULT_MAX_COMMENTS {
        many_comments.push_str("#\n");
    }
    many_comments.push_str("{ a }");
    let resp = execute(&schema, ExecutionRequest::new(many_comments)).await;
    assert!(
        resp.data.is_none() && !resp.errors.is_empty(),
        "expected comment-limit request error, got: {resp:?}"
    );
    assert!(
        resp.errors[0].message.contains("comments"),
        "expected comment limit message, got: {:?}",
        resp.errors
    );

    // 3. Oversized source: > DEFAULT_MAX_SOURCE_LENGTH bytes with only 3 tokens.
    let mut huge_source = String::with_capacity(DEFAULT_MAX_SOURCE_LENGTH + 16);
    huge_source.push_str("{ a }");
    huge_source.extend(std::iter::repeat_n(' ', DEFAULT_MAX_SOURCE_LENGTH));
    let resp = execute(&schema, ExecutionRequest::new(huge_source)).await;
    assert!(
        resp.data.is_none() && !resp.errors.is_empty(),
        "expected source-length request error, got: {resp:?}"
    );
    assert!(
        resp.errors[0].message.contains("bytes"),
        "expected source length message, got: {:?}",
        resp.errors
    );

    // 4. Deep input-value nesting: > DEFAULT_PARSE_OPTIONS.max_nesting_depth (256), even at selection depth 1.
    let depth = DEFAULT_PARSE_OPTIONS.max_nesting_depth + 1;
    let deep_value = format!("{{ echo(x: {}1{}) }}", "[".repeat(depth), "]".repeat(depth));
    let resp = execute(&schema, ExecutionRequest::new(deep_value)).await;
    assert!(
        resp.data.is_none() && !resp.errors.is_empty(),
        "expected nesting-limit request error, got: {resp:?}"
    );
}

#[tokio::test]
async fn parse_options_are_enforced_across_all_entry_points_and_configurable() {
    let schema = build_schema();

    let tight = ParseOptions {
        max_tokens: Some(4),
        ..DEFAULT_PARSE_OPTIONS
    };

    // 5 tokens (`{`, `a`, `b`, `:`, `a`, `}` = 6 tokens) rejected by tight limit on `execute`.
    let q = "{ a b: a }";
    let resp = execute(&schema, ExecutionRequest::new(q).parse_options(tight)).await;
    assert!(resp.data.is_none() && !resp.errors.is_empty());
    assert!(resp.errors[0].message.contains("tokens"));

    // Raising the limit allows the same query.
    let ok = execute(
        &schema,
        ExecutionRequest::new(q).parse_options(ParseOptions {
            max_tokens: Some(6),
            ..DEFAULT_PARSE_OPTIONS
        }),
    )
    .await;
    assert!(ok.is_ok(), "{:?}", ok.errors);

    // `subscribe` enforces `parse_options` (uninstrumented path).
    let sub_q = "subscription { ticks }"; // 4 tokens
    let Err(sub_err) = subscribe(
        &schema,
        ExecutionRequest::new(sub_q).parse_options(ParseOptions {
            max_tokens: Some(3),
            ..DEFAULT_PARSE_OPTIONS
        }),
    )
    .await
    else {
        panic!("subscribe must reject query exceeding max_tokens");
    };
    assert!(sub_err.data.is_none() && !sub_err.errors.is_empty());

    // `execute_incremental` enforces `parse_options` (uninstrumented path).
    let inc_q = "{ ... @defer { a } }";
    let Err(inc_err) = execute_incremental(
        &schema,
        ExecutionRequest::new(inc_q).parse_options(ParseOptions {
            max_source_bytes: Some(inc_q.len() - 1),
            ..DEFAULT_PARSE_OPTIONS
        }),
    )
    .await
    else {
        panic!("execute_incremental must reject query exceeding max_source_bytes");
    };
    assert!(inc_err.data.is_none() && !inc_err.errors.is_empty());

    // Disabling default limits via `ParseOptions::default()` allows > DEFAULT_MAX_COMMENTS.
    let mut many_comments = String::new();
    for _ in 0..=DEFAULT_MAX_COMMENTS {
        many_comments.push_str("#\n");
    }
    many_comments.push_str("{ a }");
    let resp = execute(
        &schema,
        ExecutionRequest::new(many_comments).parse_options(ParseOptions::default()),
    )
    .await;
    assert!(resp.is_ok(), "{:?}", resp.errors);
    assert_eq!(resp.data, Some(Value::object([("a", Value::Int(1))])));
}

#[tokio::test]
async fn parse_options_enforce_on_document_cache_miss_and_do_not_run_on_cache_hit() {
    let schema = build_schema();
    let cache = Arc::new(DocumentCache::new());
    let cache_inst: Arc<dyn Instrumentation> = Arc::clone(&cache) as Arc<dyn Instrumentation>;

    // Cache miss with tight `parse_options` rejects the document and does not cache it.
    let tight = ParseOptions {
        max_tokens: Some(2),
        ..DEFAULT_PARSE_OPTIONS
    };
    let miss_err = execute(
        &schema,
        ExecutionRequest::new("{ a }")
            .parse_options(tight)
            .with_instrumentation(Arc::clone(&cache_inst)),
    )
    .await;
    assert!(miss_err.data.is_none() && !miss_err.errors.is_empty());
    assert!(miss_err.errors[0].message.contains("tokens"));
    assert!(cache.peek("{ a }").is_none());

    // Warm the cache under normal limits.
    let warm = execute(
        &schema,
        ExecutionRequest::new("{ a }").with_instrumentation(Arc::clone(&cache_inst)),
    )
    .await;
    assert!(warm.is_ok(), "{:?}", warm.errors);
    assert!(cache.peek("{ a }").is_some());

    // Cache hit bypasses parsing completely: even with `max_tokens: Some(1)` and
    // `max_source_bytes: Some(1)`, the cached AST is served without re-parsing.
    let impossible = ParseOptions {
        max_tokens: Some(1),
        max_source_bytes: Some(1),
        ..DEFAULT_PARSE_OPTIONS
    };
    let hit = execute(
        &schema,
        ExecutionRequest::new("{ a }")
            .parse_options(impossible)
            .with_instrumentation(Arc::clone(&cache_inst)),
    )
    .await;
    assert!(hit.is_ok(), "{:?}", hit.errors);
    assert_eq!(hit.data, Some(Value::object([("a", Value::Int(1))])));
    assert_eq!(cache.stats().hits, 1);

    // Same cache-miss enforcement through `subscribe` and `execute_incremental`.
    let Err(sub_err) = subscribe(
        &schema,
        ExecutionRequest::new("subscription { ticks }")
            .parse_options(tight)
            .with_instrumentation(Arc::clone(&cache_inst)),
    )
    .await
    else {
        panic!("instrumented subscribe must enforce parse_options on cache miss");
    };
    assert!(sub_err.data.is_none() && !sub_err.errors.is_empty());

    let Err(inc_err) = execute_incremental(
        &schema,
        ExecutionRequest::new("{ ... @defer { a } }")
            .parse_options(tight)
            .with_instrumentation(cache_inst),
    )
    .await
    else {
        panic!("instrumented execute_incremental must enforce parse_options on cache miss");
    };
    assert!(inc_err.data.is_none() && !inc_err.errors.is_empty());
}
