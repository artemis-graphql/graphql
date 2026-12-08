//! Compile-fail tests for `ServerBuilder`'s unified closure registration API:
//! unannotated `|ctx|` closures still infer `Ctx<'_>`, non-`Send` futures still
//! pinpoint the value held across `.await`, and invalid return types report a
//! clear diagnostic.

#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
}
