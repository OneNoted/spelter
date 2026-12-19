//! The stack. Run it with `cargo run -p notes -- deploy`.
//!
//! This same binary is what Lambda runs: deploying builds it for Linux and
//! uploads it, and inside Lambda it serves the `Api` function instead of
//! the command line.

use spelter::{App, Stack};

fn main() -> App {
    Stack::new("notes")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(notes::stack)
}
