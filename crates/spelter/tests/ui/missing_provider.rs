//! A resource declared on a stack that was never given its provider.

#[path = "../common/mod.rs"]
mod common;

use common::Widget;
use spelter::prelude::*;

fn main() {
    let _ = Stack::new("app").program(|cx| async move {
        cx.add(Widget::new("Main"));
        Ok(())
    });
}
