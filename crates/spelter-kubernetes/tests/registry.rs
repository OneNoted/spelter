//! Delivery to a private, disposable TLS registry (see scripts/check kubernetes).
#![cfg(feature = "deploy")]

use spelter::{MemoryState, Options, Result, Stack};
use spelter_kubernetes::{Kubernetes, RustImage};

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn publish_an_immutable_manifest_and_confirm_the_digest() -> Result<()> {
    let context = std::env::var("SPELTER_TEST_CLUSTER").expect("scripts/check kubernetes");
    assert!(context.starts_with("kind-spelter-"));
    let repo = std::env::var("SPELTER_TEST_REPOSITORY").expect("disposable test registry");
    assert!(repo.starts_with("127.0.0.1:") && repo.ends_with("/spelter/test"));
    let opts = Options::stage("registry");
    let app = Stack::new("delivery")
        .provide(Kubernetes::context(context))
        .state(MemoryState::new())
        .program(move |cx| {
            let repo = repo.clone();
            async move {
                RustImage::new("links")
                    .package("links")
                    .no_default_features()
                    .repository(repo)
                    .build(&cx)?;
                Ok(())
            }
        });
    let (_, saved) = app.save_plan(&opts).await?;
    let graph = saved.graph()?;
    let image = &graph.nodes["links-image"];
    let digest = &image.artifacts["image"];
    assert!(digest.starts_with("sha256:"));
    assert!(image.target.as_ref().unwrap().ends_with(digest));
    let (_, receipt) = app.apply_saved(&saved, saved.digest(), false).await?;
    assert_eq!(receipt.effects.len(), 1);
    assert_eq!(app.drift(&opts).await?.exit_code(), 0);
    assert!(app.plan(&opts).await?.is_noop());
    app.destroy(&opts).await?;
    Ok(())
}
