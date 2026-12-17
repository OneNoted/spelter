//! Declare Kubernetes resources beside a Rust application.
//!
//! Create an Axum service with `cargo spelter new kubernetes hello-web`.
//! Run `cargo spelter dev` in the generated directory to start it on a
//! disposable kind cluster. The starter keeps the handler, dependencies
//! and deployment in one Rust file.
//!
//! - Implement [`Server`] on an HTTP service or [`Process`] on a worker.
//!   The runtime [`dispatch!`] table is checked against the deployment.
//! - Derive `spelter::Bindings` to wire each workload. Bind [`Service`]
//!   for another server's address, [`config_key!`] for a ConfigMap field
//!   or [`secret_key!`] for an existing Secret key.
//! - Enable the default `deploy` feature for the stack. Choose a context
//!   with `Kubernetes::context` or `SPELTER_KUBE_CONTEXT`. The built-in
//!   declarations support offline graph inspection.
//! - Disable default features for the pod runtime to leave the Kubernetes
//!   client, image tools and cluster credentials out of the application.

mod bindings;
pub use bindings::{Access, Endpoint, Pod, SecretKey, Service, connect};
mod process;
pub use process::{Process, Server, shutdown};

#[doc(hidden)]
pub mod __private {
    pub use crate::process::table::{bytes, length};
    pub use crate::process::{Entry, dispatch_table};
    pub use spelter::{BindingContract, Bindings};
}

#[cfg(feature = "deploy")]
mod cluster;
#[cfg(feature = "deploy")]
mod inspect;
#[cfg(feature = "deploy")]
mod kind;
#[cfg(feature = "deploy")]
mod logs;
#[cfg(feature = "deploy")]
mod object;
#[cfg(feature = "deploy")]
mod rollout;

#[cfg(feature = "deploy")]
pub use cluster::Kubernetes;
#[cfg(feature = "deploy")]
pub use object::{Manifest, Object, ObjectAttrs, ObjectProps};

#[cfg(feature = "deploy")]
spelter::manages!(Kubernetes: Object, Delivery, RandomSecret);

#[cfg(feature = "deploy")]
fn sha(bytes: &[u8]) -> String {
    spelter::Artifact::content_digest(bytes)
}

#[cfg(feature = "deploy")]
mod namespace;
#[cfg(feature = "deploy")]
pub use namespace::Namespace;
#[cfg(feature = "deploy")]
mod workload;
#[cfg(feature = "deploy")]
pub use workload::{CronJob, Deployed, Deployment, Image, Job, Workload};
#[cfg(feature = "deploy")]
mod bundle;
#[cfg(feature = "deploy")]
pub use bundle::{Bundle, Chart};

#[cfg(feature = "deploy")]
mod image;
#[cfg(feature = "deploy")]
pub use image::{Delivery, DeliveryAttrs, DeliveryProps, RustImage};

#[cfg(feature = "deploy")]
mod credential;
#[cfg(feature = "deploy")]
pub use credential::{RandomSecret, RandomSecretAttrs, RandomSecretProps};
#[cfg(feature = "deploy")]
mod dev;
