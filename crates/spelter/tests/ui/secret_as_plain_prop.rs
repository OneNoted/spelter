//! A secret passed where a prop holds an ordinary value. Such a prop would
//! be shown in plans and written to state, so it must not accept one.

#[path = "../common/mod.rs"]
mod common;

use common::Widget;
use spelter::prelude::*;

fn main() {
    let token = Secret::new("hunter2".to_string());
    let _ = Widget::new("Main").label(token);
}
