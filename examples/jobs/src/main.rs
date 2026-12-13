use spelter::Stack;
use spelter_aws::lambda::Build;
use std::process::ExitCode;

fn main() -> ExitCode {
    Stack::new("jobs")
        .program(|cx| async move { jobs::declare(&cx, Build::default()) })
        .main()
}
