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
    struct ArchiveDeps {
        history: s3::GetObjectVersion<notes::Notes>,
    }
    async fn lookup(deps: &ArchiveDeps, version: String) -> Result<Vec<u8>, lambda::Error> {
        Ok(deps.history.get("entry", &version).await?)
    }

    let report = Stack::new("demo")
        .program(|cx| async move {
            cx.add(lambda::Function::new("Archive").handler(lookup));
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
        // Each function's log group is in its scope.
        let logs = doc.resource(&format!("{tenant}/ApiLogs")).unwrap();
        assert_eq!(logs.kind, "AWS.Logs.LogGroup");
    }
    // Two buckets, two functions and their two log groups.
    assert_eq!(doc.resources.len(), 6);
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
        // Nothing on the way to the root adds Notes for this one, so it
        // uses the bucket at the root.
        ("Private/Api", "Notes"),
    ] {
        let api = doc.resources.iter().find(|r| r.id == id).unwrap();
        assert_eq!(api.upstream().into_iter().collect::<Vec<_>>(), [bucket]);
        assert_eq!(api.inputs.given["write"].on, [bucket]);
    }
    // Two buckets, three functions and their three log groups.
    assert_eq!(doc.resources.len(), 8);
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
    // One bucket, two functions and their two log groups.
    assert_eq!(doc.resources.len(), 5);
    assert_eq!(doc.resource("Notes").unwrap().kind, "AWS.S3.Bucket");
    for id in ["Alice/Api", "Bob/Api"] {
        let api = doc.resource(id).unwrap();
        assert_eq!(api.inputs.given["read"].on, ["Notes"]);
        assert_eq!(api.inputs.given["write"].on, ["Notes"]);
    }
}

/// The reviewer's case: one declared bucket, functions in two scopes, and
/// the root adds it. Moving a function into a scope keeps its bucket, and
/// the order of the calls does not matter.
#[tokio::test]
async fn functions_in_scopes_share_the_bucket_the_root_adds_in_either_order() {
    for root_first in [true, false] {
        let app = Stack::new("demo").program(move |cx| async move {
            if root_first {
                cx.add(notes::Notes);
            }
            cx.scope("api").add(notes::api());
            cx.scope("admin").add(notes::api());
            if !root_first {
                cx.add(notes::Notes);
            }
            Ok(())
        });
        let doc = app.document(&Options::stage("test")).await.unwrap();
        let buckets: Vec<_> = doc
            .resources
            .iter()
            .filter(|r| r.kind == "AWS.S3.Bucket")
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(buckets, ["Notes"], "root first: {root_first}");
        for id in ["api/Api", "admin/Api"] {
            let api = doc.resource(id).unwrap();
            for grant in ["read", "write"] {
                assert_eq!(api.inputs.given[grant].on, ["Notes"]);
            }
        }
    }
}
