use spelter::prelude::*;
use spelter_kubernetes::Deployment;

async fn work(_: ()) -> Result<()> {
    Ok(())
}

fn main() {
    let _ = Deployment::new("worker").handler(work).command(["sh", "-c", "true"]);
}
