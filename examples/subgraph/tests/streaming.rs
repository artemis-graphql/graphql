//! The `stockChanged` subscription over both transports, on a loopback
//! socket: what a client sees, absolutely (the macro and codegen examples
//! compare their own transcripts with this one).

#[path = "support/streaming.rs"]
mod streaming;

use streaming::transcript;

#[tokio::test]
async fn subscriptions_over_sse_and_websocket() {
    let t = transcript(artemis_example_subgraph::server).await;
    let expected = [
        // A request error over SSE: 200, one `next` with the error, `complete`.
        "200 OK text/event-stream; charset=utf-8",
        "event: next\ndata: {\"errors\":[{\"message\":\"ID cannot represent a non-string and non-integer value\",\"locations\":[{\"line\":1,\"column\":34}]}]}\n\n",
        "event: complete\ndata:\n\n",
        // Incremental delivery: the initial payload (the first streamed
        // item, the deferred fragment pending), then each later item of the
        // async list in a payload of its own as the resolver's stream
        // yields it (the second beside the deferred fragment), then the
        // stream's end; as multipart/mixed parts, then as SSE.
        "200 OK multipart/mixed; boundary=\"-\"",
        "\r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n{\"data\":{\"product\":{\"sku\":\"apollo-1\"},\"products\":[{\"sku\":\"apollo-1\"}]},\"pending\":[{\"id\":\"0\",\"path\":[\"products\"]},{\"id\":\"1\",\"path\":[\"product\"],\"label\":\"where\"}],\"hasNext\":true}\r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n{\"incremental\":[{\"id\":\"0\",\"items\":[{\"sku\":\"artemis-1\"}]}],\"hasNext\":true}\r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n{\"incremental\":[{\"id\":\"1\",\"data\":{\"warehouse\":{\"city\":\"Houston\"}}},{\"id\":\"0\",\"items\":[{\"sku\":\"artemis-2\"}]}],\"completed\":[{\"id\":\"1\"}],\"hasNext\":true}\r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n{\"completed\":[{\"id\":\"0\"}],\"hasNext\":false}\r\n-----\r\n",
        "200 OK text/event-stream; charset=utf-8",
        "event: next\ndata: {\"data\":{\"product\":{\"sku\":\"apollo-1\"},\"products\":[{\"sku\":\"apollo-1\"}]},\"pending\":[{\"id\":\"0\",\"path\":[\"products\"]},{\"id\":\"1\",\"path\":[\"product\"],\"label\":\"where\"}],\"hasNext\":true}\n\n",
        "event: next\ndata: {\"incremental\":[{\"id\":\"0\",\"items\":[{\"sku\":\"artemis-1\"}]}],\"hasNext\":true}\n\n",
        "event: next\ndata: {\"incremental\":[{\"id\":\"1\",\"data\":{\"warehouse\":{\"city\":\"Houston\"}}},{\"id\":\"0\",\"items\":[{\"sku\":\"artemis-2\"}]}],\"completed\":[{\"id\":\"1\"}],\"hasNext\":true}\n\n",
        "event: next\ndata: {\"completed\":[{\"id\":\"0\"}],\"hasNext\":false}\n\n",
        "event: complete\ndata:\n\n",
        "200 OK text/event-stream; charset=utf-8",
        r#"{"type":"connection_ack"}"#,
        r#"{"data":{"restock":{"sku":"artemis-2","stock":5}}}"#,
        r#"{"data":{"restock":{"sku":"apollo-1","stock":5}}}"#,
        "",
        "event: next\ndata: {\"data\":{\"stockChanged\":{\"sku\":\"artemis-2\",\"name\":\"Space Launch System\",\"stock\":5,\"warehouse\":{\"city\":\"Cape Canaveral\"}}}}\n\n",
        "event: next\ndata: {\"data\":{\"stockChanged\":{\"sku\":\"apollo-1\",\"name\":\"Lunar Module\",\"stock\":5,\"warehouse\":{\"city\":\"Houston\"}}}}\n\n",
        r#"{"id":"a","type":"next","payload":{"data":{"stockChanged":{"sku":"apollo-1","name":"Lunar Module","stock":5}}}}"#,
        r#"{"id":"b","type":"complete"}"#,
        r#"{"id":"b","type":"next","payload":{"data":{"me":{"id":"ada"}}}}"#,
        "",
        "close 1001 Server shutting down",
    ];
    for (i, (got, want)) in t.iter().zip(expected).enumerate() {
        if want.is_empty() {
            continue; // checked below
        }
        assert_eq!(got, want, "line {i}");
    }
    assert_eq!(t.len(), expected.len(), "{t:#?}");
    // The unknown SKU's restock: a mapped domain error, no event.
    assert!(t[15].contains("NOT_FOUND"), "{}", t[15]);
    // The ill-typed subscription over WebSocket: an `error` message.
    assert_eq!(
        t[21],
        r#"{"id":"c","type":"error","payload":[{"message":"ID cannot represent a non-string and non-integer value","locations":[{"line":1,"column":34}]}]}"#
    );
}

