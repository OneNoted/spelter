use spelter::prelude::*;

fn main() -> App {
    Stack::new("front-alone").program(|cx| async move {
        cx.add(both_clouds::Front);
        Ok(outputs! {})
    })
}
