//! Tests for `ServerBuilder::max_depth` and the default stack-safety depth
//! guard at the `artemis-server` layer.

use std::fmt::Write as _;

use artemis_core::MaxDepthInstrumentation;
use artemis_server::{DEFAULT_MAX_DEPTH, Request, Server, Value, stream};

const STACK_2MIB: usize = 2 * 1024 * 1024;

fn on_2mib_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(STACK_2MIB)
        .spawn(f)
        .expect("spawn 2 MiB thread")
        .join()
        .expect("thread must not panic or overflow")
}

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime")
        .block_on(fut)
}

fn build_server(
    configure: impl FnOnce(artemis_server::ServerBuilder) -> artemis_server::ServerBuilder,
) -> Server {
    let sdl = r"
        type Query { kid: Node }
        type Subscription { kid: Node }
        type Node { a: Int! kid: Node }
    ";
    let node_val = || Value::object([("a", Value::Int(1))]);
    let b = Server::builder()
        .sdl(sdl)
        .incremental_delivery(true)
        .query("kid", move |_| Ok(node_val()))
        .resolver("Node", "kid", move |_| Ok(node_val()))
        .subscription("kid", move |_| Ok(stream::iter([node_val()])));
    configure(b).build().expect("valid server")
}

fn plain_nested(prefix: &str, depth: usize, leaf: &str) -> String {
    let mut s = String::from(prefix);
    s.push_str("{ ");
    for _ in 0..depth.saturating_sub(1) {
        s.push_str("kid { ");
    }
    s.push_str(leaf);
    for _ in 0..depth.saturating_sub(1) {
        s.push_str(" }");
    }
    s.push_str(" }");
    s
}

fn fragment_chain(prefix: &str, chain_len: usize, leaf: &str) -> String {
    let mut s = format!("{prefix}{{ kid {{ ...F0 }} }}\n");
    for i in 0..chain_len - 1 {
        let _ = writeln!(s, "fragment F{i} on Node {{ kid {{ ...F{} }} }}", i + 1);
    }
    let last = chain_len - 1;
    let _ = writeln!(s, "fragment F{last} on Node {{ {leaf} }}");
    s
}

#[test]
fn server_enforces_default_max_depth_across_all_entry_points_on_2mib_stack() {
    on_2mib_stack(|| {
        let server = build_server(|b| b);
        assert_eq!(server.max_depth(), Some(DEFAULT_MAX_DEPTH));

        // Plain deep query.
        let r = block_on(server.execute(Request::new(plain_nested("", 150, "a"))));
        assert!(r.data.is_none());
        assert_eq!(
            r.errors[0].message,
            format!("Query depth 150 exceeds maximum allowed depth of {DEFAULT_MAX_DEPTH}.")
        );

        // 1,000-fragment chain.
        let r = block_on(server.execute(Request::new(fragment_chain("", 1_000, "a"))));
        assert!(r.data.is_none());
        assert_eq!(
            r.errors[0].message,
            format!("Query depth 1001 exceeds maximum allowed depth of {DEFAULT_MAX_DEPTH}.")
        );

        // Deep `@defer` query.
        let Err(r) = block_on(server.execute_incremental(Request::new(plain_nested(
            "",
            150,
            "... @defer { a }",
        )))) else {
            panic!("expected request error");
        };
        assert!(r.data.is_none());
        assert_eq!(
            r.errors[0].message,
            format!("Query depth 150 exceeds maximum allowed depth of {DEFAULT_MAX_DEPTH}.")
        );

        // Deep subscription.
        let Err(r) =
            block_on(server.subscribe(Request::new(plain_nested("subscription ", 150, "a"))))
        else {
            panic!("expected request error");
        };
        assert!(r.data.is_none());
        assert_eq!(
            r.errors[0].message,
            format!("Query depth 150 exceeds maximum allowed depth of {DEFAULT_MAX_DEPTH}.")
        );
    });
}

#[test]
fn server_builder_max_depth_configuration_and_coexistence() {
    on_2mib_stack(|| {
        // Custom tighter limit.
        let tight = build_server(|b| b.max_depth(Some(3)));
        assert_eq!(tight.max_depth(), Some(3));
        assert!(block_on(tight.execute(Request::new(plain_nested("", 3, "a")))).is_ok());
        let r = block_on(tight.execute(Request::new(plain_nested("", 4, "a"))));
        assert!(r.data.is_none());
        assert_eq!(
            r.errors[0].message,
            "Query depth 4 exceeds maximum allowed depth of 3."
        );

        // Disabled built-in limit allows depth > DEFAULT_MAX_DEPTH.
        let unlimited = build_server(|b| b.max_depth(None));
        assert_eq!(unlimited.max_depth(), None);
        assert!(block_on(unlimited.execute(Request::new(plain_nested("", 60, "a")))).is_ok());

        // Coexistence with `MaxDepthInstrumentation`: stricter limit wins.
        let with_strict_inst = build_server(|b| b.instrumentation(MaxDepthInstrumentation::new(3)));
        let r = block_on(with_strict_inst.execute(Request::new(plain_nested("", 60, "a"))));
        assert!(r.data.is_none());
        assert_eq!(r.errors.len(), 1);
        assert_eq!(
            r.errors[0].message,
            "Query depth 60 exceeds maximum allowed depth of 3."
        );

        let with_loose_inst = build_server(|b| b.instrumentation(MaxDepthInstrumentation::new(80)));
        let r = block_on(with_loose_inst.execute(Request::new(plain_nested("", 60, "a"))));
        assert!(r.data.is_none());
        assert_eq!(
            r.errors[0].message,
            format!("Query depth 60 exceeds maximum allowed depth of {DEFAULT_MAX_DEPTH}.")
        );

        let with_loose_and_opt_out = build_server(|b| {
            b.max_depth(None)
                .instrumentation(MaxDepthInstrumentation::new(80))
        });
        assert!(
            block_on(with_loose_and_opt_out.execute(Request::new(plain_nested("", 60, "a"))))
                .is_ok()
        );
    });
}
