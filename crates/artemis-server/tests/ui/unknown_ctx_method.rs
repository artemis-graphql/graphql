use artemis_server::Server;

fn main() {
    let _ = Server::builder()
        .sdl("type Query { a: Int b: Int }")
        .query("a", |ctx| ctx.does_not_exist())
        .query("b", |ctx| {
            let _ = ctx.does_not_exist();
            async move { Ok(1) }
        });
}
