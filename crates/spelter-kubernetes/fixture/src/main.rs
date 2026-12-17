use kubernetes_fixture::{Consumer, Idle, Probe};

#[tokio::main]
async fn main() -> spelter::Result<()> {
    spelter_kubernetes::dispatch!(Consumer, Idle, Probe).await
}
