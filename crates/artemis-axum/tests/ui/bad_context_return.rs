use artemis_axum::GraphQL;
use artemis_server::Server;

fn main() {
    let server = Server::builder()
        .sdl("type Query { ok: Boolean! }")
        .query("ok", |_| Ok(true))
        .build()
        .unwrap();

    let _ = GraphQL::new(server.clone()).context(|_parts, _req| 42);
    let _ = GraphQL::new(server.clone()).context(|_parts, _req| Ok(42));
    let _ = GraphQL::new(server).context(|_parts, _req| async move { 42 });
}
