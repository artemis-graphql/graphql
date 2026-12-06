//! The server both harnesses measure: a small product catalogue, one
//! query with arguments and a list, and one incremental query.

use artemis_server::{Server, Value, stream};

pub(crate) const QUERY: &str = "query($n: Int!) { products(n: $n) { sku stock } }";
pub(crate) const INCREMENTAL: &str =
    "{ products(n: 10) @stream(initialCount: 2) { sku } ... @defer { count } }";

pub(crate) fn server() -> Server {
    Server::builder()
        .sdl(
            "type Query { products(n: Int!): [Product!]! count: Int! }
             type Product { sku: String! stock: Int! }",
        )
        .incremental_delivery(true)
        .list_stream("Query", "products", |ctx| {
            let n: i64 = ctx.arg("n")?;
            Ok(stream::iter((0..n).map(|i| {
                Value::object([
                    ("sku", Value::from(format!("sku-{i}"))),
                    ("stock", Value::from(i)),
                ])
            })))
        })
        .query("count", |_| Ok(10))
        .build()
        .expect("valid server")
}
