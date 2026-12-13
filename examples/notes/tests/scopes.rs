//! Inspect the actual S3 grants without building a Lambda or contacting AWS.
use spelter::{Options, Stack};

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
