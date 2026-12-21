//! The version of a Worker that is running.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{version, worker::{Request, Response}};
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     version: version::Metadata,
//! }
//!
//! async fn fetch(deps: &ApiDeps, _: Request) -> Result<Response> {
//!     Ok(Response::ok(deps.version.id().to_owned()))
//! }
//! ```
//!
//! In local Wrangler the ID is a new random UUID each time the Worker
//! starts, the tag is empty and the timestamp is the start time.

use spelter::{Bindings, Grant, Scope};

use crate::binding::Allow;
use crate::worker::{Env, Worker};

/// Wrangler takes [one version metadata binding](https://developers.cloudflare.com/workers/runtime-apis/bindings/version-metadata/) per Worker.
const BINDING: &str = "VERSION";

/// The ID, tag and creation time of the [version](https://developers.cloudflare.com/workers/runtime-apis/bindings/version-metadata/) of the Worker
/// that is running. It reaches nothing; the plan shows one
/// `version_metadata` binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    id: String,
    tag: String,
    timestamp: String,
}

impl Bindings<Worker> for Metadata {
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        Ok(
            Grant::new("Cloudflare.Worker.VersionMetadata", BINDING.to_owned())
                .allow(Allow::binding(BINDING, "version_metadata", [])),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let binding = crate::binding::object(env, &name, "the version metadata")?;
        let field = |field: &str| {
            ::worker::js_sys::Reflect::get(&binding, &field.into())
                .ok()
                .and_then(|value| value.as_string())
                .ok_or_else(|| {
                    spelter::Error::invalid(format!("the binding {name} has no {field}"))
                })
        };
        Ok(Metadata {
            id: field("id")?,
            tag: field("tag")?,
            timestamp: field("timestamp")?,
        })
    }
}

impl Metadata {
    /// Metadata with these values, for a native test.
    pub fn new(id: &str, tag: &str, timestamp: &str) -> Self {
        Metadata {
            id: id.to_owned(),
            tag: tag.to_owned(),
            timestamp: timestamp.to_owned(),
        }
    }

    /// The version's UUID.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// `None` for a version without a tag.
    pub fn tag(&self) -> Option<&str> {
        Some(self.tag.as_str()).filter(|tag| !tag.is_empty())
    }

    /// When the version was created, as ISO 8601 text.
    pub fn timestamp(&self) -> &str {
        &self.timestamp
    }
}
