use kubernetes_fixture::{Consumer, Idle};

#[tokio::main]
async fn main() -> spelter::Result<()> {
    spelter_kubernetes::dispatch!(Consumer, Idle).await
}
