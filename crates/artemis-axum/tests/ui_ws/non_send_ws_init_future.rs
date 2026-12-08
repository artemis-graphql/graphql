use std::rc::Rc;

use artemis_axum::ws::{ConnectionData, GraphQLWs};
use artemis_server::Server;

fn main() {
    let server = Server::builder()
        .sdl("type Query { ok: Boolean! }")
        .query("ok", |_| Ok(true))
        .build()
        .unwrap();

    let _ = GraphQLWs::new(server).on_connection_init(|_init| async move {
        let rc = Rc::new(1);
        std::future::ready(()).await;
        let _ = *rc;
        Ok(ConnectionData::new())
    });
}
