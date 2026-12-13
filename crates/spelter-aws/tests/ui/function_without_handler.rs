//! A function that was never given a handler.

use spelter::prelude::*;
use spelter_aws::lambda;

fn main() {
    let _ = Stack::new("app").program(|cx| async move {
        cx.add(lambda::Function::new("Api").url(true));
        Ok(())
    });
}
