use artemis_server::Server;

struct NotGraphQL;

fn main() {
    let _ = Server::builder()
        .sdl("type Query { a: Int b: Int c: Int }")
        .query("a", |_ctx| Ok(NotGraphQL))
        .query("b", |_ctx| 42)
        .query("c", |_ctx| async move { 42 });
}
