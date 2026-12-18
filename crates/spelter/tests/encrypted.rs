mod common;
use common::{Cloud, Widget, options};
use spelter::{App, Apply, Delete, Found, LocalState, Observe, Provider, StateStore, prelude::*};
use std::fs;
use std::path::Path;

#[derive(Default, Clone)]
struct Generator;

#[spelter::attrs]
struct Generated {
    label: String,
    password: Secret,
}

#[spelter::resource("Test.Password", attrs=Generated, provider=Generator)]
struct Password {
    label: String,
    #[prop(immutable)]
    version: Option<String>,
}

spelter::manages!(Generator: Password);

const VALUE: &str = "generated-value-for-this-test";
impl Provider<Password> for Generator {
    fn observation(&self) -> spelter::Observation {
        spelter::Observation::StateOnly
    }

    async fn observe(&self, _: Observe<'_, Password>) -> Result<Option<Found<PublicGenerated>>> {
        Ok(None)
    }
    async fn apply(&self, request: Apply<'_, Password>) -> Result<Generated> {
        let password = match request.prior {
            None => Secret::new(VALUE.to_owned()),
            Some(prior) => {
                assert_eq!(prior.props.version, request.props.version);
                assert_eq!(prior.attrs.password.expose(), VALUE);
                prior.attrs.password.clone()
            }
        };
        Ok(Generated {
            label: request.props.label.clone(),
            password,
        })
    }
    async fn delete(&self, _: Delete<'_, Password>) -> Result<()> {
        Ok(())
    }
}

fn program(root: &Path, cloud: &Cloud, key: Option<u8>, id: &'static str) -> App {
    let mut stack = Stack::new("vault")
        .state(LocalState::new(root))
        .provide(cloud.clone());
    if let Some(key) = key {
        stack = stack.state_key(Secret::new([key; 32]));
    }
    stack.program(move |cx| async move {
        let mut password = Password::new(id).label(id);
        if id != "First" {
            password = password.renamed_from("First");
        }
        let generated = cx.add(password);
        cx.add(
            Widget::new("Consumer")
                .name("db")
                .token(&generated.password),
        );
        Ok(outputs! { value:generated.password })
    })
}

fn copy_state(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let dest = to.join(entry.file_name());
        if path.is_dir() {
            copy_state(&path, &dest)
        } else {
            let bytes = fs::read(path).unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains(VALUE));
            fs::write(dest, bytes).unwrap();
        }
    }
}

