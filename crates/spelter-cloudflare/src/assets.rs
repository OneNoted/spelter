//! Static assets: a directory of files Cloudflare serves for a Worker.
//!
//! [`Draft::assets`](crate::worker::Draft::assets) uploads the directory
//! with the Worker. Cloudflare answers a request for one of its files
//! [without running the Worker](https://developers.cloudflare.com/workers/static-assets/binding/), unless
//! [`Directory::worker_first`] names the path. A [`Files`] field fetches
//! them from code.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::assets::{Directory, Files, NotFound};
//! use spelter_cloudflare::worker::{Request, Response, Worker};
//!
//! declare! {
//!     pub Site: Worker<SiteDeps> = Worker::new("Site")
//!         .assets(Directory::new("public").not_found(NotFound::SinglePageApplication).worker_first(["/api/*"]))
//!         .handler(fetch);
//! }
//!
//! #[derive(Bindings)]
//! pub struct SiteDeps {
//!     files: Files,
//! }
//!
//! async fn fetch(deps: &SiteDeps, request: Request) -> Result<Response> {
//!     if request.path().starts_with("/api/") {
//!         return Ok(Response::ok("from the API"));
//!     }
//!     deps.files.fetch(request).await
//! }
//! ```

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use spelter::{Bindings, Grant, Scope};

use crate::binding::Allow;
use crate::worker::{Env, Request, Response, Target, Worker};

/// Cloudflare takes [one directory of assets](https://developers.cloudflare.com/workers/static-assets/binding/) per Worker, so one binding.
const BINDING: &str = "ASSETS";

/// The directory to upload, relative to the package, and how Cloudflare
/// serves it. Every file in it is public. A path with a part that starts
/// with a dot, and `_headers`, `_redirects` or `_worker.js`, are refused.
#[derive(Clone, Debug)]
pub struct Directory {
    #[cfg_attr(spelter_function, allow(dead_code))]
    pub(crate) path: PathBuf,
    pub(crate) handling: Handling,
}

/// How Cloudflare serves a Worker's assets, as its [upload](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/methods/update/) and Wrangler name it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handling {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    html_handling: Option<Html>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    not_found_handling: Option<NotFound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_worker_first: Option<Vec<String>>,
}

/// How a request for an HTML page is redirected or rewritten. Cloudflare's
/// [default](https://developers.cloudflare.com/workers/static-assets/routing/static-site-generation/) is `AutoTrailingSlash`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Html {
    AutoTrailingSlash,
    ForceTrailingSlash,
    DropTrailingSlash,
    None,
}

/// What a request that matches no file gets, as Cloudflare [serves a
/// site](https://developers.cloudflare.com/workers/static-assets/routing/static-site-generation/)
/// or a [single-page application](https://developers.cloudflare.com/workers/static-assets/routing/single-page-application/).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotFound {
    #[serde(rename = "none")]
    None,
    /// The nearest `404.html` up the path, with a 404.
    #[serde(rename = "404-page")]
    Page,
    /// `/index.html`, with a 200.
    #[serde(rename = "single-page-application")]
    SinglePageApplication,
}

impl Directory {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Directory {
            path: path.into(),
            handling: Handling::default(),
        }
    }

    pub fn html(mut self, html: Html) -> Self {
        self.handling.html_handling = Some(html);
        self
    }

    pub fn not_found(mut self, not_found: NotFound) -> Self {
        self.handling.not_found_handling = Some(not_found);
        self
    }

    /// Run the Worker first for these paths, such as `/api/*`, even where a
    /// file matches. A rule that starts with `!/` excludes paths and wins.
    pub fn worker_first<S: Into<String>>(mut self, rules: impl IntoIterator<Item = S>) -> Self {
        self.handling.run_worker_first = Some(rules.into_iter().map(Into::into).collect());
        self
    }
}

impl<P: Into<PathBuf>> From<P> for Directory {
    fn from(path: P) -> Self {
        Directory::new(path)
    }
}

impl Handling {
    // The rules Cloudflare takes for running the Worker first:
    // https://developers.cloudflare.com/api/resources/workers/subresources/scripts/methods/update/
    #[cfg(not(spelter_function))]
    pub(crate) fn refusal(&self) -> Option<String> {
        let rules = self.run_worker_first.as_deref()?;
        if rules.len() > 100 {
            return Some("give a Worker's assets at most 100 rules for running it first".into());
        }
        if let Some(rule) = rules
            .iter()
            .find(|rule| !rule.starts_with('/') && !rule.starts_with("!/"))
        {
            return Some(format!(
                "the rule {rule:?} for running the Worker first must start with / or !/"
            ));
        }
        if rules.iter().all(|rule| rule.starts_with('!')) {
            return Some(
                "the rules for running the Worker first need one that is not an exclusion".into(),
            );
        }
        None
    }
}

/// The capability to fetch the Worker's own static assets, bound as
/// `ASSETS`. The Worker needs [`Draft::assets`](crate::worker::Draft::assets).
///
/// A request that names only a path works, as with a
/// [`Service`](crate::worker::Service). Cloudflare applies the directory's
/// [`Handling`] to it.
///
/// With the `testing` feature, [`Files::directory`] gives one that serves
/// files from a directory, so a handler can be called in a native test.
pub struct Files(Target);

impl Bindings<Worker> for Files {
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        Ok(
            Grant::new("Cloudflare.Assets.Files", BINDING.to_owned()).allow(Allow::binding(
                BINDING,
                "assets",
                [],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        Ok(Files(Target::Live(env.assets(&name).map_err(|error| {
            spelter::Error::invalid(format!("the binding {name} is missing: {error}"))
        })?)))
    }
}

impl Files {
    /// Files served from `root`: the file at the request's path, its
    /// `index.html` for a path that ends in `/`, and a 404 otherwise. Anything
    /// but a `GET` or `HEAD` of a file gets a 405, as on Cloudflare. It applies
    /// no [`Handling`].
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn directory(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Files(Target::Answering(std::sync::Arc::new(
            move |request: Request| {
                let mut path = root.clone();
                let wanted = request.path().to_owned();
                let method = request.method().clone();
                let parts: Vec<&str> = wanted.split('/').filter(|part| !part.is_empty()).collect();
                let inside = parts.iter().all(|part| *part != "." && *part != "..");
                path.extend(&parts);
                if wanted.ends_with('/') {
                    path.push("index.html");
                }
                Box::pin(async move {
                    let Some(bytes) = inside.then(|| std::fs::read(&path).ok()).flatten() else {
                        return Ok(Response::new(http::StatusCode::NOT_FOUND, ""));
                    };
                    let bytes = match method {
                        http::Method::GET => bytes,
                        http::Method::HEAD => Vec::new(),
                        _ => return Ok(Response::new(http::StatusCode::METHOD_NOT_ALLOWED, "")),
                    };
                    let mut response = Response::new(http::StatusCode::OK, bytes);
                    let mime = mime_guess::from_path(&path).first_or_octet_stream();
                    if let Ok(value) = mime.as_ref().parse() {
                        response
                            .headers_mut()
                            .insert(http::header::CONTENT_TYPE, value);
                    }
                    Ok(response)
                })
            },
        )))
    }

    pub async fn fetch(&self, request: Request) -> spelter::Result<Response> {
        self.0.fetch(request).await
    }

    /// A `GET` of `path`, such as `/index.html`.
    pub async fn get(&self, path: &str) -> spelter::Result<Response> {
        self.fetch(Request::get(path)).await
    }
}
