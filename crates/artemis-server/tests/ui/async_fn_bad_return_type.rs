use artemis_server::{Ctx, Error, Server};

struct NotGraphQL;

async fn bad_item(_ctx: &Ctx<'_>) -> Result<NotGraphQL, Error> {
    Ok(NotGraphQL)
}

async fn missing_result(_ctx: &Ctx<'_>) -> i32 {
    42
}

async fn not_a_stream(_ctx: &Ctx<'_>) -> Result<i32, Error> {
    Ok(42)
}

async fn by_value_ctx(_ctx: Ctx<'_>) -> Result<i32, Error> {
    Ok(42)
}

fn main() {
    let _ = Server::builder()
        .sdl(
            "type Query { a: Int b: Int c: Int }
             type Subscription { ticks: Int! }",
        )
        .query_async_fn("a", bad_item)
        .query_async_fn("b", missing_result)
        .query_async_fn("c", by_value_ctx)
        .subscription_async_fn("ticks", not_a_stream);
}
