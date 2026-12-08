use artemis_axum::ws::GraphQLWs;
use artemis_server::Server;

fn main() {
    let server = Server::builder()
        .sdl("type Query { ok: Boolean! }")
        .query("ok", |_| Ok(true))
        .build()
        .unwrap();

    let _ = GraphQLWs::new(server.clone()).on_connection_init(|_init| 42);
    let _ = GraphQLWs::new(server.clone()).on_connection_init(|_init| Ok(42));
    let _ = GraphQLWs::new(server).on_connection_init(|_init| async move { 42 });
}
