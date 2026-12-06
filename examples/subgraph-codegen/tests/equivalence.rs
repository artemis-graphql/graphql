//! The codegen-based subgraph against the hand-written one: every request of
//! the hand-written example's end-to-end suite (queries with dataloaders
//! and the custom scalar, mutations with context and mapped errors,
//! `_service`, `_entities`, invalid requests) gets the same response from
//! both servers — data, errors, extensions and paths — and causes the same
//! dataloader batches; and the `stockChanged` subscription gives the same
//! transcript over SSE and WebSocket.

use std::sync::Arc;

#[path = "../../subgraph/tests/support/streaming.rs"]
mod streaming;

use artemis_core::OrderedMap;
use artemis_example_subgraph::{Inventory, USER_HEADER, Viewer};
use artemis_server::{Request, Server, Value};

struct Case {
    name: &'static str,
    query: &'static str,
    variables: &'static str,
    viewer: Option<&'static str>,
}

const fn case(name: &'static str, query: &'static str, variables: &'static str) -> Case {
    Case {
        name,
        query,
        variables,
        viewer: None,
    }
}

const fn as_viewer(mut c: Case) -> Case {
    c.viewer = Some("ada");
    c
}

const RESTOCK: &str =
    "mutation($sku: ID!, $q: Int!) { restock(sku: $sku, quantity: $q) { sku stock } }";
const ENTITIES: &str = "query($r: [_Any!]!) { _entities(representations: $r) { ... on Product { sku name warehouse { city } } } }";

