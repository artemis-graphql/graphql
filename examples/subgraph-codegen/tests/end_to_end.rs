//! End-to-end: the codegen-based subgraph's HTTP routes driven in process
//! with `artemis-test`'s `HttpTester` (the request-level equivalence with
//! the hand-written subgraph is in `equivalence.rs`; serving on a real
//! socket is covered by the shared `streaming` transcript).

use artemis_example_subgraph_codegen::{Inventory, USER_HEADER, app};
use artemis_test::ExpectedError;
use artemis_test::http::HttpTester;

#[tokio::test]
async fn serves_queries_mutations_and_entities_over_http() {
    let inventory = Inventory::seeded();
    let http = HttpTester::new(app(&inventory).expect("valid subgraph"));

    let r = http
        .post("{ products(first: 1) { sku updatedAt warehouse { city } } }")
        .send()
        .await;
    r.assert_status(200);
    assert_eq!(
        r.text(),
        r#"{"data":{"products":[{"sku":"apollo-1","updatedAt":"2024-01-01T00:00:00Z","warehouse":{"city":"Houston"}}]}}"#
    );

    let restock = "mutation { restock(sku: \"artemis-2\", quantity: 2) { stock } }";
    http.post(restock)
        .send()
        .await
        .graphql()
        .assert_error(ExpectedError::any().code("UNAUTHENTICATED"));
    let r = http.post(restock).header(USER_HEADER, "ada").send().await;
    assert_eq!(r.text(), r#"{"data":{"restock":{"stock":2}}}"#);

    let before = inventory.product_batches();
    let r = http
        .post("query($r: [_Any!]!) { _entities(representations: $r) { ... on Product { sku stock } } }")
        .variables_json(
            r#"{"r":[{"__typename":"Product","sku":"artemis-2"},{"__typename":"Product","sku":"gemini-7"}]}"#,
        )
        .send()
        .await;
    assert_eq!(
        r.text(),
        r#"{"data":{"_entities":[{"sku":"artemis-2","stock":2},{"sku":"gemini-7","stock":2}]}}"#
    );
    assert_eq!(inventory.product_batches() - before, 1);

    http.post("{ me { id } }")
        .header(USER_HEADER, " ")
        .send()
        .await
        .assert_status(400);
}
