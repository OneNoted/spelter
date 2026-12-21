//! Workers Analytics Engine: data points a Worker writes to a dataset.
//!
//! A dataset is a type that implements [`Dataset`], naming the type of its
//! points, and a Worker writes to it through a [`Write`] field. A point's
//! type fixes which value goes in which column, which Cloudflare needs [in
//! the same order every time](https://developers.cloudflare.com/analytics/analytics-engine/get-started/).
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::analytics::{self, Blob, Dataset, Point, Write};
//! use spelter_cloudflare::worker::{Request, Response};
//!
//! pub struct Hits;
//!
//! impl Dataset for Hits {
//!     type Point = Hit;
//! }
//!
//! pub struct Hit {
//!     country: String,
//!     path: String,
//!     bytes: f64,
//! }
//!
//! impl Point for Hit {
//!     fn index(&self) -> Option<&str> {
//!         Some(&self.country)
//!     }
//!     fn blobs(&self) -> Vec<Blob<'_>> {
//!         vec![self.path.as_str().into()]
//!     }
//!     fn doubles(&self) -> Vec<f64> {
//!         vec![self.bytes]
//!     }
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     hits: Write<Hits>,
//! }
//!
//! async fn fetch(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     let country = request.headers().get("cf-ipcountry");
//!     let country = country.and_then(|c| c.to_str().ok()).unwrap_or_default().to_owned();
//!     deps.hits.write(&Hit { country, path: request.path().to_owned(), bytes: 0.0 })?;
//!     Ok(Response::ok(""))
//! }
//! ```
//!
//! The dataset of `Hits` in the stage `prod` of the stack `web` is
//! `web_prod_Hits_` and eight hex digits hashed from the three names, so no
//! two stages or stacks share one; the plan shows it. Cloudflare makes it on the first
//! write. Local Wrangler drops every write; with the `testing` feature,
//! [`Write::recording`] keeps them for a native test.

use std::marker::PhantomData;

use spelter::{Bindings, Grant, Input, Scope};

use crate::binding::{Allow, base_name, binding_name, claim};
use crate::worker::{Env, Worker};

/// A dataset, declared as a type, and the type of its points.
pub trait Dataset: 'static {
    type Point: Point;
}

/// One data point as columns. Cloudflare takes [one index, 20 blobs and 20
/// doubles](https://developers.cloudflare.com/analytics/analytics-engine/limits/), an index of
/// at most 96 bytes and at most 16 KB of blobs in all.
pub trait Point {
    /// What Cloudflare samples by.
    fn index(&self) -> Option<&str> {
        None
    }
    /// Text or bytes to group and filter by, as `blob1`, `blob2` and on.
    fn blobs(&self) -> Vec<Blob<'_>> {
        Vec::new()
    }
    /// Numbers, as `double1`, `double2` and on.
    fn doubles(&self) -> Vec<f64> {
        Vec::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blob<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
}

impl<'a> From<&'a str> for Blob<'a> {
    fn from(text: &'a str) -> Self {
        Blob::Text(text)
    }
}

impl<'a> From<&'a [u8]> for Blob<'a> {
    fn from(bytes: &'a [u8]) -> Self {
        Blob::Bytes(bytes)
    }
}

impl Blob<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Blob::Text(text) => text.as_bytes(),
            Blob::Bytes(bytes) => bytes,
        }
    }
}

/// A point as [`Write::recording`] keeps it, a blob of text as its UTF-8.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub index: Option<String>,
    pub blobs: Vec<Vec<u8>>,
    pub doubles: Vec<f64>,
}

/// The capability to write points to the dataset `D`, and no other.
pub struct Write<D> {
    backend: Backend,
    dataset: PhantomData<fn() -> D>,
}

enum Backend {
    Live(::worker::AnalyticsEngineDataset),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Recording(std::sync::Arc<std::sync::Mutex<Vec<Row>>>),
}

