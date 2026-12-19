//! The stack. `cargo spelter dev` runs both Workers in local Wrangler;
//! `cargo spelter deploy` creates the namespaces and the queue and uploads
//! the Workers. Built for WebAssembly, this same `main` is both Workers.

use spelter::{App, Stack};

fn main() -> App {
    Stack::new("edge-notes")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(edge_notes::stack)
}