fn cases() -> Vec<Case> {
    vec![
        case(
            "products with dataloader and scalar",
            "{ products { sku name stock updatedAt warehouse { code city } } }",
            "{}",
        ),
        case("first", "{ products(first: 2) { sku } }", "{}"),
        case("first: null", "{ products(first: null) { sku } }", "{}"),
        case(
            "scalar input",
            "query($s: DateTime) { products(updatedSince: $s) { sku } }",
            r#"{"s":"2024-01-03T00:00:00Z"}"#,
        ),
        case(
            "scalar literal",
            r#"{ products(updatedSince: "2024-01-02T00:00:00Z") { sku updatedAt } }"#,
            "{}",
        ),
        case(
            "invalid scalar input",
            "query($s: DateTime) { products(updatedSince: $s) { sku } }",
            r#"{"s":"yesterday"}"#,
        ),
        case(
            "product by sku",
            "query($sku: ID!) { product(sku: $sku) { name warehouse { city } } }",
            r#"{"sku":"artemis-1"}"#,
        ),
        case(
            "unknown product",
            r#"{ product(sku: "nope") { name } }"#,
            "{}",
        ),
        case(
            "aliases share the loader",
            r#"{ a: product(sku: "apollo-1") { sku } b: product(sku: "gemini-7") { sku } c: product(sku: "apollo-1") { name } }"#,
            "{}",
        ),
        case("me without viewer", "{ me { id } }", "{}"),
        as_viewer(case("me", "{ me { id } }", "{}")),
        case(
            "restock without viewer",
            RESTOCK,
            r#"{"sku":"artemis-2","q":5}"#,
        ),
        as_viewer(case("restock", RESTOCK, r#"{"sku":"artemis-2","q":5}"#)),
        as_viewer(case(
            "after restock",
            r#"{ me { id } product(sku: "artemis-2") { stock } }"#,
            "{}",
        )),
        as_viewer(case(
            "restock unknown sku",
            RESTOCK,
            r#"{"sku":"nope","q":1}"#,
        )),
        as_viewer(case(
            "restock invalid quantity",
            RESTOCK,
            r#"{"sku":"apollo-1","q":0}"#,
        )),
        case("missing required argument", "{ product { sku } }", "{}"),
        case("_service", "{ _service { sdl } }", "{}"),
        case(
            "subscription through execute",
            "subscription { stockChanged { sku } }",
            "{}",
        ),
        case(
            "_entities",
            ENTITIES,
            r#"{"r":[{"__typename":"Product","sku":"gemini-7"},{"__typename":"Product","sku":"missing"},{"__typename":"Product","sku":"apollo-1"}]}"#,
        ),
        case(
            "_entities without key",
            "query($r: [_Any!]!) { _entities(representations: $r) { ... on Product { sku } } }",
            r#"{"r":[{"__typename":"Product"}]}"#,
        ),
        case(
            "_entities with a non-string key",
            "query($r: [_Any!]!) { _entities(representations: $r) { ... on Product { sku } } }",
            r#"{"r":[{"__typename":"Product","sku":7},{"__typename":"Product","sku":"apollo-1"}]}"#,
        ),
        case(
            "_entities and product share one batch",
            r#"query($r: [_Any!]!) { product(sku: "artemis-1") { sku } _entities(representations: $r) { ... on Product { sku } } }"#,
            r#"{"r":[{"__typename":"Product","sku":"artemis-1"},{"__typename":"Product","sku":"gemini-7"}]}"#,
        ),
    ]
}

struct Side {
    server: Server,
    inventory: Arc<Inventory>,
}

impl Side {
    fn hand_written() -> Self {
        let inventory = Inventory::seeded();
        Self {
            server: artemis_example_subgraph::server(&inventory).expect("hand-written server"),
            inventory,
        }
    }

    fn codegen() -> Self {
        let inventory = Inventory::seeded();
        Self {
            server: artemis_example_subgraph_codegen::server(&inventory).expect("codegen server"),
            inventory,
        }
    }

    async fn run(&self, c: &Case) -> (String, usize, usize) {
        let (pb, wb) = (
            self.inventory.product_batches(),
            self.inventory.warehouse_batches(),
        );
        let variables = match artemis_core::json::parse(c.variables).expect("variables JSON") {
            Value::Object(map) => map,
            _ => OrderedMap::new(),
        };
        let mut request = Request::new(c.query).variables(variables);
        if let Some(id) = c.viewer {
            request = request.data(Viewer { id: id.to_owned() });
        }
        let response = self.server.execute(request).await;
        (
            response.to_json_string(),
            self.inventory.product_batches() - pb,
            self.inventory.warehouse_batches() - wb,
        )
    }
}

#[tokio::test]
async fn codegen_subgraph_answers_like_the_hand_written_one() {
    let hand = Side::hand_written();
    let codegen = Side::codegen();
    for c in cases() {
        let expected = hand.run(&c).await;
        let actual = codegen.run(&c).await;
        assert_eq!(actual, expected, "case {:?}", c.name);
    }
}

#[tokio::test]
async fn spot_checks() {
    // A few absolute answers, so the equivalence above is not vacuous.
    let side = Side::codegen();
    let run = |q: &'static str, v: &'static str, viewer: bool| {
        let c = Case {
            name: q,
            query: q,
            variables: v,
            viewer: viewer.then_some("ada"),
        };
        let side = &side;
        async move { side.run(&c).await }
    };
    let (body, products, warehouses) = run(
        "{ products { sku updatedAt warehouse { code city } } }",
        "{}",
        false,
    )
    .await;
    assert!(
        body.starts_with(r#"{"data":{"products":[{"sku":"apollo-1","updatedAt":"2024-01-01T00:00:00Z","warehouse":{"code":"HOU","city":"Houston"}}"#),
        "{body}"
    );
    assert_eq!((products, warehouses), (0, 1));
    let (body, ..) = run(RESTOCK, r#"{"sku":"artemis-2","q":5}"#, false).await;
    assert!(body.contains(r#""code":"UNAUTHENTICATED""#), "{body}");
    let (body, ..) = run(RESTOCK, r#"{"sku":"nope","q":1}"#, true).await;
    assert!(
        body.contains(r#""message":"no product with SKU \"nope\"""#) && body.contains("NOT_FOUND"),
        "{body}"
    );
    let (body, products, _) = run(
        ENTITIES,
        r#"{"r":[{"__typename":"Product","sku":"gemini-7"},{"__typename":"Product","sku":"missing"}]}"#,
        false,
    )
    .await;
    assert_eq!(
        body,
        r#"{"data":{"_entities":[{"sku":"gemini-7","name":"Gemini Capsule","warehouse":{"city":"Houston"}},null]}}"#
    );
    assert_eq!(products, 1);
    let (body, ..) = run("{ _service { sdl } }", "{}", false).await;
    assert!(
        body.contains(r#"type Product @key(fields: \"sku\")"#),
        "{body}"
    );
    assert!(USER_HEADER.starts_with("x-"));
}

/// The `stockChanged` subscription over both transports (SSE and
/// WebSocket, on loopback, driven by `restock` over HTTP): every byte
/// a client sees is the same as from the hand-written subgraph.
#[tokio::test]
async fn subscriptions_answer_like_the_hand_written_one() {
    let expected = streaming::transcript(artemis_example_subgraph::server).await;
    let actual = streaming::transcript(artemis_example_subgraph_codegen::server).await;
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 22, "{actual:#?}");
}
