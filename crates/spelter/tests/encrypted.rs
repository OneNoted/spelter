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
}

spelter::manages!(Generator: Password);

const VALUE: &str = "generated-value-for-this-test";
impl Provider<Password> for Generator {
    async fn observe(&self, _: Observe<'_, Password>) -> Result<Option<Found<Generated>>> {
        Ok(None)
    }
    async fn apply(&self, request: Apply<'_, Password>) -> Result<Generated> {
        let password = match request.prior {
            None => Secret::new(VALUE.to_owned()),
            Some(prior) => {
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
    let mut row = renamed
        .resources(&opts)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == "Second")
        .unwrap();
    let encrypted = row.current.encrypted_attrs.as_mut().unwrap();
    *encrypted.last_mut().unwrap() ^= 1;
    LocalState::new(&copy)
        .put("vault", "unit", &row)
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
    row.current.encrypted_attrs = None;
    LocalState::new(&copy)
        .put("vault", "unit", &row)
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