/// Regression: `serve`'s graceful shutdown waited forever for an open
/// `stockChanged` event stream (a subscription never ends by itself); the
/// shared `Shutdown` now ends it with `complete`, and the server stops.
#[tokio::test]
async fn shutdown_ends_open_event_streams() {
    let side = streaming::Booted::boot(artemis_example_subgraph::server).await;
    let sse = side.sse(streaming::STOCK_CHANGED).await;
    side.wait_subscribers(1).await;
    let inventory = std::sync::Arc::clone(&side.inventory);
    side.stop().await;
    assert_eq!(sse.rest().await, ["event: complete\ndata:\n\n"]);
    assert_eq!(inventory.subscribers(), 0);
}

/// The same subscription in process, without a socket: `artemis-test`
/// drives the response stream directly (nothing is ready until a restock
/// publishes) and over an in-memory `graphql-transport-ws` connection.
#[tokio::test]
async fn stock_changes_in_process() {
    use artemis_axum::ws::GraphQLWs;
    use artemis_example_subgraph::{Inventory, Viewer, server, viewer_from_init};
    use artemis_test::ws::WsClient;
    use artemis_test::{ExpectedError, Tester};

    let inventory = Inventory::seeded();
    let server = server(&inventory).unwrap();
    let tester = Tester::new(server.clone());
    let restock = |sku: &str, quantity: i64| {
        tester
            .query("mutation($sku: ID!, $q: Int!) { restock(sku: $sku, quantity: $q) { stock } }")
            .variable("sku", sku)
            .variable("q", quantity)
            .data(Viewer {
                id: artemis_server::Id::from("ada"),
            })
    };

    let mut events = tester
        .query(r#"subscription { stockChanged(sku: "apollo-1") { sku stock } }"#)
        .subscribe()
        .await
        .unwrap();
    events.assert_nothing_ready();
    restock("gemini-7", 1).execute().await.assert_ok();
    restock("apollo-1", 4).execute().await.assert_ok();
    // Only apollo-1's change (3 + 4) reaches the filtered subscription.
    events
        .next()
        .await
        .unwrap()
        .assert_data(r#"{"stockChanged":{"sku":"apollo-1","stock":7}}"#);
    events.assert_nothing_ready();
    events.close();
    assert_eq!(inventory.subscribers(), 0);

    // An ill-typed subscription is a request error, as over SSE.
    tester
        .query("subscription { stockChanged(sku: true) { sku } }")
        .subscribe()
        .await
        .unwrap_err()
        .assert_request_error()
        .assert_error(ExpectedError::message_containing("ID cannot represent"));

    // Over WebSocket, with the caller from `connection_init`.
    let ws = GraphQLWs::new(server).on_connection_init(viewer_from_init);
    let mut client = WsClient::connect(&ws);
    assert_eq!(
        client.init(Some(r#"{"x-user-id":"ada"}"#)).await,
        r#"{"type":"connection_ack"}"#
    );
    client.subscribe("me", "{ me { id } }");
    client.collect_for("me").await.unwrap()[0].assert_data(r#"{"me":{"id":"ada"}}"#);
    client.subscribe(
        "s",
        r#"subscription { stockChanged(sku: "apollo-1") { stock } }"#,
    );
    while inventory.subscribers() == 0 {
        tokio::task::yield_now().await;
    }
    restock("apollo-1", 1).execute().await.assert_ok();
    client
        .next_for("s")
        .await
        .unwrap()
        .unwrap()
        .assert_data(r#"{"stockChanged":{"stock":8}}"#);
    client.complete("s");
    client.close().await;
}
