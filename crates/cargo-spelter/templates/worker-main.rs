use spelter::{App, Stack};

fn main() -> App {
    Stack::new("__APP__").program(__LIB__::stack)
}
