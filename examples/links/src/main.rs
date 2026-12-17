use links::{Analytics, Cleanup, Gateway, Management, Migration, Redirect};

#[tokio::main]
async fn main() -> spelter::Result<()> {
    spelter_kubernetes::dispatch!(Gateway, Management, Redirect, Analytics, Migration, Cleanup)
        .await
}
