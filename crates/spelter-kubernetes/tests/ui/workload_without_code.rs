// A workload with neither a handler nor an image has nothing to run.
use spelter::prelude::*;
use spelter_kubernetes::{Deployment, Namespace};

async fn stack(cx: Scope) -> Result<Outputs> {
    let ns = Namespace::stage(&cx)?;
    ns.add(Deployment::new("web").port(8080));
    Ok(outputs! {})
}

fn main() {
    let _ = stack;
}