#[tokio::test]
async fn a_copied_state_restores_generated_secrets_and_authenticates_the_record() {
    let root = std::env::temp_dir().join(format!("spelter-private-{}", std::process::id()));
    let source = root.join("first");
    let copy = root.join("second");
    let cloud = Cloud::default();
    let opts = options();
    let missing = program(&source, &cloud, None, "First");
    assert!(
        missing
            .deploy(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("state_key")
    );
    assert!(missing.resources(&opts).await.unwrap().is_empty());
    let first = program(&source, &cloud, Some(7), "First");
    let deployment = first.deploy(&opts).await.unwrap();
    assert_eq!(cloud.get("db").unwrap().token.as_deref(), Some(VALUE));
    assert!(!format!("{deployment:?}").contains(VALUE));
    assert_eq!(deployment.resources["First"]["password"], "<secret>");
    assert!(deployment.output::<String>("value").is_err());
    copy_state(&source, &copy);
    cloud.clear_log();
    let wrong = program(&copy, &cloud, Some(8), "First");
    assert!(
        wrong
            .deploy(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("authenticate")
    );
    let same = program(&copy, &cloud, Some(7), "First");
    let plan = same.plan(&opts).await.unwrap();
    assert!(plan.is_noop(), "{plan}");
    assert!(
        !spelter::serde_json::to_string(&plan)
            .unwrap()
            .contains(VALUE)
    );
    let restored = same.deploy(&opts).await.unwrap();
    assert_eq!(restored.output::<Secret>("value").unwrap().expose(), VALUE);
    assert!(cloud.log().is_empty());
    let renamed = program(&copy, &cloud, Some(7), "Second");
    let updated = renamed.deploy(&opts).await.unwrap();
    assert_eq!(updated.output::<Secret>("value").unwrap().expose(), VALUE);
    let row = renamed
        .resources(&opts)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id() == "Second")
        .unwrap();
    let current = row.current();
    let pending = spelter_core::step(
        Some(&row),
        spelter_core::Transition::Update {
            protect: row.protect(),
            upstream: vec![],
        },
    )
    .unwrap()
    .unwrap();
    let confirm = |encrypted_attrs| {
        spelter_core::step(
            Some(&pending),
            spelter_core::Transition::Confirm {
                recorded: row.recorded(),
                inputs: current.inputs().clone(),
                upstream: current.upstream().to_vec(),
                access: current.access().cloned(),
                encrypted_attrs,
                attrs: current.attrs().unwrap().clone(),
                on_removal: row.on_removal(),
                protect: row.protect(),
            },
        )
        .unwrap()
        .unwrap()
    };
    let mut encrypted = current.encrypted_attrs().unwrap().to_vec();
    *encrypted.last_mut().unwrap() ^= 1;
    let row = confirm(Some(encrypted));
    let state = LocalState::new(&copy);
    state
        .lock("vault", "unit")
        .await
        .unwrap()
        .put(&row)
        .await
        .unwrap();
    assert!(
        renamed
            .plan(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("authenticate")
    );
    let row = confirm(None);
    let state = LocalState::new(&copy);
    state
        .lock("vault", "unit")
        .await
        .unwrap()
        .put(&row)
        .await
        .unwrap();
    assert!(
        renamed
            .plan(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("missing its encrypted attributes")
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn an_immutable_change_replaces_a_generator_without_exposing_its_private_fields() {
    let state = spelter::MemoryState::new();
    let app = |version: &'static str, protected| {
        Stack::new("vault")
            .state(state.clone())
            .state_key(Secret::new([7; 32]))
            .program(move |cx| async move {
                cx.add(
                    Password::new("Data")
                        .label("public")
                        .version(version)
                        .protect_if(protected),
                );
                Ok(())
            })
    };
    let opts = options();
    app("a", false).deploy(&opts).await.unwrap();
    let next = app("b", false);
    let plan = next.plan(&opts).await.unwrap();
    assert_eq!(
        plan.change("Data").unwrap().action,
        spelter::Action::Replace
    );
    assert!(!format!("{plan}").contains(VALUE));
    app("a", true).deploy(&opts).await.unwrap();
    assert!(
        next.plan(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("protected")
    );
    app("a", false).deploy(&opts).await.unwrap();
    next.deploy(&opts).await.unwrap();
    assert!(next.plan(&opts).await.unwrap().is_noop());
}

#[derive(Default, Clone)]
struct Issuer(std::sync::Arc<std::sync::Mutex<Option<PublicIssued>>>);

#[spelter::attrs]
struct Issued {
    owner: String,
    label: String,
    credential: Secret,
    recovery: Option<Secret>,
}

#[spelter::resource("Test.Access", attrs=Issued, provider=Issuer)]
struct Access {
    #[prop(required)]
    label: String,
}

spelter::manages!(Issuer: Access);

impl Provider<Access> for Issuer {
    fn physical_key(&self, _: spelter::Identity<'_>, _: &AccessProps) -> Result<String> {
        Ok("singleton".into())
    }

    async fn observe(&self, req: Observe<'_, Access>) -> Result<Option<Found<PublicIssued>>> {
        let issued = self.0.lock().unwrap();
        Ok(issued.clone().map(|value| {
            if req.identity.instance == value.owner
                && req.attrs.is_none_or(|a| a.owner == value.owner)
            {
                Found::ours(value)
            } else {
                Found::foreign(value)
            }
        }))
    }

    async fn list(&self) -> Result<Vec<PublicIssued>> {
        Ok(self.0.lock().unwrap().iter().cloned().collect())
    }

    async fn plan(
        &self,
        request: spelter::Planning<'_, Access>,
    ) -> Result<spelter::Forecast<Access>> {
        if let Some(prior) = request.prior {
            assert_eq!(prior.attrs.label, prior.props.label);
            assert_eq!(prior.attrs.owner, request.identity.instance);
        }
        Ok(request.forecast())
    }

    async fn apply(&self, request: Apply<'_, Access>) -> Result<Issued> {
        let mut current = self.0.lock().unwrap();
        let credential = if let Some(prior) = request.prior {
            assert_eq!(prior.attrs.credential.expose(), VALUE);
            assert_eq!(current.as_ref().unwrap().owner, request.identity.instance);
            prior.attrs.credential.clone()
        } else {
            assert!(current.is_none(), "must not overwrite a credential");
            Secret::new(VALUE.into())
        };
        let owner = request.identity.instance.to_owned();
        let label = request.props.label.clone();
        *current = Some(PublicIssued {
            owner: owner.clone(),
            label: label.clone(),
        });
        Ok(Issued {
            owner,
            label,
            credential,
            recovery: None,
        })
    }

    async fn delete(&self, request: Delete<'_, Access>) -> Result<()> {
        assert_eq!(request.attrs.unwrap().owner, request.identity.instance);
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

#[tokio::test]
async fn remote_generated_credentials_are_observed_using_only_public_metadata() -> Result<()> {
    use spelter::{Drift, MemoryState, serde_json::to_value};
    let issuer = Issuer::default();
    let state = MemoryState::new();
    let app = |label: &'static str| {
        Stack::new("remote")
            .provide(issuer.clone())
            .state(state.clone())
            .state_key(Secret::new([2; 32]))
            .program(move |cx| async move {
                let issued = cx.add(Access::new("Key", label));
                Ok(outputs! { credential:issued.credential })
            })
    };
    let opts = options();
    let before = app("before");
    before.deploy(&opts).await?;
    assert!(before.plan(&opts).await?.is_noop());
    assert_eq!(
        before.drift(&opts).await?.resources["Key"],
        Drift::Unchanged
    );
    let list = before.list::<Access>(&opts).await?;
    assert_eq!(list[0].label, "before");
    assert_eq!(to_value(&list[0])?.as_object().unwrap().len(), 2);
    issuer.0.lock().unwrap().as_mut().unwrap().label = "drift".into();
    assert_eq!(before.drift(&opts).await?.resources["Key"], Drift::Changed);
    assert!(before.repair(&opts).await.is_err());
    let after = app("after");
    let (_, review) = after.save_plan(&opts).await?;
    assert!(!to_value(&review)?.to_string().contains(VALUE));
    let live = issuer.0.lock().unwrap().take().unwrap();
    assert_eq!(after.drift(&opts).await?.resources["Key"], Drift::Missing);
    assert!(after.repair(&opts).await.is_err());
    assert!(after.plan(&opts).await.is_err());
    assert!(
        after
            .apply_saved(&review, review.digest(), false)
            .await
            .is_err()
    );
    assert!(issuer.0.lock().unwrap().is_none());
    *issuer.0.lock().unwrap() = Some(PublicIssued {
        owner: "somebody-else".into(),
        label: live.label.clone(),
    });
    assert_eq!(after.drift(&opts).await?.resources["Key"], Drift::Unowned);
    assert!(
        after
            .apply_saved(&review, review.digest(), false)
            .await
            .is_err()
    );
    assert!(after.destroy(&opts).await.is_err());
    assert_eq!(
        issuer.0.lock().unwrap().as_ref().unwrap().owner,
        "somebody-else"
    );
    *issuer.0.lock().unwrap() = Some(live);
    let (applied, receipt) = after.apply_saved(&review, review.digest(), false).await?;
    assert_eq!(applied.output::<Secret>("credential")?.expose(), VALUE);
    assert!(!to_value(&receipt)?.to_string().contains(VALUE));
    assert!(after.plan(&opts).await?.is_noop());
    after.destroy(&opts).await?;
    assert!(issuer.0.lock().unwrap().is_none());
    Ok(())
}

#[test]
fn generated_attributes_never_surface_private_serialization_diagnostics() {
    use spelter::Attrs;

    #[derive(Clone, Debug, spelter::serde::Deserialize)]
    #[serde(crate = "spelter::serde")]
    struct Invalid(String);

    impl spelter::serde::Serialize for Invalid {
        fn serialize<S: spelter::serde::Serializer>(
            &self,
            _: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            Err(spelter::serde::ser::Error::custom(&self.0))
        }
    }

    #[spelter::attrs]
    struct Response {
        password: Option<Secret<Invalid>>,
    }

    let response = Response {
        password: Some(Secret::new(Invalid(VALUE.into()))),
    };
    let error = response.into_data().unwrap_err();
    assert_eq!(error.to_string(), "a secret could not be serialized");
    assert!(!format!("{error:?}").contains(VALUE));
}

/// Types keep a secret out of a plain prop. A secret exposed by hand, here
/// inside `map`, is refused when the stack is declared, by name, with what
/// to do instead.
#[tokio::test]
async fn a_secret_exposed_into_a_plain_prop_is_refused_by_name() {
    let app = Stack::new("test")
        .provide(Cloud::default())
        .program(|cx| async move {
            let header = interpolate!("Bearer {}", Secret::new("hunter2".to_string()));
            let exposed = header.map(|header: Secret<String>| header.into_exposed());
            cx.add(Widget::new("Main").label(exposed));
            Ok(())
        });
    let error = app.plan(&options()).await.unwrap_err().to_string();
    assert_eq!(
        error,
        "Test.Widget \"Main\": the prop `label` is built from a secret, and it holds plain text that plans show and state keeps. Give the secret to the code through a binding, such as `spelter::SecretValue`, or to a prop the resource declares as a secret"
    );
    assert!(!error.contains("hunter2"));
}
