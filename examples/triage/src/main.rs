use spelter::{App, Stack};

fn main() -> App {
    Stack::new("triage").program(triage::stack)
}
