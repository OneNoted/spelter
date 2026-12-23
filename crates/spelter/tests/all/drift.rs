use crate::common;
use common::{Cloud, Widget, app, options};
use spelter::{Drift, MemoryState, prelude::*};

#[tokio::test]
async fn repair_replays_deployed_inputs_in_order_and_never_runs_the_new_program() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let owner = app(&cloud, &state, |cx| async move {
        let bucket = cx.add(Widget::new("Bucket").name("data").size(8u32));
        cx.add(Widget::new("Api").name("client").label(&bucket.name));
        cx.action("Once", 0u32, |_: u32| async { Ok(()) });
        Ok(outputs! { name:bucket.name })
    });
    let opts = options();
    owner.deploy(&opts).await.unwrap();
    let snapshot = owner.outputs(&opts).await.unwrap();
    let rows = owner.resources(&opts).await.unwrap();
    let consumer = rows.iter().find(|r| r.id() == "Api").unwrap();
    assert_eq!(consumer.links()[0].pointer, "/props/label");
    cloud.clear_log();
    {
        let mut live = cloud.0.lock().unwrap();
        live.widgets.remove("client");
        live.widgets.get_mut("data").unwrap().size = 6;
    }
    let next = app(&cloud, &state, |_| async {
        Err::<(), _>(spelter::Error::msg("drift must not evaluate the app"))
    });
    let drift = next.drift(&opts).await.unwrap();
    assert_eq!(drift.exit_code(), 2);
    assert_eq!(drift.resources["Api"], Drift::Missing);
    assert_eq!(drift.resources["Bucket"], Drift::Changed);
    assert_eq!(drift.resources["Once"], Drift::Skipped);
    assert!(cloud.log().is_empty());
    assert_eq!(next.resources(&opts).await.unwrap(), rows);
    let repaired = next.repair(&opts).await.unwrap();
    assert_eq!(repaired.exit_code(), 0);
    assert_eq!(cloud.log(), ["update Bucket", "create Api"]);
    assert_eq!(cloud.get("data").unwrap().size, 8);
    assert_eq!(cloud.get("client").unwrap().label, "data");
    assert_eq!(next.outputs(&opts).await.unwrap(), snapshot);
    assert_eq!(next.drift(&opts).await.unwrap().exit_code(), 0);
    assert!(owner.plan(&opts).await.unwrap().is_noop());
}

#[tokio::test]
async fn foreign_objects_are_never_repaired_and_interrupted_repairs_resume_on_deploy() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let app = app(&cloud, &state, |cx| async move {
        cx.add(Widget::new("Main").name("data"));
        Ok(())
    });
    let opts = options();
    app.deploy(&opts).await.unwrap();
    cloud.insert_foreign("data");
    assert_eq!(
        app.drift(&opts).await.unwrap().resources["Main"],
        Drift::Unowned
    );
    assert!(app.repair(&opts).await.is_err());
    assert!(cloud.get("data").unwrap().owner.is_none());
    cloud.0.lock().unwrap().widgets.clear();
    cloud.fail(&["Main"]);
    assert!(app.repair(&opts).await.is_err());
    assert_eq!(app.drift(&opts).await.unwrap().exit_code(), 3);
    cloud.fail(&[]);
    app.deploy(&opts).await.unwrap();
    assert_eq!(app.drift(&opts).await.unwrap().exit_code(), 0);
}

#[derive(Default, Clone)]
struct Network(std::sync::Arc<std::sync::Mutex<(u32, bool)>>);

#[spelter::attrs]
struct NetworkAttrs {
    address: String,
}

#[spelter::resource("Test.Network", attrs=NetworkAttrs, provider=Network)]
struct Endpoint {}

spelter::manages!(Network: Endpoint);

impl spelter::Provider<Endpoint> for Network {
    async fn observe(
        &self,
        _: spelter::Observe<'_, Endpoint>,
    ) -> Result<Option<spelter::Found<NetworkAttrs>>> {
        let (version, exists) = *self.0.lock().unwrap();
        Ok(exists.then(|| {
            let attrs = NetworkAttrs {
                address: format!("net-{version}"),
            };
            let named = spelter::Evidence {
                named_for_instance: true,
                ..spelter::Evidence::default()
            };
            spelter::Found::new(attrs, named)
        }))
    }
    async fn apply(&self, _: spelter::Apply<'_, Endpoint>) -> Result<NetworkAttrs> {
        let mut state = self.0.lock().unwrap();
        state.0 += 1;
        state.1 = true;
        Ok(NetworkAttrs {
            address: format!("net-{}", state.0),
        })
    }
    async fn delete(&self, _: spelter::Delete<'_, Endpoint>) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn recreated_objects_rewire_direct_inputs_and_defer_computed_inputs_to_deploy() {
    for (computed, missing) in [(false, false), (false, true), (true, true)] {
        let network = Network::default();
        let cloud = Cloud::default();
        let app = Stack::new("network")
            .state(MemoryState::new())
            .provide(network.clone())
            .provide(cloud.clone())
            .program(move |cx| async move {
                let endpoint = cx.add(Endpoint::new("Endpoint"));
                let address = if computed {
                    endpoint.address.map(|v| format!("at-{v}"))
                } else {
                    endpoint.address.clone()
                };
                cx.add(Widget::new("Client").name("client").label(address));
                Ok(outputs! {address:endpoint.address})
            });
        let opts = options();
        app.deploy(&opts).await.unwrap();
        let outputs = app.outputs(&opts).await.unwrap();
        network.0.lock().unwrap().1 = false;
        if missing {
            cloud.0.lock().unwrap().widgets.clear();
        }
        let repaired = app.repair(&opts).await;
        assert_eq!(app.outputs(&opts).await.unwrap(), outputs);
        if computed {
            assert!(repaired.unwrap_err().to_string().contains("/props/label"));
            let retry = app.repair(&opts).await.unwrap();
            assert_eq!(retry.resources["Client"], Drift::Interrupted);
            assert!(cloud.get("client").is_none());
            app.deploy(&opts).await.unwrap();
            assert_eq!(cloud.get("client").unwrap().label, "at-net-2");
        } else {
            assert_eq!(repaired.unwrap().exit_code(), 0);
            assert_eq!(cloud.get("client").unwrap().label, "net-2");
        }
        assert!(app.plan(&opts).await.unwrap().is_noop());
    }
}
