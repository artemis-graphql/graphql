//! Compile-fail tests for `artemis-axum`'s unified hook registration API:
//! unannotated closures still infer parameter types, non-`Send` futures still
//! pinpoint the value held across `.await`, and invalid return types report a
//! clear diagnostic.

#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
    #[cfg(feature = "ws")]
    t.compile_fail("tests/ui_ws/*.rs");
}
