use spelter::prelude::*;
use spelter_kubernetes::Deployment;

async fn greet(_: ()) -> Result<String> {
    Ok("hello".into())
}

fn main() {
    let _ = Deployment::new("worker").handler(greet);
}
