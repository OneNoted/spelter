//! Vectorize: an index the provider creates, and the capability to use it.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{ai, vectorize, worker::{Request, Response}};
//!
//! declare! {
//!     pub Docs: vectorize::Index = vectorize::Index::new("Docs", 768u32, vectorize::Metric::Cosine);
//! }
//!
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     ai: ai::Run,
//!     docs: vectorize::Vectors<Docs>,
//! }
//!
//! async fn nearest(deps: &ApiDeps, request: Request) -> Result<Response> {
//!     let text = request.text().await?;
//!     let vector = deps.ai.model("@cf/baai/bge-base-en-v1.5").embed(&text).await?;
//!     let matches = deps.docs.query(&vector, 3).await?;
//!     Ok(Response::ok(matches.into_iter().map(|m| m.id).collect::<Vec<_>>().join(",")))
//! }
//! ```

use std::collections::BTreeMap;
use std::marker::PhantomData;

use ::worker::js_sys::{Promise, futures::JsFuture};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use spelter::prelude::*;
use spelter::{Bindings, Grant, Input};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::ai::encode;
use crate::binding::{Allow, binding_name_of};
use crate::worker::{Env, Worker};

/// How an index compares vectors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Metric {
    #[default]
    Cosine,
    Euclidean,
    DotProduct,
}

/// What a deployed index reports.
#[spelter::attrs]
pub struct IndexAttrs {
    /// The index's name, which a binding names.
    pub name: String,
    /// The account it is in. `None` in local Wrangler.
    #[serde(default)]
    pub account_id: Option<String>,
    /// The metadata properties queries can filter on, and their types.
    #[serde(default)]
    pub metadata_indexes: BTreeMap<String, MetadataType>,
    /// When Cloudflare created it, as Cloudflare reports it. An index of
    /// the same name created at another time is another index. `None` in
    /// local Wrangler.
    #[serde(default)]
    pub created: Option<String>,
}

/// The type of a metadata property an index filters on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MetadataType {
    String,
    Number,
    Boolean,
}

/// A Vectorize v2 index.
#[spelter::resource("Cloudflare.Vectorize.Index", attrs = IndexAttrs, provider = crate::Cloudflare)]
pub struct Index {
    /// The number of values in each vector, from 1 to [1536](https://developers.cloudflare.com/vectorize/platform/limits/). Changing it
    /// replaces the index.
    #[prop(required, immutable)]
    pub dimensions: u32,
    /// How vectors are compared. Changing it replaces the index.
    #[prop(required, immutable)]
    pub metric: Metric,
    /// The index's name. Generated from the stack, stage and ID if
    /// omitted. Changing it replaces the index.
    #[prop(immutable)]
    pub name: Option<String>,
    /// A description shown in the dashboard.
    #[prop(immutable)]
    pub description: Option<String>,
    /// Metadata properties queries can filter on, [at most ten](https://developers.cloudflare.com/vectorize/platform/limits/). Adding or
    /// removing one changes the index in place.
    pub metadata_indexes: BTreeMap<String, MetadataType>,
}

/// The capability to query and change the vectors of the index `I`.
///
/// A [Vectorize binding](https://developers.cloudflare.com/vectorize/reference/client-api/#operations) gives the Worker the whole index, writes included,
/// even when the handler only queries it.
///
/// With the `testing` feature, [`Vectors::memory`] gives an index in
/// memory that ranks by the metric it is given, so a handler can be
/// called in a native test.
pub struct Vectors<I> {
    backend: Backend,
    declared: PhantomData<fn() -> I>,
}

enum Backend {
    Live(NativeIndex),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Memory(std::sync::Arc<std::sync::Mutex<memory::Index>>),
}

#[cfg(all(feature = "testing", not(spelter_function)))]
mod memory {
    use std::collections::BTreeMap;

    use super::Metric;

    pub(super) struct Index {
        pub(super) metric: Metric,
        pub(super) vectors: BTreeMap<String, (Vec<f32>, Option<serde_json::Value>)>,
    }

    impl Index {
        pub(super) fn score(&self, a: &[f32], b: &[f32]) -> f64 {
            let dot: f64 = a
                .iter()
                .zip(b)
                .map(|(x, y)| f64::from(*x) * f64::from(*y))
                .sum();
            let norm = |v: &[f32]| v.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>().sqrt();
            match self.metric {
                Metric::Cosine => dot / (norm(a) * norm(b)).max(f64::MIN_POSITIVE),
                Metric::DotProduct => dot,
                Metric::Euclidean => a
                    .iter()
                    .zip(b)
                    .map(|(x, y)| (f64::from(*x) - f64::from(*y)).powi(2))
                    .sum::<f64>()
                    .sqrt(),
            }
        }

