use spelter::{App, Stack};

fn main() -> App {
    Stack::new("jobs").program(jobs::stack)
}
