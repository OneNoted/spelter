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
    fn physical_key(&self, identity: spelter::Identity<'_>, _: &PasswordProps) -> Result<String> {
        Ok(format!("password-{}", identity.instance))
    }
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
            .contains("missing its encrypted attributes. Restore the complete stage")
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

const SUPPLIED: &str = "short-guessable-test-token";
struct Token;
impl spelter::SecretSource for Token {
    const NAME: &'static str = "TEST_CREDENTIAL";
    fn read() -> Result<Secret> {
        Ok(Secret::new(SUPPLIED.into()))
    }
}

fn supplied(stack: Stack, cloud: &Cloud) -> App {
    stack
        .provide(cloud.clone())
        .provide_secret::<Token>()
        .program(|cx| async move {
            cx.add(Widget::new("Site").name("demo").token(Token));
            Ok(())
        })
}

fn check_seals(value: &spelter::serde_json::Value, protected: bool) -> usize {
    use spelter::serde_json::{Value, json};
    use spelter_core::{Seal, Written};
    match value {
        Value::Object(map) if map.contains_key("$sealed") => {
            let seal = Seal::read("$sealed", &map["$sealed"]).unwrap();
            assert_eq!(seal.encoded().starts_with("v3:"), protected);
            // Try the exact low-entropy value and alternatives using everything
            // available to an unkeyed reader. The control demonstrates the risk.
            let guesses = ["x", SUPPLIED, "y"];
            let found = guesses
                .iter()
                .find(|guess| seal.matches(&json!(guess)))
                .copied();
            assert_eq!(found, (!protected).then_some(SUPPLIED));
            1
        }
        Value::Object(map) => map.values().map(|v| check_seals(v, protected)).sum(),
        Value::Array(items) => items.iter().map(|v| check_seals(v, protected)).sum(),
        _ => 0,
    }
}

#[tokio::test]
async fn only_unkeyed_state_and_approvals_accept_a_guess() -> Result<()> {
    use spelter::serde_json::to_value;
    let state = spelter::MemoryState::new();
    let cloud = Cloud::default();
    let stack = || Stack::new("app").state(state.clone());
    let plain = supplied(stack(), &cloud);
    let opts = options();
    let (_, review) = plain.save_plan(&opts).await?;
    assert!(check_seals(&to_value(&review)?, false) >= 2);
    plain.apply_saved(&review, review.digest(), false).await?;
    let old = plain.export_state(&opts).await?;
    assert!(old.key.is_none());
    assert_eq!(check_seals(&to_value(&old)?, false), 1);

    let configured = || stack().state_key(Secret::new([9; 32]));
    let protected = supplied(configured(), &cloud);
    for err in [
        protected.plan(&opts).await.unwrap_err(),
        protected.state_protection(&opts).await.unwrap_err(),
    ] {
        let message = err.to_string();
        assert!(
            message.contains("state digest FILE")
                && message.contains("backup")
                && !message.contains("state protect"),
            "{message}"
        );
    }
    let digest = old.digest()?;
    cloud.clear_log();
    let error = protected.plan(&opts).await.unwrap_err().to_string();
    assert!(error.contains("no key record") && !error.contains("state protect"));
    assert!(protected.deploy(&opts).await.is_err());
    assert!(protected.save_plan(&opts).await.is_err());
    assert!(protected.drift(&opts).await.is_err());
    assert!(protected.export_state(&opts).await.is_err());
    assert_eq!(plain.export_state(&opts).await?, old);
    let partial = spelter::Options::stage("unit").include("Site");
    assert!(protected.protect_state(&partial, &digest).await.is_err());
    let held = state.lock("app", "unit").await?;
    assert!(protected.state_digest(&opts).await.is_err());
    assert!(protected.protect_state(&opts, &digest).await.is_err());
    drop(held);
    protected.protect_state(&opts, &digest).await?;
    assert!(protected.protect_state(&opts, &digest).await.is_err());
    let (plan, saved) = protected.save_plan(&opts).await?;
    assert_eq!(plan.change("Site").unwrap().action, spelter::Action::Update);
    for text in [plan.to_string(), saved.render(false)] {
        assert_eq!(
            text.matches("Send its current value again").count(),
            1,
            "{text}"
        );
        assert!(text.contains("token"));
    }
    assert!(check_seals(&to_value(&saved)?, true) >= 2);
    let saved = spelter::SavedPlan::read(to_value(&saved)?)?;
    let (deployment, receipt) = protected.apply_saved(&saved, saved.digest(), false).await?;
    assert!(cloud.log().contains(&"rotate Site".into()));
    let archive = protected.export_state(&opts).await?;
    assert_eq!(check_seals(&to_value(&archive)?, true), 1);
    let report = format!(
        "{plan} {plan:?} {saved:?} {deployment:?} {receipt:?} {archive:?} {} {} {} {}",
        to_value(&plan)?,
        to_value(&saved)?,
        to_value(&receipt)?,
        to_value(&archive)?
    );
    assert!(!report.contains(SUPPLIED));
    assert!(!report.contains("v1:"));
    assert!(protected.plan(&opts).await?.is_noop());
    let err = plain.plan(&opts).await.unwrap_err();
    assert!(err.to_string().contains("Stack::key_source"));
    assert!(!format!("{err:?}").contains(SUPPLIED));
    let wrong = supplied(stack().state_passphrase::<Token>(), &cloud);
    let err = wrong.plan(&opts).await.unwrap_err().to_string();
    assert!(err.contains("raw") && err.contains("passphrase") && !err.contains(SUPPLIED));
    let (_, stale) = protected.save_plan(&opts).await?;
    protected.rotate_state_key(&opts).await?;
    assert!(
        protected
            .apply_saved(&stale, stale.digest(), false)
            .await
            .is_err()
    );
    assert!(protected.plan(&opts).await?.is_noop());
    Ok(())
}

