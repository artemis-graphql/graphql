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
    assert!(t[7].contains("NOT_FOUND"), "{}", t[7]);
    // The ill-typed subscription over WebSocket: an `error` message.
    assert_eq!(
        t[13],
        r#"{"id":"c","type":"error","payload":[{"message":"ID cannot represent a non-string and non-integer value","locations":[{"line":1,"column":34}]}]}"#
    );
}
