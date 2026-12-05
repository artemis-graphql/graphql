//! Shared helpers for `artemis-server` integration tests.

#![allow(dead_code, unreachable_pub)]

use artemis_server::{BuildError, DiagnosticCode, Request, Response, Server, Value};

/// Execute `request` on a fresh current-thread runtime.
pub fn run(server: &Server, request: Request) -> Response {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime")
        .block_on(server.execute(request))
}

/// Execute `query` and return the full response as JSON.
pub fn json(server: &Server, query: &str) -> String {
    run(server, Request::new(query)).to_json_string()
}

/// Execute `query`, assert there are no errors, and return `data` as JSON.
pub fn data(server: &Server, request: Request) -> String {
    let response = run(server, request);
    assert!(
        response.errors.is_empty(),
        "unexpected errors: {:#?}",
        response.errors
    );
    response.data.expect("data").to_json_string()
}

/// Build a constant [`Value`] from a GraphQL literal.
pub fn v(src: &str) -> Value {
    let ast = artemis_parser::parse_const_value(src).expect("valid constant value");
    Value::from_const_ast(&ast).expect("constant value")
}

/// The build error of a builder that must fail.
pub fn build_err(builder: artemis_server::ServerBuilder) -> BuildError {
    match builder.build() {
        Ok(_) => panic!("build should fail"),
        Err(e) => e,
    }
}

/// `(code, coordinate)` pairs of a build error, for exact assertions.
pub fn problems(err: &BuildError) -> Vec<(DiagnosticCode, Option<String>)> {
    err.diagnostics
        .iter()
        .map(|d| (d.code, d.coordinate.clone()))
        .collect()
}

/// The message of the single diagnostic with `code`.
pub fn message(err: &BuildError, code: DiagnosticCode) -> String {
    let found: Vec<_> = err.with_code(code).collect();
    assert_eq!(found.len(), 1, "expected one {code}: {err}");
    found[0].message.clone()
}
