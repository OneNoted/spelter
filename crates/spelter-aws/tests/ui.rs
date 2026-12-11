//! Programs that must not compile, and the errors they must produce.
//!
//! These are the guarantees spelter makes through types. Each file under
//! `tests/ui` is a mistake; its `.stderr` is what the compiler says about
//! it. Regenerate the expectations after a compiler upgrade with
//! `TRYBUILD=overwrite cargo test -p spelter-aws --test ui`, and read the diff.

#[test]
fn mistakes_are_compile_errors() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}