        pub(super) fn ranks_higher(&self, a: f64, b: f64) -> std::cmp::Ordering {
            match self.metric {
                Metric::Euclidean => a.total_cmp(&b),
                _ => b.total_cmp(&a),
            }
        }
    }
}

impl<I> Bindings<Worker> for Vectors<I>
where
    I: Declare<Resource = Index> + Default + 'static,
{
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name_of::<I>();
        let index = cx.resolve::<I>();
        Ok(Grant::new("Cloudflare.Vectorize.Vectors", name.clone())
            .may("read and write", &index)
            .allow(Allow::binding(
                &name,
                "vectorize",
                [("index_name", Input::from(&index.name).erase())],
            )))
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        use ::worker::js_sys::Reflect;
        let missing = || spelter::Error::invalid(format!("expected a Vectorize index for {name}"));
        let binding = Reflect::get(env, &name.as_str().into()).map_err(|_| missing())?;
        if !binding.is_object()
            || !Reflect::get(&binding, &"query".into())
                .map_err(|_| missing())?
                .is_function()
        {
            return Err(missing());
        }
        Ok(Vectors {
            backend: Backend::Live(binding.unchecked_into()),
            declared: PhantomData,
        })
    }
}

#[wasm_bindgen]
extern "C" {
    type NativeIndex;
    #[wasm_bindgen(structural, method, catch)]
    fn describe(this: &NativeIndex) -> std::result::Result<Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch, js_name = getByIds)]
    fn get(this: &NativeIndex, ids: JsValue) -> std::result::Result<Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch, js_name = queryById)]
    fn query_by_id(
        this: &NativeIndex,
        id: &str,
        options: JsValue,
    ) -> std::result::Result<Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch)]
    fn query(
        this: &NativeIndex,
        vector: JsValue,
        options: JsValue,
    ) -> std::result::Result<Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch)]
    fn insert(this: &NativeIndex, vectors: JsValue) -> std::result::Result<Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch)]
    fn upsert(this: &NativeIndex, vectors: JsValue) -> std::result::Result<Promise, JsValue>;
    #[wasm_bindgen(structural, method, catch, js_name = deleteByIds)]
    fn delete(this: &NativeIndex, ids: JsValue) -> std::result::Result<Promise, JsValue>;
}

/// Dimensions and current record count of a Vectorize v2 index, as the
/// bound index reports them.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexInfo {
    pub dimensions: u32,
    pub vector_count: u64,
}

/// A record returned by exact ID, without a similarity score.
#[derive(Debug, Deserialize)]
pub struct StoredVector<T> {
    pub id: String,
    pub values: Vec<f32>,
    pub metadata: Option<T>,
    pub namespace: Option<String>,
}

/// A vector to insert or replace, optionally carrying application metadata.
#[derive(Serialize)]
pub struct Vector<'a, T = ()> {
    id: &'a str,
    values: &'a [f32],
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<T>,
}

impl<'a> Vector<'a> {
    pub fn new(id: &'a str, values: &'a [f32]) -> Self {
        Self {
            id,
            values,
            metadata: None,
        }
    }

    pub fn metadata<T: Serialize>(self, metadata: T) -> Vector<'a, T> {
        Vector {
            id: self.id,
            values: self.values,
            metadata: Some(metadata),
        }
    }
}

/// A nearest neighbor. The score depends on the index's distance metric.
#[derive(Debug, Deserialize)]
pub struct VectorMatch<T = ()> {
    pub id: String,
    pub score: f64,
    pub metadata: Option<T>,
}

