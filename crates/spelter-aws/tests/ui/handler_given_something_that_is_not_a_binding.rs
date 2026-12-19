use spelter::prelude::*;
use spelter_aws::lambda;

struct Settings {
    greeting: String,
}

async fn serve(settings: &Settings, _request: lambda::Request) -> spelter::Result<String> {
    Ok(settings.greeting.clone())
}

fn main() {
    let _ = Stack::new("app").program(|cx| async move {
        cx.add(lambda::Function::new("Api").handler(serve));
        Ok(())
    });
}
