//! Inspect the actual S3 grants without building a Lambda or contacting AWS.
use spelter::serde_json::json;
use spelter::{Options, Stack};

#[tokio::test]
async fn reading_notes_does_not_authorize_historical_versions() {
    let graph = Stack::new("demo")
        .program(notes::stack)
        .graph(&Options::stage("test"))
        .await
        .unwrap();
    assert_eq!(graph.nodes["Api"].unpinned, ["zip"]);
    let report = graph.permissions();
    let read = &report.resources["Api"].access.bindings["read"];
    assert_eq!(read.as_array().unwrap().len(), 2);
    assert_eq!(read[0]["actions"], json!(["s3:GetObject"]));
    assert_eq!(read[1]["actions"], json!(["s3:ListBucket"]));
}

#[tokio::test]
async fn a_version_reader_needs_only_the_version_action_on_its_bucket() {
    use spelter_aws::{lambda, s3};

    #[derive(spelter::Bindings)]
    struct Archive {
        history: s3::GetObjectVersion<notes::Notes>,
    }
    async fn lookup(
        archive: &Archive,
        event: lambda::Event<String>,
    ) -> Result<Vec<u8>, lambda::Error> {
        Ok(archive.history.get("entry", &event.payload).await?)
    }

    let report = Stack::new("demo")
        .program(|cx| async move {
            cx.add(lambda::Function::new("Archive").events(lookup));
            Ok(())
        })
        .graph(&Options::stage("test"))
        .await
        .unwrap()
        .permissions();
    let access = &report.resources["Archive"].access;
    assert_eq!(access.bindings.len(), 1);
    assert_eq!(
        access.bindings["history"],
        json!([{
            "actions": ["s3:GetObjectVersion"],
            "effect": "Allow",
            "resources": [{ "$concat": [{ "$ref": ["Notes", "arn"] }, "/*"] }]
        }])
    );
}

#[tokio::test]
async fn each_copy_of_notes_uses_its_own_bucket() {
    let app = Stack::new("demo").program(|cx| async move {
        for name in ["Alice", "Bob"] {
            let tenant = cx.scope(name);
            tenant.add(notes::Notes);
            tenant.add(notes::api());
        }
        Ok(())
    });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    for tenant in ["Alice", "Bob"] {
        let api = doc
            .resources
            .iter()
            .find(|r| r.id == format!("{tenant}/Api"))
            .unwrap();
        for grant in ["read", "write"] {
            assert_eq!(api.inputs.given[grant].on, [format!("{tenant}/Notes")]);
        }
        assert_eq!(
            api.upstream().into_iter().collect::<Vec<_>>(),
            [format!("{tenant}/Notes")]
        );
    }
    assert_eq!(doc.resources.len(), 4);
}

#[tokio::test]
async fn sharing_a_bucket_is_explicit_and_does_not_affect_siblings() {
    let app = Stack::new("demo").program(|cx| async move {
        let shared = cx.add(spelter_aws::s3::Bucket::new("PublicNotes"));
        let public = cx.bind::<notes::Notes>(&shared);
        public.scope("Alice").add(notes::api());
        public.scope("Bob").add(notes::api());
        cx.scope("Private").add(notes::api());
        Ok(())
    });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    for (id, bucket) in [
        ("Alice/Api", "PublicNotes"),
        ("Bob/Api", "PublicNotes"),
        ("Private/Api", "Private/Notes"),
    ] {
        let api = doc.resources.iter().find(|r| r.id == id).unwrap();
        assert_eq!(api.upstream().into_iter().collect::<Vec<_>>(), [bucket]);
        assert_eq!(api.inputs.given["write"].on, [bucket]);
    }
    assert_eq!(doc.resources.len(), 5);
}

#[tokio::test]
async fn explicit_sharing_preserves_the_original_root_bucket_and_its_grants() {
    let app = Stack::new("demo").program(|cx| async move {
        let shared = cx.add(notes::Notes);
        let public = cx.bind::<notes::Notes>(&shared);
        public.scope("Alice").add(notes::api());
        public.scope("Bob").add(notes::api());
        Ok(())
    });
    let doc = app.document(&Options::stage("test")).await.unwrap();
    assert_eq!(doc.resources.len(), 3);
    assert_eq!(doc.resource("Notes").unwrap().kind, "AWS.S3.Bucket");
    for id in ["Alice/Api", "Bob/Api"] {
        let api = doc.resource(id).unwrap();
        assert_eq!(api.inputs.given["read"].on, ["Notes"]);
        assert_eq!(api.inputs.given["write"].on, ["Notes"]);
    }
}
