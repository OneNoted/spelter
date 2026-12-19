use spelter::{App, Stack};

fn main() -> App {
    Stack::new("notes")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(notes::stack)
}
