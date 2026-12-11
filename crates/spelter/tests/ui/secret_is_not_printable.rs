//! A secret cannot be formatted into text by accident.

use spelter::prelude::*;

fn main() {
    let token = Secret::new("hunter2".to_string());
    println!("the token is {token}");
}
