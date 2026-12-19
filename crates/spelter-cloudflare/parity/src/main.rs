use spelter::{App, Stack};

fn main() -> App {
    Stack::new("worker-parity")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(|cx| async move {
            cx.add(worker_parity::Calls);
            Ok(spelter::Outputs::default())
        })
}