#[tokio::test]
async fn raw_337c41f_requires_explicit_protection_and_survives_migration() -> Result<()> {
    // Produced by 337c41f with the Password provider above and key [7;32].
    let archive: spelter::StateArchive =
        spelter::serde_json::from_str(include_str!("fixtures/raw-337c41f.json"))?;
    let app = |state: spelter::MemoryState, key| {
        Stack::new("vault")
            .state(state)
            .state_key(Secret::new([key; 32]))
            .program(|cx| async move {
                let generated = cx.add(Password::new("First").label("First"));
                Ok(outputs! { value:generated.password })
            })
    };
    let opts = options();
    let state = spelter::MemoryState::new();
    assert!(
        app(state.clone(), 8)
            .import_state(&opts, &archive)
            .await
            .is_err()
    );
    let first = app(state.clone(), 7);
    assert!(first.import_state(&opts, &archive).await.is_err());
    let unkeyed = Stack::new("vault")
        .state(state.clone())
        .program(|_| async { Ok(()) });
    assert!(
        unkeyed
            .import_state(&opts, &archive)
            .await
            .unwrap_err()
            .to_string()
            .contains("only as a 337c41f export")
    );
    state.lock("vault", "unit").await?.restore(&archive).await?;
    assert!(
        unkeyed
            .state_protection(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("original raw Stack::state_key")
    );
    assert!(
        unkeyed
            .plan(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("original raw Stack::state_key")
    );
    assert!(first.plan(&opts).await.is_err());
    assert!(first.deploy(&opts).await.is_err());
    assert!(first.export_state(&opts).await.is_err());
    let digest = archive.digest()?;
    let never = Stack::new("vault")
        .state(state.clone())
        .key_source_with(|| -> spelter::LocalKey {
            panic!("contacted a source without the original raw key")
        })
        .program(|_| async { Ok(()) });
    assert!(
        never
            .protect_state(&opts, &digest)
            .await
            .unwrap_err()
            .to_string()
            .contains("original raw Stack::state_key")
    );
    assert!(
        app(state.clone(), 8)
            .protect_state(&opts, &digest)
            .await
            .is_err()
    );
    assert_eq!(
        spelter::StateArchive::read(&state, "vault", "unit").await?,
        archive
    );
    first.protect_state(&opts, &digest).await?;
    let plan = first.plan(&opts).await?;
    assert!(
        plan.changes
            .iter()
            .all(|c| c.action == spelter::Action::Noop)
    );
    assert!(!plan.is_noop());
    assert!(plan.to_string().contains("Secret output"));
    assert!(!plan.to_string().contains("no changes"));
    assert_eq!(
        first
            .deploy(&opts)
            .await?
            .output::<Secret>("value")?
            .expose(),
        VALUE
    );
    let new = first.export_state(&opts).await?;
    assert_eq!(new.key.as_ref().unwrap().source, "raw");
    assert_eq!(new.rows["First"].current().encrypted_attrs().unwrap()[0], 3);
    assert!(!spelter::serde_json::to_string(&new)?.contains("v1:"));
    let passphrase = || spelter::LocalKey::passphrase(|| Ok("converted stage".into()));
    first.rewrap_state(&opts, &passphrase()).await?;
    assert!(first.export_state(&opts).await.is_err());
    let permanent = |state: spelter::MemoryState| {
        Stack::new("vault")
            .state(state)
            .key_source(passphrase())
            .program(|cx| async move {
                let generated = cx.add(Password::new("First").label("First"));
                Ok(outputs! { value:generated.password })
            })
    };
    let current = permanent(state.clone());
    let rewrapped = current.export_state(&opts).await?;
    assert_eq!(rewrapped.rows, new.rows);
    assert_eq!(rewrapped.outputs, new.outputs);
    assert_eq!(rewrapped.key.as_ref().unwrap().source, "passphrase");
    let destination = spelter::MemoryState::new();
    current.migrate_state(&opts, &destination).await?;
    assert!(current.export_state(&opts).await?.is_empty());
    let moved = permanent(destination);
    assert_eq!(moved.export_state(&opts).await?, rewrapped);
    assert!(moved.plan(&opts).await?.is_noop());
    Ok(())
}

#[tokio::test]
async fn copied_envelopes_and_attributes_fail_authentication() -> Result<()> {
    use spelter::{
        KeySource, LocalKey,
        serde_json::{from_value, json, to_value},
    };
    let root = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let app = program(root.path(), &cloud, Some(7), "First");
    let opts = options();
    app.deploy(&opts).await?;
    let archive = app.export_state(&opts).await?;
    let key = archive.key.as_ref().unwrap();
    let raw = LocalKey::raw([7; 32]);
    assert!(raw.unwrap("vault", "unit", &key.payload).await.is_ok());
    for (stack, stage) in [("other", "unit"), ("vault", "prod")] {
        assert!(raw.unwrap(stack, stage, &key.payload).await.is_err());
    }
    let fresh = || {
        Stack::new("vault")
            .state(spelter::MemoryState::new())
            .state_key(Secret::new([7; 32]))
            .program(|_| async { Ok(()) })
    };
    for path in [
        "/rows/First/current/instance",
        "/key/payload/ciphertext",
        "/outputs/value/$sealed",
        "/key",
    ] {
        let mut bad = to_value(&archive)?;
        *bad.pointer_mut(path).unwrap() = if path == "/key" {
            json!(null)
        } else {
            json!("changed")
        };
        let err = fresh()
            .import_state(&opts, &from_value(bad)?)
            .await
            .unwrap_err();
        assert!(!format!("{err:?}").contains(VALUE));
    }
    fresh().import_state(&opts, &archive).await?;
    Ok(())
}

#[tokio::test]
async fn rotation_recovers_at_every_file_write() -> Result<()> {
    use spelter::{KeySource, LocalKey};
    let root = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let opts = options();
    let base = root.path().join("base");
    let original = program(&base, &cloud, Some(7), "First");
    original.deploy(&opts).await?;
    let before = original.export_state(&opts).await?;
    let unwrap = |archive: &spelter::StateArchive, byte| {
        let payload = archive.key.as_ref().unwrap().payload.clone();
        async move {
            LocalKey::raw([byte; 32])
                .unwrap("vault", "unit", &payload)
                .await
        }
    };
    let initial = unwrap(&before, 7).await?;
    let paths = [
        "restore",
        "resources/$format",
        "resources/Consumer",
        "resources/First",
        "outputs",
        "key",
        "done",
    ];
    for rewrap in [false, true] {
        for file in paths {
            if rewrap && !matches!(file, "key" | "done") {
                continue;
            }
            let copy = root
                .path()
                .join(format!("{rewrap}-{}", file.replace('/', "-")));
            copy_state(&base, &copy);
            let dir = copy.join("vault/unit");
            // Refuse the next atomic write after every possible durable prefix.
            let blocked = dir.join(format!("{file}.json.tmp"));
            if file != "done" {
                fs::create_dir(&blocked)?;
            }
            let old = program(&copy, &cloud, Some(7), "First");
            let result = if rewrap {
                old.rewrap_state(&opts, &LocalKey::raw([8; 32])).await
            } else {
                old.rotate_state_key(&opts).await
            };
            assert_eq!(
                result.is_ok(),
                file == "done" || (!rewrap && file != "restore"),
                "{file}"
            );
            if file != "done" {
                fs::remove_dir(blocked)?;
            }
            let committed = file == "done" || (!rewrap && file != "restore");
            let byte = if rewrap && committed { 8 } else { 7 };
            let recovered = program(&copy, &cloud, Some(byte), "First");
            assert!(recovered.plan(&opts).await?.is_noop());
            let after = recovered.export_state(&opts).await?;
            let data = unwrap(&after, byte).await?;
            assert_eq!(data.expose() == initial.expose(), rewrap || !committed);
            assert_eq!(before.key == after.key, !committed);
            assert_eq!(before.rows == after.rows, rewrap || !committed);
            assert_eq!(before.outputs == after.outputs, rewrap || !committed);
            if committed && !rewrap {
                for id in ["First", "Consumer"] {
                    assert_ne!(before.rows[id], after.rows[id]);
                }
            }
            assert!(
                !format!("{after:?} {}", spelter::serde_json::to_string(&after)?).contains(VALUE)
            );
            assert_eq!(
                recovered
                    .deploy(&opts)
                    .await?
                    .output::<Secret>("value")?
                    .expose(),
                VALUE
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_source_change_preserves_the_old_key_and_redacts_errors() -> Result<()> {
    use spelter::{BoxFuture, DataKey, KeySource, LocalKey, serde_json::Value};
    struct Broken;
    impl KeySource for Broken {
        fn id(&self) -> &str {
            "broken"
        }
        fn generate<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(DataKey, Value)>> {
            Box::pin(async { Err(spelter::Error::msg(SUPPLIED)) })
        }
        fn wrap<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a DataKey,
        ) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async { Ok(Value::Null) })
        }
        fn unwrap<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a Value,
        ) -> BoxFuture<'a, Result<DataKey>> {
            Box::pin(async { Err(spelter::Error::msg(SUPPLIED)) })
        }
    }
    let opts = options();
    let state = spelter::MemoryState::new();
    let stack = || Stack::new("app").state(state.clone());
    let app = stack()
        .state_key(Secret::new([1; 32]))
        .program(|_| async { Ok(()) });
    let broken = stack().key_source(Broken).program(|_| async { Ok(()) });
    let err = broken.deploy(&opts).await.unwrap_err();
    assert!(!format!("{err:?} {err}").contains(SUPPLIED));
    app.deploy(&opts).await?;
    let before = app.export_state(&opts).await?;
    let held = state.lock("app", "unit").await?;
    assert!(app.rotate_state_key(&opts).await.is_err());
    assert!(
        app.rewrap_state(&opts, &LocalKey::raw([2; 32]))
            .await
            .is_err()
    );
    drop(held);
    let err = app.rewrap_state(&opts, &Broken).await.unwrap_err();
    assert!(!format!("{err:?} {err}").contains(SUPPLIED));
    assert_eq!(app.export_state(&opts).await?, before);
    Ok(())
}

#[tokio::test]
async fn protected_format_blocks_old_readers_even_without_rows() -> Result<()> {
    use spelter::serde_json::{from_value, json, to_value};
    let root = tempfile::tempdir()?;
    let store = LocalState::new(root.path());
    let app = Stack::new("empty")
        .state(store.clone())
        .state_key(Secret::new([2; 32]))
        .program(|_| async { Ok(()) });
    let opts = options();
    app.deploy(&opts).await?;
    let archive = app.export_state(&opts).await?;
    let mut missing = archive.clone();
    missing.key = None;
    assert!(
        missing
            .check("empty", "unit")
            .unwrap_err()
            .to_string()
            .contains("key record")
    );
    let mut json = to_value(&archive)?;
    assert_eq!(json["format"], "protected-v3");
    // 337c41f expects a u32 and tries to deserialize every *.json resource as a Row.
    assert!(from_value::<u32>(json["format"].clone()).is_err());
    json["format"] = json!(1);
    let incompatible: spelter::StateArchive = from_value(json)?;
    assert!(incompatible.check("empty", "unit").is_err());
    let marker = root.path().join("empty/unit/resources/$format.json");
    store
        .lock("empty", "unit")
        .await?
        .replace_rows(&archive.rows)
        .await?;
    assert!(spelter::serde_json::from_slice::<spelter_core::Row>(&fs::read(&marker)?).is_err());
    assert_eq!(app.export_state(&opts).await?, archive);
    fs::write(&marker, b"99")?;
    assert!(app.stages().await.is_err());
    assert!(
        app.plan(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("format")
    );
    let key = root.path().join("empty/unit/key.json");
    let bytes = fs::read(&key)?;
    fs::remove_file(&key)?;
    assert!(
        app.plan(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("unsupported state format")
    );
    fs::write(&key, bytes)?;
    fs::remove_file(marker)?;
    assert!(
        app.deploy(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("older deployer")
    );
    Ok(())
}

#[tokio::test]
async fn a_damaged_restore_journal_names_the_file_and_recovery() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = program(root.path(), &Cloud::default(), Some(7), "First");
    let opts = options();
    app.deploy(&opts).await?;
    let directory = root.path().join("vault/unit");
    for name in ["key.json", "outputs.json", "migration.json"] {
        let path = directory.join(name);
        let prior = fs::read(&path).ok();
        fs::write(&path, b"{")?;
        let message = app.plan(&opts).await.unwrap_err().to_string();
        assert!(
            message.contains(name) && message.contains("backup"),
            "{message}"
        );
        match prior {
            Some(data) => fs::write(path, data)?,
            None => fs::remove_file(path)?,
        }
    }
    let path = directory.join("restore.json");
    for broken in [
        r#"{"format":"#,
        r#"{"format":1,"stack":"other","stage":"unit","rows":{}}"#,
    ] {
        fs::write(&path, broken)?;
        for error in [
            app.plan(&opts).await.unwrap_err(),
            app.rotate_state_key(&opts).await.unwrap_err(),
        ] {
            let message = error.to_string();
            assert!(
                message.contains("restore.json") && message.contains("backup"),
                "{message}"
            );
        }
        assert_eq!(fs::read_to_string(&path)?, broken);
    }
    Ok(())
}

#[tokio::test]
async fn lost_keys_and_old_writes_stop_before_provider_calls() -> Result<()> {
    use spelter::serde_json::{Value, from_slice, to_vec};
    let root = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let stack = || Stack::new("app").state(LocalState::new(root.path()));
    let plain = supplied(stack(), &cloud);
    let opts = options();
    plain.deploy(&opts).await?;
    let keyed = supplied(stack().state_key(Secret::new([2; 32])), &cloud);
    let digest = plain.state_digest(&opts).await?;
    let dir = root.path().join("app/unit");
    let row = dir.join("resources/Site.json");
    let old = fs::read(&row)?;
    cloud.clear_log();
    // Interrupted before commit, then after publication but before any row.
    fs::create_dir(dir.join("restore.json.tmp"))?;
    assert!(keyed.protect_state(&opts, &digest).await.is_err());
    fs::remove_dir(dir.join("restore.json.tmp"))?;
    assert_eq!(fs::read(&row)?, old);
    let stop = dir.join("resources/$format.json.tmp");
    fs::create_dir(&stop)?;
    keyed.protect_state(&opts, &digest).await?;
    assert!(dir.join("restore.json").exists());
    assert!(!keyed.plan(&opts).await?.is_noop());
    fs::remove_dir(stop)?;
    keyed.export_state(&opts).await?;
    let new = fs::read(&row)?;
    fs::write(&row, &old)?;
    let err = keyed.plan(&opts).await.unwrap_err().to_string();
    assert!(
        err.contains("older deployer") && err.contains("backup"),
        "{err}"
    );
    fs::remove_file(dir.join("key.json"))?;
    assert!(plain.deploy(&opts).await.is_err());
    assert!(keyed.deploy(&opts).await.is_err());
    fs::remove_file(dir.join("resources/$format.json"))?;
    assert!(
        keyed
            .deploy(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("no key record")
    );
    fs::write(&row, &new)?;
    assert!(
        keyed
            .state_protection(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("Restore the complete stage")
    );
    for app in [&plain, &keyed] {
        assert!(app.deploy(&opts).await.is_err());
    }
    assert!(keyed.protect_state(&opts, &digest).await.is_err());
    assert_eq!(fs::read(&row)?, new);
    assert!(!dir.join("key.json").exists());
    assert!(cloud.log().is_empty());

    // A surviving v3 attribute is sufficient even with no seals left.
    let generated = program(root.path(), &cloud, Some(7), "First");
    generated.deploy(&opts).await?;
    let mut snapshot = generated.export_state(&opts).await?;
    snapshot.outputs = None;
    snapshot.rows.remove("Consumer");
    let mut only = spelter::StateArchive::empty("vault", "unit");
    only.rows = snapshot.rows.clone();
    let store = spelter::MemoryState::new();
    store.lock("vault", "unit").await?.restore(&only).await?;
    let unkeyed = Stack::new("vault")
        .state(store.clone())
        .program(|_| async { Ok(()) });
    assert!(
        unkeyed
            .export_state(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("key record")
    );
    let restored = Stack::new("vault")
        .state(store)
        .state_key(Secret::new([7; 32]))
        .program(|_| async { Ok(()) });
    assert!(
        restored
            .state_protection(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("Restore the complete stage")
    );
    assert!(
        restored
            .protect_state(&opts, &only.digest()?)
            .await
            .unwrap_err()
            .to_string()
            .contains("key record")
    );

    // The bytes are well-formed old ciphertext under this exact raw key.
    let legacy: Value = from_slice(include_bytes!("fixtures/raw-337c41f.json"))?;
    let mut hybrid: Value = from_slice(&to_vec(&snapshot)?)?;
    hybrid["rows"] = legacy["rows"].clone();
    let bad = spelter::MemoryState::new();
    bad.lock("vault", "unit")
        .await?
        .restore(&spelter::serde_json::from_value(hybrid)?)
        .await?;
    let app = Stack::new("vault")
        .state(bad)
        .state_key(Secret::new([7; 32]))
        .program(|_| async { Ok(()) });
    assert!(
        app.export_state(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("older deployer")
    );
    assert!(app.drift(&opts).await.is_err());
    Ok(())
}

#[tokio::test]
async fn drift_and_export_authenticate_outputs_even_without_rows() -> Result<()> {
    let store = spelter::MemoryState::new();
    let app = Stack::new("app")
        .state(store.clone())
        .state_key(Secret::new([1; 32]))
        .program(|_| async { Ok(outputs! { private:Secret::new(SUPPLIED.to_owned()) }) });
    let opts = options();
    app.deploy(&opts).await?;
    let bad = spelter_core::Tree::Leaf(spelter_core::Seal::protected("AAAA"));
    store
        .lock("app", "unit")
        .await?
        .put_outputs(Some(&bad))
        .await?;
    assert!(app.drift(&opts).await.is_err());
    assert!(app.repair(&opts).await.is_err());
    let before = store.wrapped_key("app", "unit").await?;
    let never =
        spelter::LocalKey::passphrase(|| panic!("contacted destination before verifying state"));
    let error = app.rewrap_state(&opts, &never).await.unwrap_err();
    assert!(error.to_string().contains("authenticate"));
    assert_eq!(store.wrapped_key("app", "unit").await?, before);
    assert!(app.export_state(&opts).await.is_err());
    Ok(())
}

#[tokio::test]
async fn every_install_checks_the_source_before_publishing() -> Result<()> {
    use spelter::{BoxFuture, DataKey, KeySource, serde_json::Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    // Each generate returns the chosen test key. The envelope is an opaque
    // slot number. Unwrap can disagree, repeat a key or fail on verification.
    struct Slot {
        next: u8,
        opens: AtomicUsize,
        fail_at: usize,
        mismatch: bool,
    }
    impl KeySource for Slot {
        fn id(&self) -> &str {
            "slot"
        }
        fn generate<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(DataKey, Value)>> {
            Box::pin(async move { Ok((DataKey::new([self.next; 32]), Value::from(self.next))) })
        }
        fn wrap<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a DataKey,
        ) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async { Ok(Value::from(1)) })
        }
        fn unwrap<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            slot: &'a Value,
        ) -> BoxFuture<'a, Result<DataKey>> {
            Box::pin(async move {
                if self.opens.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_at {
                    return Err(spelter::Error::msg(SUPPLIED));
                }
                let byte = if self.mismatch {
                    9
                } else {
                    slot.as_u64().unwrap() as u8
                };
                Ok(DataKey::new([byte; 32]))
            })
        }
    }
    let slot = |next, fail_at, mismatch| Slot {
        next,
        opens: AtomicUsize::new(0),
        fail_at,
        mismatch,
    };
    let state = spelter::MemoryState::new();
    let app = |source| {
        Stack::new("app")
            .state(state.clone())
            .key_source(source)
            .program(|_| async { Ok(()) })
    };
    let opts = options();
    let digest = spelter::StateArchive::empty("app", "unit").digest()?;
    let good = app(slot(1, 0, false));
    assert!(app(slot(1, 0, true)).deploy(&opts).await.is_err());
    assert!(good.state_protection(&opts).await?.is_none());
    // Explicit conversion checks the projected archive once more before publication.
    assert!(
        app(slot(1, 2, false))
            .protect_state(&opts, &digest)
            .await
            .is_err()
    );
    assert!(good.state_protection(&opts).await?.is_none());
    good.deploy(&opts).await?;
    let before = good.export_state(&opts).await?;
    assert!(
        good.protect_state(&opts, &digest)
            .await
            .unwrap_err()
            .to_string()
            .contains("already protected")
    );
    assert!(good.rewrap_state(&opts, &slot(1, 0, true)).await.is_err());
    assert!(good.rotate_state_key(&opts).await.is_err());
    // Opening the old key and checking generate succeed. Reopening the
    // projected replacement for final verification fails.
    let error = app(slot(2, 3, false))
        .rotate_state_key(&opts)
        .await
        .unwrap_err();
    assert!(!error.to_string().contains(SUPPLIED));
    assert_eq!(good.export_state(&opts).await?, before);
    Ok(())
}

#[tokio::test]
async fn a_saved_unkeyed_first_deploy_cannot_install_a_source() -> Result<()> {
    let store = spelter::MemoryState::new();
    let stack = || Stack::new("app").state(store.clone());
    let plain = stack().program(|_| async { Ok(()) });
    let protected = stack()
        .state_key(Secret::new([1; 32]))
        .program(|_| async { Ok(()) });
    let opts = options();
    let (_, saved) = plain.save_plan(&opts).await?;
    let unopened = stack()
        .key_source(spelter::LocalKey::passphrase(|| {
            panic!("must refuse before calling the source")
        }))
        .program(|_| async { Ok(()) });
    assert!(
        unopened
            .apply_saved(&saved, saved.digest(), false)
            .await
            .is_err()
    );
    assert!(protected.state_protection(&opts).await?.is_none());
    let (_, saved) = protected.save_plan(&opts).await?;
    assert!(protected.state_protection(&opts).await?.is_none());
    protected.apply_saved(&saved, saved.digest(), false).await?;
    let archive = protected.export_state(&opts).await?;
    assert_eq!(
        spelter::serde_json::to_value(&saved)?["review"]["key"],
        spelter::serde_json::to_value(archive.key)?
    );
    Ok(())
}

#[tokio::test]
async fn seals_follow_replacements_and_refuse_other_rows_or_paths() -> Result<()> {
    use spelter::serde_json::{from_value, to_value};
    let store = spelter::MemoryState::new();
    let cloud = Cloud::default();
    let app = |region: &'static str| {
        Stack::new("app")
        .state(store.clone()).state_key(Secret::new([2; 32]))
        .provide(cloud.clone()).provide_secret::<Token>()
        .program(move |cx| async move {
            cx.add(Widget::new("A").name(format!("a-{region}")).region(region).token(Token));
            cx.add(Widget::new("B").name("b").token(Token));
            Ok(outputs! { one: spelter::Input::<Secret>::named::<Token>(), two: spelter::Input::<Secret>::named::<Token>() })
        })
    };
    let opts = options();
    let first = app("eu");
    let (_, saved) = first.save_plan(&opts).await?;
    first.apply_saved(&saved, saved.digest(), false).await?;
    let old = first.export_state(&opts).await?;
    let next = app("us");
    let (plan, saved) = next.save_plan(&opts).await?;
    assert_eq!(plan.change("A").unwrap().action, spelter::Action::Replace);
    next.apply_saved(&saved, saved.digest(), false).await?;
    let snapshot = next.export_state(&opts).await?;
    assert_ne!(
        snapshot.rows["A"].current().instance(),
        old.rows["A"].current().instance()
    );
    assert!(next.plan(&opts).await?.is_noop());
    let a = "/rows/A/current/inputs/props/token";
    let b = "/rows/B/current/inputs/props/token";
    let json = to_value(&snapshot)?;
    assert_ne!(
        json.pointer(a).unwrap(),
        to_value(&old)?.pointer(a).unwrap()
    );
    for (from, to) in [
        (a, b),
        (b, "/outputs/one"),
        ("/outputs/one", "/outputs/two"),
    ] {
        let mut bad = json.clone();
        *bad.pointer_mut(to).unwrap() = json.pointer(from).unwrap().clone();
        store
            .lock("app", "unit")
            .await?
            .replace_stage(&from_value(bad)?)
            .await?;
        assert!(
            next.plan(&opts)
                .await
                .unwrap_err()
                .to_string()
                .contains("authenticate")
        );
    }
    store
        .lock("app", "unit")
        .await?
        .replace_stage(&snapshot)
        .await?;
    cloud.0.lock().unwrap().refuse_delete = true;
    assert!(first.deploy(&opts).await.is_err());
    let pending = first.export_state(&opts).await?;
    assert_eq!(pending.rows["A"].retired().len(), 1);
    first.rotate_state_key(&opts).await?;
    let rotated = first.export_state(&opts).await?;
    assert_ne!(
        rotated.rows["A"].retired()[0].props(),
        pending.rows["A"].retired()[0].props()
    );
    cloud.0.lock().unwrap().refuse_delete = false;
    first.deploy(&opts).await?;
    assert!(first.plan(&opts).await?.is_noop());
    Ok(())
}

#[tokio::test]
async fn provider_upgrades_reseal_renamed_secret_properties() -> Result<()> {
    use spelter::serde_json::{from_value, json, to_value};
    let store = spelter::MemoryState::new();
    let cloud = Cloud::default();
    let stack = || Stack::new("app").state(store.clone());
    let opts = options();
    let first = supplied(stack(), &cloud);
    first.deploy(&opts).await?;
    // Reproduce a version-zero provider before adding the stage key.
    let mut old = to_value(first.export_state(&opts).await?)?;
    let current = &mut old["rows"]["Site"]["current"];
    current["version"] = json!(0);
    let props = current["inputs"]["props"].as_object_mut().unwrap();
    let seal = props.remove("token").unwrap();
    props.insert("legacy_token".into(), seal);
    store
        .lock("app", "unit")
        .await?
        .replace_stage(&from_value(old)?)
        .await?;
    let next = supplied(stack().state_key(Secret::new([2; 32])), &cloud);
    next.protect_state(&opts, &first.state_digest(&opts).await?)
        .await?;
    cloud.clear_log();
    next.deploy(&opts).await?;
    assert!(cloud.log().contains(&"rotate Site".into()));
    assert!(next.plan(&opts).await?.is_noop());
    next.rotate_state_key(&opts).await?;
    assert!(next.plan(&opts).await?.is_noop());
    Ok(())
}

#[tokio::test]
async fn relabelled_records_fail_even_when_the_original_row_is_gone() -> Result<()> {
    use spelter::serde_json::{from_value, json, to_value};
    let root = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let app = program(root.path(), &cloud, Some(7), "First");
    let opts = options();
    app.deploy(&opts).await?;
    cloud.clear_log();
    let original = to_value(app.export_state(&opts).await?)?;
    for id in ["First", "Consumer"] {
        let mut archive = original.clone();
        let rows = archive["rows"].as_object_mut().unwrap();
        let mut row = rows.remove(id).unwrap();
        row["id"] = json!("Other");
        rows.insert("Other".into(), row);
        let copy = tempfile::tempdir()?;
        let err = program(copy.path(), &cloud, Some(7), "First")
            .import_state(&opts, &from_value(archive)?)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("authenticate"), "{err}");
    }
    let mut repeated = original.clone();
    repeated["rows"]["Consumer"]["current"]["instance"] =
        original["rows"]["First"]["current"]["instance"].clone();
    for retired in [false, true] {
        let mut snapshot = repeated.clone();
        if retired {
            snapshot = original.clone();
            let current = &original["rows"]["Consumer"]["current"];
            snapshot["rows"]["Consumer"]["retired"] = json!([{
                "instance":current["instance"], "props":current["inputs"]["props"]
            }]);
        }
        let archive: spelter::StateArchive = from_value(snapshot)?;
        assert!(
            spelter::StateArchive::refusals(&archive.rows, |_| false)
                .values()
                .any(|message| message.contains("repeated generation instance"))
        );
    }
    assert!(cloud.log().is_empty());
    Ok(())
}

#[tokio::test]
async fn declared_scope_moves_reseal_inputs_at_the_new_address() -> Result<()> {
    let store = spelter::MemoryState::new();
    let cloud = Cloud::default();
    let app = |scope: &'static str| {
        Stack::new("app")
            .state(store.clone())
            .state_key(Secret::new([2; 32]))
            .provide(cloud.clone())
            .provide_secret::<Token>()
            .program(move |cx| async move {
                let site = Widget::new("Site").name("demo").token(Token);
                cx.scope(scope).add(if scope == "Old" {
                    site
                } else {
                    site.renamed_from("/Old/Site")
                });
                Ok(())
            })
    };
    let opts = options();
    let first = app("Old");
    first.deploy(&opts).await?;
    let old = first.export_state(&opts).await?;
    let next = app("New");
    cloud.clear_log();
    next.deploy(&opts).await?;
    let new = next.export_state(&opts).await?;
    let before = old.rows["Old/Site"].current();
    let after = new.rows["New/Site"].current();
    assert_eq!(before.instance(), after.instance());
    assert_ne!(before.inputs(), after.inputs());
    assert!(!cloud.log().iter().any(|entry| entry.starts_with("rotate")));
    assert!(next.plan(&opts).await?.is_noop());
    Ok(())
}

#[tokio::test]
async fn missing_referenced_generator_stops_before_regeneration() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let opts = options();
    let app = program(root.path(), &cloud, Some(7), "First");
    app.deploy(&opts).await?;
    cloud.clear_log();
    let path = root.path().join("vault/unit/resources/First.json");
    fs::remove_file(&path)?;
    for id in ["First", "Renamed"] {
        let app = program(root.path(), &cloud, Some(7), id);
        let error = app.deploy(&opts).await.unwrap_err().to_string();
        assert!(
            error.contains("missing generator First")
                && error.contains("Consumer")
                && error.contains("backup"),
            "{error}"
        );
    }
    assert!(cloud.log().is_empty());
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn nonempty_unkeyed_stages_stop_before_source_contact() -> Result<()> {
    for output_only in [false, true] {
        let store = spelter::MemoryState::new();
        let opts = options();
        let stack = || Stack::new("app").state(store.clone());
        stack()
            .program(move |cx| async move {
                if !output_only {
                    cx.action("Once", 0, |n: i32| async move { Ok(n) });
                }
                Ok(outputs! { public: "value" })
            })
            .deploy(&opts)
            .await?;
        if !output_only {
            store.lock("app", "unit").await?.put_outputs(None).await?;
        }
        let never = spelter::LocalKey::passphrase(|| panic!("contacted new source"));
        let keyed = stack().key_source(never).program(|_| async { Ok(()) });
        assert!(
            keyed
                .plan(&opts)
                .await
                .unwrap_err()
                .to_string()
                .contains("backup")
        );
        assert!(keyed.deploy(&opts).await.is_err());
        assert!(keyed.export_state(&opts).await.is_err());
        assert!(keyed.drift(&opts).await.is_err());
        assert!(keyed.protect_state(&opts, "wrong").await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn protected_row_replacement_keeps_the_archive_barrier_during_recovery() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = LocalState::new(root.path());
    let app = supplied(
        Stack::new("app")
            .state(store.clone())
            .state_key(Secret::new([2; 32])),
        &Cloud::default(),
    );
    let opts = options();
    app.deploy(&opts).await?;
    let archive = app.export_state(&opts).await?;
    let stage = root.path().join("app/unit");
    let stop = stage.join("resources/Site.json.tmp");
    fs::create_dir(&stop)?;
    store
        .lock("app", "unit")
        .await?
        .replace_rows(&archive.rows)
        .await?;
    assert!(!stage.join("migration.json").exists());
    let committed: spelter::StateArchive =
        spelter::serde_json::from_slice(&fs::read(stage.join("restore.json"))?)?;
    assert_eq!(committed, archive);
    fs::remove_dir(stop)?;
    assert_eq!(app.export_state(&opts).await?, archive);
    Ok(())
}

#[tokio::test]
async fn conversion_discards_matching_and_different_digests_before_planning() -> Result<()> {
    use spelter::serde_json::{from_value, json, to_value};
    let mut outcomes = Vec::new();
    for prior in [SUPPLIED, "another value"] {
        let store = spelter::MemoryState::new();
        let cloud = Cloud::default();
        let opts = options();
        let stack = || Stack::new("app").state(store.clone());
        let plain = supplied(stack(), &cloud);
        plain.deploy(&opts).await?;
        // Even a provider that normally ignores changes to this field must
        // receive the current secret once before the seal can be confirmed.
        cloud.0.lock().unwrap().ignore_token_changes = true;
        let mut archive = to_value(plain.export_state(&opts).await?)?;
        let digest = spelter_core::Seal::of("test-salt", &json!(prior));
        archive["rows"]["Site"]["current"]["inputs"]["props"]["token"]["$sealed"] =
            json!(digest.encoded());
        store
            .lock("app", "unit")
            .await?
            .replace_stage(&from_value(archive)?)
            .await?;
        let configured = || stack().state_key(Secret::new([4; 32]));
        supplied(configured(), &cloud)
            .protect_state(&opts, &plain.state_digest(&opts).await?)
            .await?;
        let app = supplied(configured(), &cloud);
        cloud.clear_log();
        app.rotate_state_key(&opts).await?;
        let before = app.export_state(&opts).await?;
        let plan = app.plan(&opts).await?.to_string();
        assert_eq!(plan.matches("Send its current value again").count(), 1);
        app.deploy(&opts).await?;
        assert!(cloud.log().contains(&"rotate Site".into()));
        let after = app.export_state(&opts).await?;
        assert_ne!(
            before.rows["Site"].current().inputs(),
            after.rows["Site"].current().inputs()
        );
        assert!(app.plan(&opts).await?.is_noop());
        outcomes.push((plan, cloud.log()));
    }
    assert_eq!(outcomes[0], outcomes[1]);
    Ok(())
}

#[tokio::test]
async fn a_remote_generator_requires_its_row_only_after_a_consumer_refers_to_it() -> Result<()> {
    use spelter::serde_json::{from_value, json, to_value};
    let issuer = Issuer::default();
    let cloud = Cloud::default();
    let store = spelter::MemoryState::new();
    let app = |issue| {
        Stack::new("remote")
            .state(store.clone())
            .state_key(Secret::new([2; 32]))
            .provide(issuer.clone())
            .provide(cloud.clone())
            .program(move |cx| async move {
                let mut consumer = Widget::new("Consumer").name("db");
                if issue {
                    let key = cx.add(Access::new("Key", "database"));
                    consumer = consumer.token(&key.credential);
                }
                cx.add(consumer);
                Ok(())
            })
    };
    let opts = options();
    app(false).deploy(&opts).await?;
    let app = app(true);
    assert_eq!(
        app.deploy(&opts).await?.action("Key"),
        Some(spelter::Action::Create)
    );
    let before = cloud.get("db").unwrap();
    let mut archive = app.export_state(&opts).await?;
    let mut pending = to_value(archive.rows.remove("Key").unwrap())?;
    pending["status"] = json!({"pending":"create"});
    pending["current"]["attrs"] = json!(null);
    pending["current"]
        .as_object_mut()
        .unwrap()
        .remove("encrypted_attrs");
    pending["current"].as_object_mut().unwrap().remove("access");
    cloud.clear_log();
    for reference in ["links", "current", "retired"] {
        let mut copy = to_value(&archive)?;
        let consumer = &mut copy["rows"]["Consumer"];
        if reference != "links" {
            consumer["links"] = json!([]);
        }
        if reference != "current" {
            consumer["current"]["upstream"] = json!([]);
        }
        if reference == "retired" {
            consumer["retired"] = json!([{
                "version":1,"instance":"previous","props":{},"attrs":{},"upstream":["Key"]
            }]);
        }
        let mut attempt: spelter::StateArchive = from_value(copy.clone())?;
        attempt
            .rows
            .insert("Key".into(), from_value(pending.clone())?);
        attempt.check("remote", "unit")?;
        store
            .lock("remote", "unit")
            .await?
            .replace_stage(&attempt)
            .await?;
        let error = app.plan(&opts).await.unwrap_err().to_string();
        assert!(
            error.contains("Consumer refers to an unconfirmed first create"),
            "{reference}: {error}"
        );
        assert_eq!(app.export_state(&opts).await?, attempt);
        assert_eq!(app.resources(&opts).await?.len(), 2);
        if reference == "current" {
            let mut observed = to_value(&attempt)?;
            observed["rows"]["Consumer"]["status"] = json!({"pending":"create"});
            for field in ["attrs", "access", "encrypted_attrs"] {
                observed["rows"]["Consumer"]["current"][field] = json!(null);
            }
            let unconfirmed: spelter::StateArchive = from_value(observed)?;
            let generates = |row: &spelter_core::Row| row.id() == "Key";
            assert!(spelter::StateArchive::refusals(&unconfirmed.rows, generates).is_empty());
            let mut history = to_value(&attempt)?;
            history["rows"]["Key"]["retired"] =
                json!([{"instance":"previous","props":{},"attrs":{}}]);
            let prior: spelter::StateArchive = from_value(history)?;
            assert!(spelter::StateArchive::refusals(&prior.rows, generates).is_empty());
        }
        store
            .lock("remote", "unit")
            .await?
            .replace_stage(&from_value(copy)?)
            .await?;
        for error in [
            app.plan(&opts).await.unwrap_err(),
            app.deploy(&opts).await.unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains("Consumer refers to missing generator Key"),
                "{reference}: {error}"
            );
        }
    }
    assert!(cloud.log().is_empty());
    assert_eq!(cloud.get("db").unwrap(), before);
    Ok(())
}

#[tokio::test]
async fn conversion_requires_the_pinned_stage_and_every_part_of_the_trusted_snapshot() -> Result<()>
{
    use spelter::serde_json::{from_value, json, to_value};
    let archive: spelter::StateArchive =
        spelter::serde_json::from_str(include_str!("fixtures/raw-337c41f.json"))?;
    let mut empty = to_value(&archive)?;
    empty["rows"]["First"]["current"]["instance"] = json!("");
    let empty: spelter::StateArchive = from_value(empty)?;
    assert!(
        spelter::StateArchive::refusals(&empty.rows, |_| false)["First"].contains("instance ID")
    );
    let digest = archive.digest()?;
    let mut other = archive.clone();
    other.stack = "another".into();
    assert_ne!(other.digest()?, digest);
    other = archive.clone();
    other.stage = "staging".into();
    assert_ne!(other.digest()?, digest);
    let store = spelter::MemoryState::new();
    let stack = || Stack::new("vault").state(store.clone());
    let pinned = stack()
        .state_key(Secret::new([7; 32]))
        .program(|_| async { Ok(()) });
    let opts = options();
    store.lock("vault", "unit").await?.restore(&archive).await?;
    assert_eq!(pinned.state_digest(&opts).await?, digest);
    assert!(
        pinned
            .protect_state(&spelter::Options::default(), &digest)
            .await
            .unwrap_err()
            .to_string()
            .contains("state protect requires an explicit --stage")
    );
    let wrong = digest.replacen("unit:", "staging:", 1);
    let error = pinned.protect_state(&opts, &wrong).await.unwrap_err();
    assert!(
        error.to_string().contains("differs from --stage"),
        "{error}"
    );
    pinned.protect_state(&opts, &digest).await?;
    let never = stack()
        .key_source_with(|| -> spelter::LocalKey {
            panic!("constructed a source before checking the pin")
        })
        .program(|_| async { Ok(()) });
    for change in ["id", "outputs", "public", "private", "inputs", "retired"] {
        let mut copy = to_value(&archive)?;
        let row = &mut copy["rows"]["First"];
        match change {
            "id" => {
                row["id"] = json!("Second");
                let renamed = row.take();
                copy["rows"] = json!({"Second": renamed});
            }
            "outputs" => copy["outputs"] = json!(null),
            "public" => row["retain"] = json!(true),
            "inputs" => row["current"]["inputs"]["props"]["label"] = json!("Second"),
            "retired" => row["retired"] = json!([{"instance":"old","props":{"label":"old"}}]),
            _ => row["current"]["encrypted_attrs"][1] = json!(42),
        }
        let changed = from_value(copy)?;
        store
            .lock("vault", "unit")
            .await?
            .replace_stage(&changed)
            .await?;
        for candidate in [&pinned, &never] {
            let error = candidate
                .protect_state(&opts, &digest)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("digest differs") && !error.contains("state protect"),
                "{change}: {error}"
            );
            let refusal = candidate.plan(&opts).await.unwrap_err().to_string();
            assert!(refusal.contains("original raw") && !refusal.contains("state protect"));
        }
        assert_eq!(
            spelter::StateArchive::read(&store, "vault", "unit").await?,
            changed
        );
    }
    store
        .lock("vault", "unit")
        .await?
        .replace_stage(&archive)
        .await?;
    assert!(pinned.plan(&opts).await.is_err());
    assert!(pinned.deploy(&opts).await.is_err());
    assert!(pinned.protect_state(&opts, "").await.is_err());
    assert_eq!(pinned.state_digest(&opts).await?, digest);
    Ok(())
}

#[tokio::test]
async fn obsolete_protection_names_the_incompatible_format_and_recovery() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = Stack::new("vault")
        .state(LocalState::new(dir.path()))
        .state_key(Secret::new([7; 32]))
        .program(|_| async { Ok(()) });
    let opts = options();
    app.deploy(&opts).await?;
    let mut archive = spelter::serde_json::to_value(app.export_state(&opts).await?)?;
    archive["format"] = "protected-v2".into();
    fs::write(
        dir.path().join("vault/unit/resources/$format.json"),
        br#""protected-v2""#,
    )?;
    for error in [
        app.plan(&opts).await.unwrap_err(),
        app.import_state(&opts, &spelter::serde_json::from_value(archive)?)
            .await
            .unwrap_err(),
    ] {
        let text = error.to_string();
        assert!(
            text.contains("protected-v2")
                && text.contains("cannot be converted")
                && text.contains("pre-v2 backup"),
            "{text}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn generator_attempts_require_history_or_disclose_the_new_secret() -> Result<()> {
    use spelter::serde_json::{Value, from_slice, json, to_vec};
    let opts = options();
    let dir = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let issuer = Issuer::default();
    let stack = || {
        Stack::new("vault")
            .state(LocalState::new(dir.path()))
            .provide(cloud.clone())
            .provide(issuer.clone())
            .state_key(Secret::new([2; 32]))
    };
    let app = stack().program(|cx| async move {
        let local = cx.add(Password::new("Gen").label("local"));
        let remote = cx.add(Access::new("Key", "database"));
        cx.add(Widget::new("User").name("local").token(&local.password));
        cx.add(
            Widget::new("Client")
                .name("remote")
                .token(&remote.credential),
        );
        Ok(())
    });
    let notice = "Generate a new secret.";
    let plan = app.plan(&opts).await?;
    assert_eq!(plan.to_string().matches(notice).count(), 2);
    app.deploy(&opts).await?;
    cloud.clear_log();
    for id in ["Key", "Gen"] {
        let path = dir.path().join(format!("vault/unit/resources/{id}.json"));
        let original = fs::read(&path)?;
        let mut row: Value = from_slice(&original)?;
        let old = row["current"].clone();
        row["current"]
            .as_object_mut()
            .unwrap()
            .remove("encrypted_attrs");
        for status in [
            json!("live"),
            json!({"pending":"update"}),
            json!({"pending":"create"}),
        ] {
            row["status"] = status;
            for attrs in [Value::Null, old["attrs"].clone()] {
                row["current"]["attrs"] = attrs;
                fs::write(&path, to_vec(&row)?)?;
                for error in [
                    app.plan(&opts).await.unwrap_err(),
                    app.deploy(&opts).await.unwrap_err(),
                ] {
                    let message = error.to_string();
                    assert!(message.contains(&format!("state delete {id}")), "{message}");
                }
            }
        }
        fs::write(path, original)?;
    }
    assert!(cloud.log().is_empty());
    assert!(!app.plan(&opts).await?.to_string().contains(notice));
    let path = dir.path().join("vault/unit/resources/Gen.json");
    let mut row: Value = from_slice(&fs::read(&path)?)?;
    let prior = &row["current"];
    row["retired"] = json!([{"instance":prior["instance"],"props":prior["inputs"]["props"],"attrs":prior["attrs"]}]);
    row["current"]["instance"] = json!("next");
    row["current"]["attrs"] = Value::Null;
    row["current"]
        .as_object_mut()
        .unwrap()
        .remove("encrypted_attrs");
    row["status"] = json!({"pending":"replace"});
    fs::write(&path, to_vec(&row)?)?;
    let change = app.plan(&opts).await?.change("Gen").unwrap().clone();
    assert_eq!(change.action, spelter::Action::Replace);
    assert!(change.render(false).contains(notice));
    let mut conditional = change;
    conditional.conditional = true;
    assert!(
        conditional
            .render(false)
            .contains("May generate a new secret.")
    );
    app.deploy(&opts).await?;
    assert!(app.plan(&opts).await?.is_noop());
    Ok(())
}

#[tokio::test]
async fn adopting_a_generator_discloses_the_new_secret() -> Result<()> {
    let issuer = Issuer::default();
    *issuer.0.lock().unwrap() = Some(PublicIssued {
        owner: "foreign".into(),
        label: "database".into(),
    });
    let app = Stack::new("remote")
        .state(spelter::MemoryState::new())
        .provide(issuer)
        .state_key(Secret::new([2; 32]))
        .program(|cx| async move {
            cx.add(Access::new("Key", "database").adopt());
            Ok(())
        });
    let plan = app.plan(&options()).await?;
    assert_eq!(plan.change("Key").unwrap().action, spelter::Action::Adopt);
    assert!(plan.to_string().contains("Generate a new secret."));
    Ok(())
}

#[tokio::test]
async fn a_refused_generator_and_its_consumer_can_be_recovered_without_editing_state() -> Result<()>
{
    for yes in [false, true] {
        recover_consumer(yes).await?;
    }
    Ok(())
}

async fn recover_consumer(yes: bool) -> Result<()> {
    use spelter::serde_json::{Value, from_slice, json, to_vec};
    let root = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let opts = options();
    let app = program(root.path(), &cloud, Some(7), "First");
    app.deploy(&opts).await?;
    let (_, review) = app.save_plan(&opts).await?;
    let path = root.path().join("vault/unit/resources/First.json");
    let mut row: Value = from_slice(&fs::read(&path)?)?;
    row["status"] = json!({"pending":"create"});
    row["current"]["attrs"] = Value::Null;
    row["current"]["encrypted_attrs"] = Value::Null;
    row["current"]["access"] = Value::Null;
    row["protect"] = json!(true);
    fs::write(&path, to_vec(&row)?)?;
    cloud.clear_log();
    for error in [
        app.plan(&opts).await.unwrap_err(),
        app.deploy(&opts).await.unwrap_err(),
        app.destroy(&opts).await.unwrap_err(),
        app.drift(&opts).await.unwrap_err(),
        app.repair(&opts).await.unwrap_err(),
        app.apply_saved(&review, review.digest(), false)
            .await
            .unwrap_err(),
    ] {
        let msg = error.to_string();
        assert!(
            msg.contains("Consumer refers to an unconfirmed first create")
                && msg.contains("state delete First --stage unit"),
            "{msg}"
        );
    }
    assert!(cloud.log().is_empty());
    assert_eq!(app.resources(&opts).await?.len(), 2);
    assert!(app.state_protection(&opts).await?.is_some());
    let archive = app.export_state(&opts).await?;
    let prompt = archive.forget_question("First", true, true)?;
    for words in [
        "Test.Password",
        "no longer be managed",
        "revoke",
        "state delete Consumer",
        "--adopt",
    ] {
        assert!(prompt.contains(words), "{prompt}");
    }
    app.forget_state(&opts, "First").await?;
    assert_eq!(app.resources(&opts).await?.len(), 1);
    let error = app.deploy(&opts).await.unwrap_err().to_string();
    assert!(
        error.contains("state delete Consumer") && error.contains("deploy --adopt"),
        "{error}"
    );
    app.forget_state(&opts, "Consumer").await?;
    assert!(app.resources(&opts).await?.is_empty());
    let adopt = spelter::Options {
        adopt: true,
        ..opts.clone()
    };
    let plan = app.plan(&adopt).await?;
    assert!(plan.to_string().contains("Generate a new secret."));
    assert_eq!(
        plan.change("Consumer").unwrap().action,
        spelter::Action::Create
    );
    let before = cloud.get("db").unwrap();
    let result = if yes {
        let run = || app.deploy_with(&adopt, &spelter::Silent, &spelter::ApprovePlanned);
        let error = run().await.unwrap_err().to_string();
        assert!(
            error.contains("stopped before taking ownership") && error.contains("Deploy again"),
            "{error}"
        );
        assert_eq!(cloud.get("db").unwrap(), before);
        let rows = app.resources(&opts).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id(), "First");
        let again = app.plan(&adopt).await?;
        assert_eq!(
            again.change("Consumer").unwrap().action,
            spelter::Action::Adopt
        );
        assert!(!again.to_string().contains("Generate a new secret."));
        run().await?
    } else {
        app.deploy(&adopt).await?
    };
    assert_eq!(result.action("Consumer"), Some(spelter::Action::Adopt));
    assert_ne!(before.owner, cloud.get("db").unwrap().owner);
    assert_eq!(result.output::<Secret>("value")?.expose(), VALUE);
    assert_eq!(cloud.names(), ["db"]);
    assert_eq!(cloud.get("db").unwrap().token.as_deref(), Some(VALUE));
    assert_eq!(app.resources(&opts).await?.len(), 2);
    assert!(app.plan(&opts).await?.is_noop());
    Ok(())
}

#[derive(Default, Clone)]
struct Keyring(std::sync::Arc<std::sync::Mutex<Credentials>>);

#[derive(Default)]
struct Credentials {
    live: Vec<(String, String)>,
    issued: usize,
    fail_delete: bool,
    lose_reply: bool,
    hide: bool,
}

#[spelter::attrs]
struct Credential {
    id: String,
    owner: String,
    password: Secret,
}

#[spelter::resource("Test.Credential", attrs=Credential, provider=Keyring)]
struct AccountKey {
    #[prop(immutable)]
    revision: u32,
}

spelter::manages!(Keyring: AccountKey);

impl Provider<AccountKey> for Keyring {
    async fn observe(
        &self,
        req: Observe<'_, AccountKey>,
    ) -> Result<Option<Found<PublicCredential>>> {
        let keys = self.0.lock().unwrap();
        Ok(
            (!keys.hide && keys.live.iter().any(|(i, _)| i == req.identity.instance)).then(|| {
                Found::ours(PublicCredential {
                    id: format!("public-{}", req.identity.instance),
                    owner: req.identity.instance.to_owned(),
                })
            }),
        )
    }

    async fn apply(&self, req: Apply<'_, AccountKey>) -> Result<Credential> {
        let mut keys = self.0.lock().unwrap();
        let owner = req.identity.instance.to_owned();
        let password = if let Some(prior) = req.prior {
            prior.attrs.password.clone()
        } else {
            keys.issued += 1;
            let value = format!("issued-{}-{}", req.props.revision, keys.issued);
            keys.live.push((owner.clone(), value.clone()));
            if std::mem::take(&mut keys.lose_reply) {
                bail!("lost create reply")
            }
            Secret::new(value)
        };
        Ok(Credential {
            id: format!("public-{owner}"),
            owner,
            password,
        })
    }

    async fn delete(&self, req: Delete<'_, AccountKey>) -> Result<()> {
        let mut keys = self.0.lock().unwrap();
        if keys.fail_delete {
            bail!("interrupted deletion")
        }
        keys.live
            .retain(|(instance, _)| instance != req.identity.instance);
        Ok(())
    }
}

#[tokio::test]
async fn every_resumed_generator_retires_each_credential_it_previously_issued() -> Result<()> {
    use spelter::serde_json::{Value, from_slice, json, to_vec};
    for case in [
        "edited",
        "interrupted",
        "confirmed",
        "create",
        "replace",
        "unconfirmed deletion",
    ] {
        let keys = Keyring::default();
        let root = tempfile::tempdir()?;
        let cloud = Cloud::default();
        let opts = options();
        let app = |revision: Option<u32>| {
            Stack::new("vault")
                .state(LocalState::new(root.path()))
                .state_key(Secret::new([2; 32]))
                .provide(keys.clone())
                .provide(cloud.clone())
                .program(move |cx| async move {
                    if let Some(n) = revision {
                        let key = cx.add(AccountKey::new("Key").revision(n));
                        cx.add(Widget::new("Client").name("db").token(&key.password));
                    }
                    Ok(())
                })
        };
        let target = app(Some(2));
        if case == "replace" {
            app(Some(1)).deploy(&opts).await?;
        }
        if matches!(case, "create" | "replace" | "unconfirmed deletion") {
            keys.0.lock().unwrap().lose_reply = true;
            assert!(
                target
                    .deploy(&opts)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("lost create reply")
            );
        } else {
            target.deploy(&opts).await?;
        }
        if matches!(case, "edited" | "confirmed") {
            let path = root.path().join("vault/unit/resources/Key.json");
            let mut row: Value = from_slice(&fs::read(&path)?)?;
            row["status"] = json!({"pending":"delete"});
            fs::write(&path, to_vec(&row)?)?;
            keys.0.lock().unwrap().hide = case == "confirmed";
        }
        if matches!(case, "interrupted" | "unconfirmed deletion") {
            keys.0.lock().unwrap().fail_delete = true;
            let error = app(None).deploy(&opts).await.unwrap_err();
            assert!(
                error.to_string().contains("interrupted deletion"),
                "{error}"
            );
            keys.0.lock().unwrap().fail_delete = false;
        }
        let previous = keys.0.lock().unwrap().live.clone();
        let plan = target.plan(&opts).await?;
        let change = plan.change("Key").unwrap();
        assert_eq!(
            change
                .render(false)
                .matches("Generate a new secret.")
                .count(),
            1
        );
        assert_eq!(change.removals.len(), previous.len(), "{case}: {plan}");
        for (old, _) in &previous {
            assert!(
                change
                    .removals
                    .iter()
                    .any(|removal| &removal.instance == old
                        && removal.disposition == spelter_engine::Disposition::AfterDeployment)
            );
        }
        target.deploy(&opts).await?;
        keys.0.lock().unwrap().hide = false;
        let live = keys.0.lock().unwrap().live.clone();
        assert_eq!(live.len(), 1, "{case}");
        assert!(!previous.iter().any(|(old, _)| old == &live[0].0));
        assert_eq!(cloud.get("db").unwrap().token.as_ref(), Some(&live[0].1));
        assert_eq!(
            target.export_state(&opts).await?.rows["Key"]
                .current()
                .instance(),
            live[0].0
        );
        assert!(target.plan(&opts).await?.is_noop(), "{case}");
    }
    Ok(())
}

#[tokio::test]
async fn a_protected_generator_never_replaces_a_credential_whose_secret_is_missing() -> Result<()> {
    use spelter::serde_json::{Value, from_slice, json, to_vec};
    for lost_reply in [true, false] {
        let keys = Keyring::default();
        keys.0.lock().unwrap().lose_reply = lost_reply;
        let root = tempfile::tempdir()?;
        let opts = options();
        let app = Stack::new("vault")
            .state(LocalState::new(root.path()))
            .state_key(Secret::new([2; 32]))
            .provide(keys.clone())
            .program(|cx| async move {
                cx.add(AccountKey::new("Key").revision(1).protect());
                Ok(())
            });
        let path = root.path().join("vault/unit/resources/Key.json");
        if lost_reply {
            assert!(
                app.deploy(&opts)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("lost create reply")
            );
        } else {
            app.deploy(&opts).await?;
            let mut row: Value = from_slice(&fs::read(&path)?)?;
            row["status"] = json!({"pending":"create"});
            for field in ["attrs", "access", "encrypted_attrs"] {
                row["current"][field] = Value::Null;
            }
            fs::write(&path, to_vec(&row)?)?;
        }
        let before = app.export_state(&opts).await?;
        let live = keys.0.lock().unwrap().live.clone();
        assert_eq!(live.len(), 1);
        let id = format!("public-{}", live[0].0);
        for error in [
            app.plan(&opts).await.unwrap_err(),
            app.deploy(&opts).await.unwrap_err(),
            app.deploy(&opts).await.unwrap_err(),
        ] {
            let msg = error.to_string();
            for text in [
                "Key",
                &id,
                "protected generator",
                "no record of its secret",
                "If nothing uses it, revoke",
                "cargo spelter deploy --stage unit",
                "If anything uses it",
                "lost or changed",
                "Do not revoke",
                "trusted backup",
            ] {
                assert!(msg.contains(text), "{msg}");
            }
            assert!(!msg.contains(&live[0].1) && !msg.contains("without protection"));
        }
        assert!(app.forget_state(&opts, "Key").await.is_err());
        assert_eq!(app.export_state(&opts).await?, before);
        assert_eq!(keys.0.lock().unwrap().live, live);
        if lost_reply {
            keys.0.lock().unwrap().live.clear();
            app.deploy(&opts).await?;
            assert!(app.plan(&opts).await?.is_noop());
            assert!(app.export_state(&opts).await?.rows["Key"].protect());
            let keys = keys.0.lock().unwrap();
            assert_eq!(keys.live.len(), 1);
            assert_ne!(keys.live[0].1, live[0].1);
        }
    }
    Ok(())
}

#[derive(Default, Clone)]
struct InState(std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[spelter::resource("Test.LocalPassword", attrs=Generated, provider=InState)]
struct LocalPassword {
    label: String,
}

spelter::manages!(InState: LocalPassword);

impl Provider<LocalPassword> for InState {
    fn observation(&self) -> spelter::Observation {
        spelter::Observation::StateOnly
    }

    fn physical_key(
        &self,
        identity: spelter::Identity<'_>,
        _: &LocalPasswordProps,
    ) -> Result<String> {
        Ok(identity.id.to_owned())
    }

    async fn observe(
        &self,
        _: Observe<'_, LocalPassword>,
    ) -> Result<Option<Found<PublicGenerated>>> {
        Ok(None)
    }

    async fn apply(&self, request: Apply<'_, LocalPassword>) -> Result<Generated> {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Generated {
            label: request.props.label.clone(),
            password: Secret::new(format!("stored-{n}")),
        })
    }

    async fn delete(&self, _: Delete<'_, LocalPassword>) -> Result<()> {
        bail!("interrupted local removal")
    }
}

