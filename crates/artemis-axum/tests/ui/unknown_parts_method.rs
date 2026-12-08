use artemis_axum::GraphQL;
use artemis_server::Server;

fn main() {
    let server = Server::builder()
        .sdl("type Query { ok: Boolean! }")
        .query("ok", |_| Ok(true))
        .build()
        .unwrap();

    let _ = GraphQL::new(server.clone()).context(|parts, request| {
        parts.does_not_exist();
        Ok(request)
    });
    let _ = GraphQL::new(server).context(|parts, request| async move {
        parts.does_not_exist();
        Ok(request)
    });
}
