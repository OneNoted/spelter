#[path = "../common/mod.rs"]
mod common;

use common::Widget;
use spelter::prelude::*;

fn main() {
    let token = Secret::new("hunter2".to_string());
    let _ = Widget::new("Main").label(interpolate!("Bearer {}", token));
}
