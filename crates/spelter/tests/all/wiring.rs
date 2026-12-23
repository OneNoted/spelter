use spelter::{Bindings, Data, Grant, Hidden, Host, Result, Scope, Secret, connect};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Runtime;
impl Host for Runtime {
    type Env = AtomicUsize;
    type Allow = ();
}

struct Client;
impl Bindings<Runtime> for Client {
    type Wiring = Secret<u32>;
    fn grant(_: &Scope) -> Result<Grant<Runtime, Self::Wiring>> {
        unreachable!()
    }
    async fn connect(_: Self::Wiring, opened: &AtomicUsize) -> Result<Self> {
        opened.fetch_add(1, Ordering::SeqCst);
        Ok(Client)
    }
}

#[derive(Bindings)]
struct Inner {
    client: Client,
}

#[derive(Bindings)]
struct Application {
    first: Client,
    bundle: (Inner, ()),
}

fn secret(value: impl Into<spelter::serde_json::Value>) -> Data {
    Data::Leaf(Hidden::new(value.into()))
}

#[tokio::test]
async fn a_wrong_secret_type_does_not_print_the_value() {
    let bad = "synthetic-secret-canary";
    let env = AtomicUsize::new(0);
    let wiring = [("client".into(), secret(bad))].into();
    let error = connect::<Runtime, Inner>(wiring, &env).await.err().unwrap();
    assert!(!format!("{error} {error:?}").contains(bad));
    assert!(error.to_string().contains("client"));
    assert_eq!(env.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn unknown_or_missing_nested_fields_stop_before_opening_any_client() -> Result<()> {
    let env = AtomicUsize::new(0);
    let wiring = || {
        spelter::Wired::from([
            ("first".into(), secret(2)),
            ("bundle.0.client".into(), secret(3)),
        ])
    };
    for field in [
        "extra",
        "bundle.0.old",
        "bundle.1.unused",
        "bundle.2",
        "bundle.0.client",
    ] {
        let mut bad = wiring();
        if field == "bundle.0.client" {
            bad.remove(field);
        } else {
            bad.insert(field.into(), secret("synthetic-secret-canary"));
        }
        let error = connect::<Runtime, Application>(bad, &env)
            .await
            .err()
            .expect("bad wiring was accepted");
        assert!(error.to_string().contains(field), "{error}");
        assert!(!error.to_string().contains("synthetic-secret-canary"));
        assert_eq!(env.load(Ordering::SeqCst), 0);
    }
    let app = connect::<Runtime, Application>(wiring(), &env).await?;
    let _ = (app.first, app.bundle.0.client);
    assert_eq!(env.load(Ordering::SeqCst), 2);
    Ok(())
}
