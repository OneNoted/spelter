use spelter::{App, Stack};

fn main() -> App {
    Stack::new("links").program(links::stack)
}
