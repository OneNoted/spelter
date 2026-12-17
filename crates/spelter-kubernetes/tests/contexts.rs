//! The same application targets two disposable kind clusters at once.
#![cfg(feature = "deploy")]

use std::process::Command;

use spelter::{MemoryState, Options, Result, Stack};
use spelter_kubernetes::{Kubernetes, Namespace};

struct Cluster {
    context: String,
    config: String,
}

impl Cluster {
    fn new(context: &str, config: &str) -> Self {
        let context = std::env::var(context).unwrap();
        assert!(context.starts_with("kind-spelter-"));
        Self {
            context,
            config: std::env::var(config).unwrap(),
        }
    }

    fn client(&self) -> Kubernetes {
        Kubernetes::from_kubeconfig(&self.config, &self.context)
    }

    fn region(&self, ns: &str) -> String {
        let output = Command::new("kubectl")
            .args([
                "--kubeconfig",
                &self.config,
                "--context",
                &self.context,
                "-n",
                ns,
                "get",
                "configmap",
                "settings",
                "--ignore-not-found",
                "-o",
                "jsonpath={.data.region}",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    }
}

#[tokio::test]
#[ignore = "scripts/check kubernetes"]
async fn one_stage_can_reuse_names_but_cannot_retarget_a_review_or_cleanup() -> Result<()> {
    let first = Cluster::new("SPELTER_TEST_CLUSTER", "KUBECONFIG");
    let second = Cluster::new("SPELTER_TEST_PEER", "SPELTER_TEST_PEER_CONFIG");
    assert_ne!(first.context, second.context);
    let state = MemoryState::new();
    let options = Options::stage("test");
    let namespace = format!("multicluster-{}", std::process::id());
    let app = |east: &Cluster, west: &Cluster| {
        let namespace = namespace.clone();
        Stack::new("fleet")
            .provide_as("east", east.client())
            .provide_as("west", west.client())
            .state(state.clone())
            .program(move |cx| {
                let name = namespace.clone();
                async move {
                    for region in ["east", "west"] {
                        let site = cx.scope(region).with_provider::<Kubernetes>(region);
                        let ns = Namespace::dedicated(&site, &name)?;
                        ns.config_map("settings", [("region", region)])?;
                    }
                    Ok(())
                }
            })
    };

    let fleet = app(&first, &second);
    let swapped = app(&second, &first);
    assert!(app(&first, &first).plan(&options).await.is_err());
    let (plan, saved) = fleet.save_plan(&options).await?;
    let a = plan.change("east/settings").unwrap();
    let b = plan.change("west/settings").unwrap();
    assert_eq!(a.target, b.target);
    assert!(a.destination.is_some() && b.destination.is_some());
    assert_ne!(a.destination, b.destination);
    assert!(
        swapped
            .apply_saved(&saved, saved.digest(), false)
            .await
            .is_err()
    );
    assert_eq!(first.region(&namespace), "");
    assert_eq!(second.region(&namespace), "");

    let (_, receipt) = fleet.apply_saved(&saved, saved.digest(), false).await?;
    assert_eq!(receipt.effects.len(), 4);
    assert!(fleet.plan(&options).await?.is_noop());
    assert_eq!(fleet.drift(&options).await?.exit_code(), 0);
    assert!(swapped.plan(&options).await.is_err());
    assert!(swapped.destroy(&options).await.is_err());
    assert_eq!(first.region(&namespace), "east");
    assert_eq!(second.region(&namespace), "west");
    fleet.destroy(&options).await?;
    assert_eq!(first.region(&namespace), "");
    assert_eq!(second.region(&namespace), "");
    Ok(())
}
