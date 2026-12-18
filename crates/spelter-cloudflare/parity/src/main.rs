//! The stack: `Calls`, which makes the calls, and `Echo`, which a service
//! binding reaches. Built for WebAssembly, this same `main` is both.

use spelter::{App, Stack};

fn main() -> App {
    Stack::new("worker-parity").program(|cx| async move {
        cx.add(worker_parity::Calls);
        Ok(spelter::Outputs::default())
    })
}
