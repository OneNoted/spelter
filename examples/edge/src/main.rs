use spelter::{App, Stack};

fn main() -> App {
    Stack::new("edge-notes")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(edge_notes::stack)
}
