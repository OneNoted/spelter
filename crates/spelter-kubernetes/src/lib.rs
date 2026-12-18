//! Declare Kubernetes resources beside a Rust application.
//!
//! Create an Axum service with `cargo spelter new kubernetes hello-web`.
//! Run `cargo spelter dev` in the generated directory to start it on a
//! disposable kind cluster. The starter keeps the handler, dependencies
//! and deployment in one Rust file.
//!
//! - A workload is a [`Deployment`], [`Job`] or [`CronJob`] given its code
//!   with `.handler(f)`, a plain `async fn` of what it is given, or an
//!   image with `.image(reference)`. A Deployment whose handler returns a
//!   `Router` is served; one that returns `()` runs as a process. Add it
//!   to a [`Namespace`] with `ns.add(...)`.
//! - Derive `spelter::Bindings` on what a handler is given. Bind
//!   [`Service<T>`](Service) for a declared Deployment's address,
//!   [`config_key!`] for a ConfigMap field or [`secret_key!`] for an
//!   existing Secret key.
//! - Choose a context with `Kubernetes::context` or `SPELTER_KUBE_CONTEXT`.
//!   The built-in declarations support offline graph inspection.
//!
//! The same `main` deploys the stack and runs in every pod. The image
//! build sets `--cfg spelter_function`, which leaves the Kubernetes client,
//! image tools and cluster credentials out of the pod's binary, and the
//! provider tells each pod which workload it is through `SPELTER_FUNCTION`.

// A pod's program builds its declarations and never reads them: it only
// looks for the workload it is.
#![cfg_attr(spelter_function, allow(dead_code))]

mod bindings;
#[doc(hidden)]
pub use bindings::service_grant;
pub use bindings::{Access, Endpoint, Pod, SecretKey, Serves, Service, connect};
mod runtime;
pub use runtime::shutdown;

mod cluster;
pub use cluster::Kubernetes;
mod manifest;
pub use manifest::{IntoManifest, Manifest, Object, ObjectAttrs, ObjectProps};
mod namespace;
pub use namespace::{Applied, Namespace};
mod workload;
pub use workload::{CronJob, Deployed, Deployment, Image, Job, NoHandler, Returns, Runs, Workload};
mod bundle;
pub use bundle::{Bundle, Chart};
mod image;
pub use image::{Delivery, DeliveryAttrs, DeliveryProps, RustImage};
mod credential;
pub use credential::{RandomSecret, RandomSecretAttrs, RandomSecretProps};

#[cfg(not(spelter_function))]
mod contents;
#[cfg(not(spelter_function))]
mod dev;
#[cfg(not(spelter_function))]
mod inspect;
#[cfg(not(spelter_function))]
mod kind;
#[cfg(not(spelter_function))]
mod logs;
#[cfg(not(spelter_function))]
mod object;
#[cfg(not(spelter_function))]
mod rollout;

spelter::manages!(Kubernetes: Object, Delivery, RandomSecret);

/// The SHA-256 of `bytes`, in hex: the same digest a deploy records for an
/// artifact. Uses the hardware-accelerated digest in deployer builds and
/// pure-Rust `sha2` inside pod binaries where `ring` is not linked.
#[cfg(not(spelter_function))]
fn sha(bytes: &[u8]) -> String {
    spelter::Artifact::content_digest(bytes)
}

#[cfg(spelter_function)]
fn sha(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_digest_is_the_one_a_deploy_records() {
        use sha2::Digest;
        for bytes in [&b""[..], b"links", &[0; 1000]] {
            let pure: String = sha2::Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert_eq!(super::sha(bytes), spelter::Artifact::content_digest(bytes));
            assert_eq!(pure, spelter::Artifact::content_digest(bytes));
        }
    }
}
