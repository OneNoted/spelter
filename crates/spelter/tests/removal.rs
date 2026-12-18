//! A type whose contents cannot be recreated is kept by default. A scope's
//! policy only makes that stronger, and the resource itself can say
//! otherwise.

use serde::Deserialize;
use spelter::prelude::*;
use spelter::{Apply, Data, Declaration, Delete, Found, Observe, Options, Provider};

#[derive(Clone, Default)]
struct Shelf;

spelter::manages!(Shelf: Volume);

#[spelter::attrs]
struct VolumeAttrs {
    name: String,
}

#[derive(Deserialize)]
struct VolumeProps {}

/// A volume: what it holds cannot be recreated.
struct Volume {
    declaration: Declaration,
}

impl Volume {
    fn new(id: &str) -> Self {
        Volume {
            declaration: Declaration::new(id),
        }
    }
}

impl Resource for Volume {
    const TYPE: &'static str = "Test.Volume";
    const ORIGIN: &'static str = "tests";
    type Props = VolumeProps;
    type Secrets = ();
    type Attrs = VolumeAttrs;
    type Provider = Shelf;

    fn declaration(&self) -> &Declaration {
        &self.declaration
    }

    fn declaration_mut(&mut self) -> &mut Declaration {
        &mut self.declaration
    }

    fn secrets(_: Data) -> Result<()> {
        Ok(())
    }

    fn default_removal(&self) -> RemovalPolicy {
        RemovalPolicy::Retain
    }
}

impl Provider<Volume> for Shelf {
    async fn observe(&self, _: Observe<'_, Volume>) -> Result<Option<Found<VolumeAttrs>>> {
        Ok(None)
    }

    async fn apply(&self, request: Apply<'_, Volume>) -> Result<VolumeAttrs> {
        Ok(VolumeAttrs {
            name: request.identity.physical_name(),
        })
    }

    async fn delete(&self, _: Delete<'_, Volume>) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_type_that_holds_data_is_kept_unless_the_resource_says_otherwise() {
    let app = Stack::new("test").program(|cx| async move {
        cx.add(Volume::new("Kept"));
        cx.with_removal_policy(RemovalPolicy::Destroy)
            .add(Volume::new("UnderDestroy"));
        cx.with_removal_policy(RemovalPolicy::Protect)
            .add(Volume::new("UnderProtect"));
        cx.add(Volume::new("Chosen").destroy());
        cx.with_removal_policy(RemovalPolicy::Protect)
            .add(Volume::new("ChosenUnderProtect").destroy());
        Ok(())
    });
    let document = app.document(&Options::stage("test")).await.unwrap();
    let policy = |id: &str| {
        let resource = document.resource(id).unwrap();
        (resource.on_removal.retains(), resource.protect)
    };
    assert_eq!(policy("Kept"), (true, false));
    // A scope that destroys does not destroy what the type keeps.
    assert_eq!(policy("UnderDestroy"), (true, false));
    assert_eq!(policy("UnderProtect"), (false, true));
    // The resource's own choice comes first.
    assert_eq!(policy("Chosen"), (false, false));
    assert_eq!(policy("ChosenUnderProtect"), (false, false));
}

/// The program's word to destroy comes only from `.destroy()` on the
/// resource itself: a scope's policy or a type's default is not that
/// word. A dev session is disposable by definition, so there every
/// resource is declared with it, protected or kept by its type or not, and
/// the session's cleanup deletes its stage with whatever is in it; but what
/// the program said to keep on the resource itself stays kept.
#[tokio::test]
async fn the_word_is_said_on_the_resource_or_by_a_dev_session() {
    use spelter::OnRemoval;
    let app = Stack::new("test").program(|cx| async move {
        cx.add(Volume::new("Kept"));
        cx.add(Volume::new("Chosen").destroy());
        cx.with_removal_policy(RemovalPolicy::Destroy)
            .add(Volume::new("UnderDestroy").destroy());
        cx.add(Volume::new("Retained").retain());
        cx.add(Volume::new("Protected").protect());
        cx.with_removal_policy(RemovalPolicy::Protect)
            .add(Volume::new("UnderProtect"));
        Ok(())
    });
    let document = app.document(&Options::stage("test")).await.unwrap();
    let word = |document: &spelter::Document, id: &str| {
        let resource = document.resource(id).unwrap();
        (resource.on_removal, resource.protect)
    };
    assert_eq!(word(&document, "Kept"), (OnRemoval::Retain, false));
    assert_eq!(word(&document, "Chosen"), (OnRemoval::Destroy, false));
    assert_eq!(word(&document, "UnderDestroy"), (OnRemoval::Destroy, false));
    assert_eq!(word(&document, "Retained"), (OnRemoval::Retain, false));
    assert_eq!(word(&document, "Protected"), (OnRemoval::Delete, true));
    assert_eq!(word(&document, "UnderProtect"), (OnRemoval::Delete, true));

    let dev = app.dev_document("dev").await.unwrap();
    assert_eq!(dev.resources.len(), document.resources.len());
    for resource in &dev.resources {
        let kept = resource.id == "Retained";
        assert_eq!(
            (resource.on_removal, resource.protect),
            (
                if kept {
                    OnRemoval::Retain
                } else {
                    OnRemoval::Destroy
                },
                false
            ),
            "{}",
            resource.id
        );
    }
}
