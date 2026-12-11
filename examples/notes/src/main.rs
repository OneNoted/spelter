//! The stack. Run it with `cargo run -p notes -- deploy`.
//!
//! This same binary is what Lambda runs: deploying builds it for Linux and
//! uploads it, and inside Lambda it serves the `Api` function instead of
//! the command line.

use std::process::ExitCode;

use spelter::prelude::*;
use spelter_aws::Aws;

fn main() -> ExitCode {
    Stack::new("notes")
        .providers(Aws::from_env())
        .program(|cx| async move {
            let api = cx.add(notes::api());
            let bucket = cx.add(notes::Notes);
            Ok(outputs! { url: api.url, bucket: bucket.name })
        })
        .main()
}
