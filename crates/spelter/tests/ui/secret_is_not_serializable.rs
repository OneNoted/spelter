use spelter::prelude::*;

fn main() {
    let token = Secret::new("hunter2".to_string());
    let _ = spelter::serde_json::to_string(&token);
}
