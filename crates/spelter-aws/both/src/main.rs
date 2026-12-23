use spelter::{App, Stack};

fn main() -> App {
    Stack::new("both-clouds")
        .state_passphrase_env("STATE_PASSPHRASE")
        .program(both_clouds::stack)
}
