#![deny(warnings)]

use spelter::Bindings;

#[allow(dead_code)]
#[derive(Bindings)]
pub struct Nothing {}

#[test]
fn a_struct_without_fields_derives_bindings_without_a_warning() {
    let _ = Nothing {};
}
