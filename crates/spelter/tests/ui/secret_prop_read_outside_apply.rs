#[path = "../common/mod.rs"]
mod common;

use common::Widget;
use spelter::Delete;

fn peek(request: Delete<'_, Widget>) -> bool {
    request.props.token.is_some()
}

fn main() {
    let _ = peek;
}
