use spelter::{App, MemoryState, Stack, outputs};

use __CRATE__::{Client, Project};

fn main() -> App {
    Stack::new("example")
        .provide_as("sandbox", Client::default())
        .state(MemoryState::new())
        .program(|cx| async move {
            let client = cx.with_provider::<Client>("sandbox");
            let site = client.add(Project::new("Site", "site").title("Website"));
            Ok(outputs! { title: site.title })
        })
}
