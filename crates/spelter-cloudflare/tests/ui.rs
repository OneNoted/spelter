#[test]
fn compile_errors() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/ui/*.rs");
    // https://github.com/dtolnay/trybuild/blob/1.0.127/src/cargo.rs#L188
    // Without one that passes it only checks, which misses an error in a const of a generic function.
    cases.pass("tests/ui/built/empty.rs");
}
