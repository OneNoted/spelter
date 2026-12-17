use spelter::{App, Stack};

fn main() -> App {
    Stack::new("fixture").program(kubernetes_fixture::stack)
}
