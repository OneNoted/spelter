//! A function that was never given a handler.

use spelter::prelude::*;
use spelter_aws::{Aws, lambda};

fn main() {
    let _ = Stack::new("app")
        .providers(Aws::from_env())
        .program(|cx| async move {
            cx.add(lambda::Function::new("Api").url(true));
            Ok(())
        });
}
