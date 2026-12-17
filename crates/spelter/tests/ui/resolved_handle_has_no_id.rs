//! A capability names a declared type, and which resource that is gets
//! decided when the program has finished. Until then its handle has no ID
//! to put in a name, another ID or a message.

#[path = "../common/mod.rs"]
mod common;

use common::Widget;
use spelter::prelude::*;

declare! {
    Inventory: Widget = Widget::new("Inventory");
}

fn named(cx: &Scope) -> String {
    cx.resolve::<Inventory>().id().to_owned()
}

fn main() {
    let _ = named;
}
