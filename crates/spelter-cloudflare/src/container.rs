//! [Cloudflare Containers](https://developers.cloudflare.com/containers/): a Linux image that runs beside each object of a
//! Durable Object class.

use spelter::Artifact;

/// What each container gets of a machine, as Cloudflare [names it](https://developers.cloudflare.com/containers/platform-details/limits/).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum InstanceType {
    /// 1/16 vCPU, 256 MiB of memory and 2 GB of disk.
    #[default]
    #[serde(rename = "lite")]
    Lite,
    /// 1/4 vCPU, 1 GiB of memory and 4 GB of disk.
    #[serde(rename = "basic")]
    Basic,
    /// 1/2 vCPU, 4 GiB of memory and 8 GB of disk.
    #[serde(rename = "standard-1")]
    Standard1,
    /// 1 vCPU, 6 GiB of memory and 12 GB of disk.
    #[serde(rename = "standard-2")]
    Standard2,
    /// 2 vCPU, 8 GiB of memory and 16 GB of disk.
    #[serde(rename = "standard-3")]
    Standard3,
    /// 4 vCPU, 12 GiB of memory and 20 GB of disk.
    #[serde(rename = "standard-4")]
    Standard4,
}

#[spelter::attrs]
pub struct ApplicationAttrs {
    pub id: String,
    pub name: String,
    /// What its containers run, or will when a rollout under way is through.
    pub image: String,
    /// `None` in local development.
    pub account_id: Option<String>,
}

/// What runs the containers of a Durable Object class. A Worker that hosts a
/// class with a container declares it; never declare it by hand.
///
/// A new image or instance type [rolls out](https://developers.cloudflare.com/containers/platform-details/rollouts/) to running containers after the
/// Worker's own code is live. The deploy says how far it is and waits up to
/// two minutes for it.
#[spelter::resource("Cloudflare.Container.Application", attrs = ApplicationAttrs, provider = crate::Cloudflare)]
pub struct Application {
    /// The Worker script that hosts the class.
    #[prop(required, immutable)]
    pub script: String,
    /// The Durable Object class.
    #[prop(required)]
    pub class: String,
    /// The digest of the image made of `executable`.
    #[prop(required)]
    pub image: String,
    /// A static executable for Linux on x86-64.
    #[prop(required)]
    pub executable: Artifact,
    /// `Lite` if omitted.
    pub instance: Option<InstanceType>,
    /// The most containers that run at once, 20 if omitted. Starting one more
    /// fails.
    pub max_instances: Option<u32>,
    /// Whether its containers may reach the internet.
    pub internet: bool,
}
