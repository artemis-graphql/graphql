use artemis_axum::ws::{ConnectionData, GraphQLWs};
use artemis_server::Server;

fn main() {
    let server = Server::builder()
        .sdl("type Query { ok: Boolean! }")
        .query("ok", |_| Ok(true))
        .build()
        .unwrap();

    let _ = GraphQLWs::new(server.clone()).on_connection_init(|init| {
        init.does_not_exist();
        Ok(ConnectionData::new())
    });
    let _ = GraphQLWs::new(server).on_connection_init(|init| async move {
        init.does_not_exist();
        Ok(ConnectionData::new())
    });
}
