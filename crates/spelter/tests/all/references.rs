use crate::common;
use common::{Cloud, Widget, options};
use spelter::prelude::*;
use spelter::{Action, MemoryState, Options};

#[tokio::test]
async fn read_across_stages_and_stacks_and_destroy_only_the_consumer() {
    let cloud = Cloud::default();
    let state = MemoryState::new();
    let owner = |size: u32| {
        Stack::new("source")
            .provide(cloud.clone())
            .state(state.clone())
            .program(move |cx| async move {
                let bucket = cx.add(Widget::new("Data").size(size));
                Ok(outputs! { capacity: bucket.size })
            })
    };
    let upstream = Options::stage("prod");
    owner(2).deploy(&upstream).await.unwrap();
    let borrowed = Stack::new("consumer")
        .provide(cloud.clone())
        .state(state.clone())
        .program(|cx| async move {
            let source = StackRef::new("source", "prod");
            let data = source.resource::<Widget>("Data");
            let client = cx.add(
                Widget::new("Consumer")
                    .label(data.name)
                    .size(source.output::<u32>("capacity")),
            );
            Ok(outputs! { size: client.size })
        });
    let doc = borrowed.document(&options()).await.unwrap();
    assert_eq!(doc, spelter::Document::read(&doc.write()).unwrap());
    assert_eq!(doc.resources.len(), 1);
    assert_eq!(
        borrowed
            .deploy(&options())
            .await
            .unwrap()
            .output::<u32>("size")
            .unwrap(),
        2
    );
    owner(8).deploy(&upstream).await.unwrap();
    assert_eq!(
        borrowed
            .deploy(&options())
            .await
            .unwrap()
            .output::<u32>("size")
            .unwrap(),
        8
    );
    assert!(borrowed.plan(&options()).await.unwrap().is_noop());
    borrowed.destroy(&options()).await.unwrap();
    assert_eq!(cloud.names().len(), 1);
    assert!(owner(8).plan(&upstream).await.unwrap().is_noop());
}

#[tokio::test]
async fn output_only_stages_export_public_values_and_refuse_sealed_ones() {
    let state = MemoryState::new();
    let owner = Stack::new("demo")
        .state_key(spelter::Secret::new([7; 32]))
        .state(state.clone())
        .program(|_| async {
            Ok(outputs! { label:"test", secret:Secret::new("hidden".to_owned()) })
        });
    owner.deploy(&Options::stage("prod")).await.unwrap();
    let read = |field: &'static str| {
        Stack::new("demo")
            .state(state.clone())
            .program(move |_| async move {
                Ok(outputs! { result:StackRef::new("demo","prod").output::<String>(field) })
            })
    };
    assert_eq!(
        read("label")
            .deploy(&options())
            .await
            .unwrap()
            .output::<String>("result")
            .unwrap(),
        "test"
    );
    for key in ["missing", "secret"] {
        let error = read(key).plan(&options()).await.unwrap_err().to_string();
        assert!(!error.contains("hidden"));
        assert!(error.contains(key), "{error}");
    }
}

#[tokio::test]
async fn a_lookup_cannot_be_adopted_or_collected_even_by_an_adopting_stack() {
    let cloud = Cloud::default();
    cloud.insert_foreign("shared");
    let app = Stack::new("test")
        .provide(cloud.clone())
        .state(MemoryState::new())
        .program(|cx| async move {
            let external = cx.lookup(Widget::new("Shared").name("shared"));
            cx.add(Widget::new("Reader").label(&external.name));
            Ok(outputs! { name:external.name })
        });
    let options = Options {
        adopt: true,
        ..options()
    };
    let deployment = app.deploy(&options).await.unwrap();
    assert_eq!(deployment.action("Shared"), Some(Action::Read));
    assert_eq!(deployment.output::<String>("name").unwrap(), "shared");
    assert_eq!(app.resources(&options).await.unwrap().len(), 1);
    assert!(app.plan(&options).await.unwrap().is_noop());
    app.destroy(&options).await.unwrap();
    assert_eq!(cloud.names(), ["shared"]);
    assert_eq!(cloud.get("shared").unwrap().owner, None);
}
