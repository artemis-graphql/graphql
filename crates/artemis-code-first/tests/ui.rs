//! Compile-fail tests for `artemis-code-first` macro diagnostics.
#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
}
