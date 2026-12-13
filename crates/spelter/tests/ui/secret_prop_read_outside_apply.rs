//! A provider that reaches for a secret while deleting. Secrets are handed
//! over only while applying; state does not hold them, so there is none to
//! read here.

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
