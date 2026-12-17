//! The stack. Deploy it with `cargo spelter deploy`.
//!
//! This same binary is what every pod runs: deploying builds it for Linux
//! into an image, and inside a pod it runs the workload that the pod is.

use spelter::{App, Stack};

fn main() -> App {
    Stack::new("links").program(links::stack)
}
