mod common;
use spelter::prelude::*;
use spelter::{
    Apply, Delete, Forecast, Found, Given, Grant, Host, MemoryState, Observe, Options, Planning,
    Provider, Resource,
};

#[derive(Default, Clone)]
struct Platform;
spelter::manages!(Platform: Probe);

#[spelter::attrs]
struct Published {
    name: String,
}

#[spelter::resource("Test.Probe",attrs=Published,provider=Platform)]
struct Probe {
    #[prop(required)]
    revision: u32,
}

impl Host for Probe {
    type Env = ();
    type Allow = String;
}

const CANARY: &str = "private-wiring-canary";

impl Provider<Probe> for Platform {
    async fn observe(&self, request: Observe<'_, Probe>) -> Result<Option<Found<Published>>> {
        let recorded = spelter::Evidence {
            recorded: spelter::AsRecorded::Same,
            ..spelter::Evidence::default()
        };
        Ok(request
            .attrs
            .cloned()
            .map(|attrs| Found::new(attrs, recorded)))
    }
    async fn apply(&self, request: Apply<'_, Probe>) -> Result<Published> {
        if request.props.revision == 2 {
            let previous = request.prior.unwrap().given.values().next().unwrap();
            assert!(previous.wiring.as_plain().is_none());
            assert_eq!(
                previous.allow.as_plain().unwrap(),
                spelter::serde_json::json!(["1"])
            );
        }
        Ok(Published {
            name: "public".into(),
        })
    }
    async fn delete(&self, _: Delete<'_, Probe>) -> Result<()> {
        Ok(())
    }
    async fn plan(&self, request: Planning<'_, Probe>) -> Result<Forecast<Probe>> {
        let grants = request.given();
        let debug = format!("{request:?}");
        assert!(debug.contains("grants"));
        assert!(!debug.contains(CANARY));
        let grant = grants.values().next().unwrap();
        assert!(grant.wiring.as_plain().is_none());
        let revision = request.props.unwrap().revision;
        assert_eq!(
            grant.allow.as_plain().unwrap(),
            spelter::serde_json::json!([revision.to_string()])
        );
        if revision > 1 {
            let previous = request.prior.unwrap().given.values().next().unwrap();
            assert!(previous.wiring.as_plain().is_none());
            assert_eq!(
                previous.allow.as_plain().unwrap(),
                spelter::serde_json::json!(["1"])
            );
        }
        if revision == 3 {
            return Err(spelter::Error::invalid("refused revision"));
        }
        Ok(request.forecast().note("checked grants"))
    }
}

#[tokio::test]
async fn planning_can_compare_grants_without_reading_secrets() -> Result<()> {
    let state = MemoryState::new();
    let options = Options::stage("test");
    let app = |revision: u32| {
        common::keyed("probe")
            .state(state.clone())
            .program(move |cx| async move {
                let mut probe = Probe::new("Check", revision);
                let grant =
                    Grant::<Probe, Secret<String>>::new("probe", Secret::new(CANARY.to_owned()))
                        .allow(revision.to_string());
                probe.declaration_mut().bind(Given::grant(&cx, grant)?);
                cx.add(probe);
                Ok(())
            })
    };
    app(1).deploy(&options).await?;
    let plan = app(2).plan(&options).await?;
    assert!(plan.to_string().contains("checked grants"));
    assert!(!format!("{plan} {plan:?}").contains(CANARY));
    let error = app(3).plan(&options).await.unwrap_err();
    assert!(error.to_string().contains("refused revision"));
    assert!(!format!("{error} {error:?}").contains(CANARY));
    app(2).deploy(&options).await?;
    Ok(())
}
