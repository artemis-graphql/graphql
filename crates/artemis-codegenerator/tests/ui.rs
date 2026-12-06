//! Compile-fail tests: a resolver missing from an implementation, one
//! with the wrong signature, and a missing resolver trait are compile
//! errors that name the method or trait. They implement the generated
//! code in `tests/snapshots/ui.rs` (and, for subscription streams and
//! event steps and async-list streams, `tests/snapshots/behaviour.rs`).
#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
}
