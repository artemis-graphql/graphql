use std::rc::Rc;

use artemis_server::Server;

fn main() {
    let _ = Server::builder()
        .sdl("type Query { a: Int b(x: Int!): Int }")
        .query("a", |_ctx| async move {
            let rc = Rc::new(1);
            std::future::ready(()).await;
            Ok(*rc)
        })
        .query("b", |ctx| {
            let x: i32 = ctx.arg("x")?;
            Ok(async move {
                let rc = Rc::new(x);
                std::future::ready(()).await;
                Ok(*rc)
            })
        });
}
