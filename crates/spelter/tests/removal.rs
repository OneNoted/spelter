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
