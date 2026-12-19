use spelter::{App, Stack};
use spelter_kubernetes::Namespace;

fn main() -> App {
    Stack::new("settings").program(|cx| async move {
        let title = std::env::var("PAGE_TITLE")?;
        Namespace::existing(&cx, "publishing").config_map("page", [("title", title)])?;
        Ok(())
    })
}
