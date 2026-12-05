//! Run the codegen-based inventory subgraph on `127.0.0.1:$PORT` (default
//! 4003).

use artemis_example_subgraph_codegen::{Inventory, serve};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(4003);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!(
        "inventory subgraph (codegen) listening on http://{}/graphql",
        listener.local_addr()?
    );
    serve(listener, Inventory::seeded(), async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}
