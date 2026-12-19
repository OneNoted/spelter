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
