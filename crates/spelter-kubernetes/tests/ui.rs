//! Workloads that must not compile, and the errors they must produce.
//! Regenerate the expectations after a compiler upgrade with
//! `TRYBUILD=overwrite cargo test -p spelter-kubernetes --test ui`, and
//! read the diff.

#[test]
fn mistakes_are_compile_errors() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}
