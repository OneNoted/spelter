// Shared by the store tests. Only the way to revoke ownership is store-specific.
use spelter_core::{Attempt, ErrorKind, StateArchive, StateStore, Transition, Tree, step};

pub async fn check(
    store: &impl StateStore,
    stack: &str,
    stage: &str,
    revoke: impl Future<Output = ()>,
) {
    let row = step(
        None,
        Transition::Create {
            default_provider: false,
            id: "Owned".into(),
            kind: "Test.Thing".into(),
            origin: None,
            on_removal: spelter_core::OnRemoval::Delete,
            protect: false,
            generation: Attempt {
                version: 1,
                instance: "original".into(),
                naming_id: None,
                provider: Default::default(),
                destination: None,
                inputs: Default::default(),
                attrs: None,
                secret_inputs: Default::default(),
                upstream: vec![],
            },
        },
    )
    .unwrap()
    .unwrap();
    let mut archive = StateArchive::empty(stack, stage);
    archive.rows.insert(row.id().to_owned(), row.clone());
    archive.outputs = Some(Tree::from("successor"));

    let stale = store.lock(stack, stage).await.unwrap();
    let clear = stale.prepare_clear().unwrap();
    revoke.await;
    let writer = store.lock(stack, stage).await.unwrap();
    // A restore into an occupied stage would fail even without the fence.
    assert_eq!(
        stale.restore(&archive).await.unwrap_err().kind(),
        ErrorKind::Conflict
    );
    assert!(store.list(stack, stage).await.unwrap().is_empty());
    assert_eq!(store.outputs(stack, stage).await.unwrap(), None);
    writer.restore(&archive).await.unwrap();

    let changed = step(Some(&row), Transition::Delete).unwrap().unwrap();
    let other = Tree::from("stale");
    let empty = Default::default();
    for (name, write) in [
        ("put", stale.put(&changed)),
        ("remove", stale.remove(row.id())),
        ("replace_rows", stale.replace_rows(&empty)),
        ("put_outputs", stale.put_outputs(Some(&other))),
        ("clear outputs", stale.put_outputs(None)),
        ("prepared clear", clear),
        ("clear", stale.prepare_clear().unwrap()),
    ] {
        assert_eq!(
            write.await.unwrap_err().kind(),
            ErrorKind::Conflict,
            "{name}"
        );
        assert_eq!(
            store.list(stack, stage).await.unwrap(),
            std::slice::from_ref(&row),
            "{name}"
        );
        assert_eq!(
            store.outputs(stack, stage).await.unwrap(),
            archive.outputs,
            "{name}"
        );
    }
    // A stale release may itself report a conflict. It cannot release B.
    let _ = stale.release().await;
    assert!(store.lock(stack, stage).await.is_err());
    writer.prepare_clear().unwrap().await.unwrap();
    assert!(store.list(stack, stage).await.unwrap().is_empty());
    assert_eq!(store.outputs(stack, stage).await.unwrap(), None);
    writer.release().await.unwrap();
}
