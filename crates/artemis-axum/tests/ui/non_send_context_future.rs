use std::rc::Rc;

use artemis_axum::GraphQL;
use artemis_server::Server;

fn main() {
    let server = Server::builder()
        .sdl("type Query { ok: Boolean! }")
        .query("ok", |_| Ok(true))
        .build()
        .unwrap();

    let _ = GraphQL::new(server).context(|_parts, request| async move {
        let rc = Rc::new(1);
        std::future::ready(()).await;
        let _ = *rc;
        Ok(request)
    });
}
