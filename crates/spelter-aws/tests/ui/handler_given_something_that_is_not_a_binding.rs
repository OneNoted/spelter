//! A handler whose first parameter is an ordinary struct: nothing says
//! what the function may touch, so it cannot be declared.

use spelter::prelude::*;
use spelter_aws::lambda;

struct Settings {
    greeting: String,
}

async fn serve(settings: &Settings, _request: lambda::Request) -> Result<String, lambda::Error> {
    Ok(settings.greeting.clone())
}

fn main() {
    let _ = Stack::new("app").program(|cx| async move {
        cx.add(lambda::Function::new("Api").handler(serve));
        Ok(())
    });
}