enum Query<'a> {
    Values(&'a [f32]),
    Id(&'a str),
}

fn validate(values: &[f32]) -> spelter::Result<()> {
    if !(1..=1536).contains(&values.len()) || values.iter().any(|v| !v.is_finite()) {
        return Err(spelter::Error::invalid(
            "expected a vector with 1 to 1536 finite values",
        ));
    }
    Ok(())
}

fn validate_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> spelter::Result<()> {
    let mut ids = ids.into_iter().peekable();
    if ids.peek().is_none() || ids.any(|id| id.is_empty() || id.len() > 64) {
        return Err(spelter::Error::invalid(
            "expected at least one vector ID of 1 to 64 bytes",
        ));
    }
    Ok(())
}

fn check_batch(vectors: &[Vector<'_, impl Serialize>]) -> spelter::Result<()> {
    validate_ids(vectors.iter().map(|v| v.id))?;
    if vectors.len() > 1000 {
        return Err(spelter::Error::invalid("send at most 1000 vectors at once"));
    }
    for vector in vectors {
        validate(vector.values)?;
    }
    Ok(())
}

async fn decode<T: DeserializeOwned>(promise: Promise) -> spelter::Result<T> {
    Ok(serde_wasm_bindgen::from_value(crate::js(
        JsFuture::from(promise).await,
    )?)?)
}

async fn mutation(promise: Promise) -> spelter::Result<String> {
    #[derive(Deserialize)]
    struct Accepted {
        #[serde(rename = "mutationId")]
        mutation_id: String,
    }
    let accepted: Accepted = decode(promise).await?;
    Ok(accepted.mutation_id)
}

impl<I> Vectors<I> {
    /// An index in memory, empty, that ranks by `metric`, for a native
    /// test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn memory(metric: Metric) -> Self {
        Vectors {
            backend: Backend::Memory(std::sync::Arc::new(std::sync::Mutex::new(memory::Index {
                metric,
                vectors: BTreeMap::new(),
            }))),
            declared: PhantomData,
        }
    }

    fn live(&self) -> Option<&NativeIndex> {
        match &self.backend {
            Backend::Live(index) => Some(index),
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(_) => None,
        }
    }

    /// Read the dimensions and record count reported by the index.
    pub async fn describe(&self) -> spelter::Result<IndexInfo> {
        match &self.backend {
            Backend::Live(index) => decode(crate::js(index.describe())?).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(index) => {
                let index = index.lock().unwrap();
                Ok(IndexInfo {
                    dimensions: index
                        .vectors
                        .values()
                        .next()
                        .map_or(0, |(values, _)| values.len() as u32),
                    vector_count: index.vectors.len() as u64,
                })
            }
        }
    }

    /// Retrieve stored vectors by ID, decoding metadata as `T`.
    pub async fn get<T: DeserializeOwned>(
        &self,
        ids: &[&str],
    ) -> spelter::Result<Vec<StoredVector<T>>> {
        validate_ids(ids.iter().copied())?;
        match &self.backend {
            Backend::Live(index) => decode(crate::js(index.get(encode(ids)?))?).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(index) => {
                let index = index.lock().unwrap();
                ids.iter()
                    .filter_map(|id| index.vectors.get(*id).map(|found| (id, found)))
                    .map(|(id, (values, metadata))| {
                        Ok(StoredVector {
                            id: (*id).to_owned(),
                            values: values.clone(),
                            metadata: metadata.clone().map(serde_json::from_value).transpose()?,
                            namespace: None,
                        })
                    })
                    .collect()
            }
        }
    }

    /// Use the stored vector as the query without fetching its values.
    pub async fn query_by_id(&self, id: &str, top_k: u32) -> spelter::Result<Vec<VectorMatch>> {
        self.nearest(Query::Id(id), top_k, false).await
    }

    /// Retrieve IDs and scores without requesting vector values or metadata.
    pub async fn query(&self, values: &[f32], top_k: u32) -> spelter::Result<Vec<VectorMatch>> {
        self.nearest(Query::Values(values), top_k, false).await
    }

    /// Retrieve full metadata and decode it into an application type.
    pub async fn query_with_metadata<T: DeserializeOwned>(
        &self,
        values: &[f32],
        top_k: u32,
    ) -> spelter::Result<Vec<VectorMatch<T>>> {
        self.nearest(Query::Values(values), top_k, true).await
    }

    async fn nearest<T: DeserializeOwned>(
        &self,
        needle: Query<'_>,
        top_k: u32,
        metadata: bool,
    ) -> spelter::Result<Vec<VectorMatch<T>>> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Options {
            top_k: u32,
            return_metadata: &'static str,
        }
        #[derive(Deserialize)]
        struct Matches<T> {
            matches: Vec<VectorMatch<T>>,
        }
        let maximum = if metadata { 50 } else { 100 };
        if !(1..=maximum).contains(&top_k) {
            return Err(spelter::Error::invalid(format!(
                "expected top_k between 1 and {maximum}"
            )));
        }
        match needle {
            Query::Values(values) => validate(values)?,
            Query::Id(id) => validate_ids([id])?,
        }
        let Some(index) = self.live() else {
            return self.nearest_in_memory(needle, top_k, metadata);
        };
        let options = Options {
            top_k,
            return_metadata: if metadata { "all" } else { "none" },
        };
        let options = encode(options)?;
        let promise = match needle {
            Query::Values(values) => crate::js(index.query(encode(values)?, options))?,
            Query::Id(id) => crate::js(index.query_by_id(id, options))?,
        };
        let result: Matches<T> = decode(promise).await?;
        Ok(result.matches)
    }

    #[cfg(all(feature = "testing", not(spelter_function)))]
    fn nearest_in_memory<T: DeserializeOwned>(
        &self,
        needle: Query<'_>,
        top_k: u32,
        metadata: bool,
    ) -> spelter::Result<Vec<VectorMatch<T>>> {
        let Backend::Memory(index) = &self.backend else {
            unreachable!("only an index in memory is searched here");
        };
        let index = index.lock().unwrap();
        let query = match needle {
            Query::Values(values) => values.to_vec(),
            Query::Id(id) => match index.vectors.get(id) {
                Some((values, _)) => values.clone(),
                None => return Ok(Vec::new()),
            },
        };
        let mut scored: Vec<(f64, &String, &Option<serde_json::Value>)> = index
            .vectors
            .iter()
            .map(|(id, (values, data))| (index.score(&query, values), id, data))
            .collect();
        scored.sort_by(|a, b| index.ranks_higher(a.0, b.0));
        scored
            .into_iter()
            .take(top_k as usize)
            .map(|(score, id, data)| {
                Ok(VectorMatch {
                    id: id.clone(),
                    score,
                    metadata: match data {
                        Some(data) if metadata => Some(serde_json::from_value(data.clone())?),
                        _ => None,
                    },
                })
            })
            .collect()
    }

    #[cfg(not(all(feature = "testing", not(spelter_function))))]
    fn nearest_in_memory<T>(&self, _: Query<'_>, _: u32, _: bool) -> spelter::Result<Vec<T>> {
        unreachable!("an index is in memory only in a test")
    }

    /// [Insert new records](https://developers.cloudflare.com/vectorize/reference/client-api/#insert-vectors) without replacing existing IDs.
    pub async fn insert(&self, vectors: &[Vector<'_, impl Serialize>]) -> spelter::Result<String> {
        check_batch(vectors)?;
        match &self.backend {
            Backend::Live(index) => mutation(crate::js(index.insert(encode(vectors)?))?).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(index) => {
                let mut index = index.lock().unwrap();
                for vector in vectors {
                    if !index.vectors.contains_key(vector.id) {
                        let metadata = vector
                            .metadata
                            .as_ref()
                            .map(serde_json::to_value)
                            .transpose()?;
                        index
                            .vectors
                            .insert(vector.id.to_owned(), (vector.values.to_vec(), metadata));
                    }
                }
                Ok("memory".to_owned())
            }
        }
    }

    /// Replace entire vectors, including their metadata. Returns the accepted
    /// mutation ID. [Remote indexing finishes asynchronously](https://developers.cloudflare.com/vectorize/reference/client-api/#upsert-vectors).
    pub async fn upsert(&self, vectors: &[Vector<'_, impl Serialize>]) -> spelter::Result<String> {
        check_batch(vectors)?;
        match &self.backend {
            Backend::Live(index) => mutation(crate::js(index.upsert(encode(vectors)?))?).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(index) => {
                let mut index = index.lock().unwrap();
                for vector in vectors {
                    let metadata = vector
                        .metadata
                        .as_ref()
                        .map(serde_json::to_value)
                        .transpose()?;
                    index
                        .vectors
                        .insert(vector.id.to_owned(), (vector.values.to_vec(), metadata));
                }
                Ok("memory".to_owned())
            }
        }
    }

    /// Queue [deletion by vector ID](https://developers.cloudflare.com/vectorize/reference/client-api/#delete-vectors-by-id). Returns the accepted mutation ID.
    pub async fn delete(&self, ids: &[&str]) -> spelter::Result<String> {
        validate_ids(ids.iter().copied())?;
        match &self.backend {
            Backend::Live(index) => mutation(crate::js(index.delete(encode(ids)?))?).await,
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Memory(index) => {
                let mut index = index.lock().unwrap();
                for id in ids {
                    index.vectors.remove(*id);
                }
                Ok("memory".to_owned())
            }
        }
    }
}