impl<D: Dataset> Bindings<Worker> for Write<D> {
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let path = std::any::type_name::<D>();
        let name = binding_name(base_name(path));
        let dataset = dataset(cx.stack(), cx.stage(), base_name(path));
        claim(cx, "datasets", &format!("the dataset {dataset}"), path)?;
        Ok(
            Grant::new("Cloudflare.Analytics.Write", name.clone()).allow(Allow::binding(
                &name,
                "analytics_engine",
                [("dataset", Input::from(dataset).erase())],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        use wasm_bindgen::JsCast;
        let binding = crate::binding::object(env, &name, "an Analytics Engine dataset")?;
        Ok(Write {
            backend: Backend::Live(binding.unchecked_into()),
            dataset: PhantomData,
        })
    }
}

pub(crate) fn dataset(stack: &str, stage: &str, name: &str) -> String {
    let hash = crate::binding::hash([stack, stage, name]) as u32;
    format!("{stack}_{stage}_{name}_{hash:08x}")
}

const LONGEST_INDEX: usize = 96;
const MOST_BLOBS: usize = 20;
const MOST_DOUBLES: usize = 20;
const LARGEST_BLOBS: usize = 16_000;

impl<D: Dataset> Write<D> {
    /// Keep every point written, for a native test to read with
    /// [`Write::written`].
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn recording() -> Self {
        Write {
            backend: Backend::Recording(Default::default()),
            dataset: PhantomData,
        }
    }

    /// What was written, in order. Empty for a live dataset.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn written(&self) -> Vec<Row> {
        match &self.backend {
            Backend::Recording(rows) => rows.lock().unwrap().clone(),
            Backend::Live(_) => Vec::new(),
        }
    }

    /// Cloudflare stores it in the background; a point over Cloudflare's
    /// limits is refused here.
    pub fn write(&self, point: &D::Point) -> spelter::Result<()> {
        let index = point.index();
        let blobs = point.blobs();
        let doubles = point.doubles();
        let size: usize = blobs.iter().map(|blob| blob.bytes().len()).sum();
        let refusal = if index.is_some_and(|index| index.len() > LONGEST_INDEX) {
            format!("an index is at most {LONGEST_INDEX} bytes")
        } else if blobs.len() > MOST_BLOBS {
            format!("a point has at most {MOST_BLOBS} blobs")
        } else if doubles.len() > MOST_DOUBLES {
            format!("a point has at most {MOST_DOUBLES} doubles")
        } else if size > LARGEST_BLOBS {
            format!("the blobs of a point are at most {LARGEST_BLOBS} bytes in all")
        } else {
            String::new()
        };
        if !refusal.is_empty() {
            return Err(spelter::Error::invalid(format!(
                "Analytics Engine refuses this point: {refusal}"
            )));
        }
        match &self.backend {
            Backend::Live(dataset) => {
                let mut point = ::worker::AnalyticsEngineDataPointBuilder::new()
                    .indexes(index.as_slice())
                    .doubles(doubles);
                for blob in blobs {
                    point = match blob {
                        Blob::Text(text) => point.add_blob(text),
                        Blob::Bytes(bytes) => point.add_blob(bytes),
                    };
                }
                point.write_to(dataset).map_err(crate::refusal::worker)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Recording(rows) => {
                rows.lock().unwrap().push(Row {
                    index: index.map(str::to_owned),
                    blobs: blobs.iter().map(|blob| blob.bytes().to_vec()).collect(),
                    doubles,
                });
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::dataset;

    #[test]
    fn a_dataset_name_is_unambiguous_across_stacks_stages_and_types() {
        assert_ne!(dataset("a_b", "c", "Hits"), dataset("a", "b_c", "Hits"));
        assert_ne!(
            dataset("same", "prod", "Api_Hits"),
            dataset("same", "prod_Api", "Hits")
        );
        let name = dataset("web", "prod", "Hits");
        let hash = name.strip_prefix("web_prod_Hits_").unwrap();
        assert!(
            hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "{name}"
        );
        assert_eq!(name, dataset("web", "prod", "Hits"));
    }
}