#[tokio::test]
async fn a_password_kept_only_in_state_resumes_at_the_same_address() -> Result<()> {
    let source = InState::default();
    let state = spelter::MemoryState::new();
    let cloud = Cloud::default();
    let app = |declare| {
        Stack::new("vault")
            .state(state.clone())
            .state_key(Secret::new([2; 32]))
            .provide(source.clone())
            .provide(cloud.clone())
            .program(move |cx| async move {
                if declare {
                    let key = cx.add(LocalPassword::new("Gen").label("local"));
                    cx.add(Widget::new("Client").name("db").token(&key.password));
                }
                Ok(())
            })
    };
    let opts = options();
    let desired = app(true);
    desired.deploy(&opts).await?;
    let before = desired.export_state(&opts).await?;
    assert_eq!(cloud.get("db").unwrap().token.as_deref(), Some("stored-0"));
    assert!(
        app(false)
            .deploy(&opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("interrupted local removal")
    );
    let plan = desired.plan(&opts).await?;
    let change = plan.change("Gen").unwrap();
    assert!(change.removals.is_empty());
    assert_eq!(
        change
            .render(false)
            .matches("Generate a new secret.")
            .count(),
        1
    );
    assert_ne!(plan.change("Client").unwrap().action, spelter::Action::Noop);
    desired.deploy(&opts).await?;
    let after = desired.export_state(&opts).await?;
    assert_eq!(
        before.rows["Gen"].current().instance(),
        after.rows["Gen"].current().instance()
    );
    assert!(after.rows["Gen"].retired().is_empty());
    assert!(after.rows["Gen"].current().encrypted_attrs().is_some());
    assert_eq!(cloud.get("db").unwrap().token.as_deref(), Some("stored-1"));
    assert!(desired.plan(&opts).await?.is_noop());
    Ok(())
}

#[tokio::test]
async fn authentication_failure_takes_precedence_over_a_row_refusal() -> Result<()> {
    use spelter::serde_json::{Value, from_slice, json, to_vec};
    let root = tempfile::tempdir()?;
    let cloud = Cloud::default();
    let opts = options();
    let app = program(root.path(), &cloud, Some(7), "First");
    app.deploy(&opts).await?;
    let (_, review) = app.save_plan(&opts).await?;
    let path = root.path().join("vault/unit/resources/First.json");
    let mut row: Value = from_slice(&fs::read(&path)?)?;
    row["status"] = json!({"pending":"create"});
    row["current"]["instance"] = json!("changed");
    let damaged = to_vec(&row)?;
    fs::write(&path, &damaged)?;
    cloud.clear_log();
    for error in [
        app.plan(&opts).await.unwrap_err(),
        app.deploy(&opts).await.unwrap_err(),
        app.destroy(&opts).await.unwrap_err(),
        app.drift(&opts).await.unwrap_err(),
        app.repair(&opts).await.unwrap_err(),
        app.apply_saved(&review, review.digest(), false)
            .await
            .unwrap_err(),
        app.resources(&opts).await.unwrap_err(),
        app.export_state(&opts).await.unwrap_err(),
        app.state_protection(&opts).await.unwrap_err(),
        app.forget_state(&opts, "First").await.unwrap_err(),
    ] {
        let msg = error.to_string();
        assert!(
            msg.contains("authenticate") && msg.contains("backup") && !msg.contains("state delete"),
            "{msg}"
        );
    }
    assert!(cloud.log().is_empty());
    assert_eq!(fs::read(path)?, damaged);
    Ok(())
}
