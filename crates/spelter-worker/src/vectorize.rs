use crate::{Field, sealed};

/// Bind an existing Cloudflare Vectorize v2 index. This grants access to
/// the whole index, including writes, even for a handler that only queries it.
///
/// ```
/// use spelter_worker::{Ai, Vectorize, Worker};
/// #[derive(Worker)]
/// struct Search { ai: Ai, docs: Vectorize }
/// let search = Search { ai: Ai, docs: Vectorize::new("support-docs") };
/// ```
#[cfg(not(target_arch = "wasm32"))]
pub struct Vectorize(String);

#[cfg(not(target_arch = "wasm32"))]
impl Vectorize {
    /// The name of an index in the Worker's account.
    pub fn new(index_name: impl Into<String>) -> Self {
        Self(index_name.into())
    }
}

/// A Vectorize v2 binding in the current Worker.
#[cfg(target_arch = "wasm32")]
pub struct Vectorize(client::Index);

impl sealed::Field for Vectorize {}
impl Field for Vectorize {
    const KIND: &'static str = "Vectorize";

    #[cfg(not(target_arch = "wasm32"))]
    fn bind(self) -> crate::Binding {
        crate::Binding::Vectorize { index_name: self.0 }
    }

    #[cfg(target_arch = "wasm32")]
    fn read(env: &worker::Env, name: &str) -> worker::Result<Self> {
        use worker::js_sys::Reflect;
        use worker::wasm_bindgen::JsCast;
        let binding = Reflect::get(env, &name.into())?;
        if !binding.is_object() || !Reflect::get(&binding, &"query".into())?.is_function() {
            return Err(format!("expected a Vectorize index for {name}").into());
        }
        Ok(Self(binding.unchecked_into()))
    }
}

#[cfg(target_arch = "wasm32")]
pub use client::{StoredVector, Vector, VectorMatch, VectorizeInfo};

#[cfg(target_arch = "wasm32")]
mod client {
    use super::Vectorize;
    use crate::ai::encode;
    use serde::{Deserialize, Serialize, de::DeserializeOwned};
    use worker::wasm_bindgen::{self, JsValue, prelude::wasm_bindgen};
    use worker::{
        Result,
        js_sys::{Promise, futures::JsFuture},
    };

    #[wasm_bindgen]
    extern "C" {
        pub(super) type Index;
        #[wasm_bindgen(structural, method, catch)]
        fn describe(this: &Index) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch, js_name = getByIds)]
        fn get(this: &Index, ids: JsValue) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch, js_name = queryById)]
        fn query_by_id(
            this: &Index,
            id: &str,
            options: JsValue,
        ) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch)]
        fn query(
            this: &Index,
            vector: JsValue,
            options: JsValue,
        ) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch)]
        fn insert(this: &Index, vectors: JsValue) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch)]
        fn upsert(this: &Index, vectors: JsValue) -> std::result::Result<Promise, JsValue>;
        #[wasm_bindgen(structural, method, catch, js_name = deleteByIds)]
        fn delete(this: &Index, ids: JsValue) -> std::result::Result<Promise, JsValue>;
    }

    /// Dimensions and current record count of a Vectorize v2 index.
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VectorizeInfo {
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

    fn validate(values: &[f32]) -> Result<()> {
        if !(1..=1536).contains(&values.len()) || values.iter().any(|v| !v.is_finite()) {
            return Err("expected a vector with 1 to 1536 finite values".into());
        }
        Ok(())
    }

    fn validate_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let mut ids = ids.into_iter().peekable();
        if ids.peek().is_none() || ids.any(|id| id.is_empty() || id.len() > 64) {
            return Err("expected at least one vector ID of 1 to 64 bytes".into());
        }
        Ok(())
    }

    fn batch(vectors: &[Vector<'_, impl Serialize>]) -> Result<JsValue> {
        validate_ids(vectors.iter().map(|v| v.id))?;
        if vectors.len() > 1000 {
            return Err("send at most 1000 vectors at once".into());
        }
        for vector in vectors {
            validate(vector.values)?;
        }
        encode(vectors)
    }

    async fn decode<T: DeserializeOwned>(promise: Promise) -> Result<T> {
        Ok(serde_wasm_bindgen::from_value(
            JsFuture::from(promise).await?,
        )?)
    }

    async fn mutation(promise: Promise) -> Result<String> {
        #[derive(Deserialize)]
        struct Accepted {
            #[serde(rename = "mutationId")]
            mutation_id: String,
        }
        let accepted: Accepted = decode(promise).await?;
        Ok(accepted.mutation_id)
    }

    impl Vectorize {
        /// Read the dimensions and record count reported by the index.
        pub async fn describe(&self) -> Result<VectorizeInfo> {
            decode(self.0.describe()?).await
        }

        /// Retrieve stored vectors by ID, decoding metadata as `T`.
        pub async fn get<T: DeserializeOwned>(&self, ids: &[&str]) -> Result<Vec<StoredVector<T>>> {
            validate_ids(ids.iter().copied())?;
            decode(self.0.get(encode(ids)?)?).await
        }

        /// Use the stored vector as the query without fetching its values.
        pub async fn query_by_id(&self, id: &str, top_k: u32) -> Result<Vec<VectorMatch>> {
            self.nearest(Query::Id(id), top_k, false).await
        }

        /// Retrieve IDs and scores without requesting vector values or metadata.
        pub async fn query(&self, values: &[f32], top_k: u32) -> Result<Vec<VectorMatch>> {
            self.nearest(Query::Values(values), top_k, false).await
        }

        /// Retrieve full metadata and decode it into an application type.
        pub async fn query_with_metadata<T: DeserializeOwned>(
            &self,
            values: &[f32],
            top_k: u32,
        ) -> Result<Vec<VectorMatch<T>>> {
            self.nearest(Query::Values(values), top_k, true).await
        }

        async fn nearest<T: DeserializeOwned>(
            &self,
            needle: Query<'_>,
            top_k: u32,
            metadata: bool,
        ) -> Result<Vec<VectorMatch<T>>> {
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
                return Err(format!("expected top_k between 1 and {maximum}").into());
            }
            let options = Options {
                top_k,
                return_metadata: if metadata { "all" } else { "none" },
            };
            let options = encode(options)?;
            let promise = match needle {
                Query::Values(values) => {
                    validate(values)?;
                    self.0.query(encode(values)?, options)?
                }
                Query::Id(id) => {
                    validate_ids([id])?;
                    self.0.query_by_id(id, options)?
                }
            };
            let result: Matches<T> = decode(promise).await?;
            Ok(result.matches)
        }

        /// Insert new records without replacing existing IDs.
        pub async fn insert(&self, vectors: &[Vector<'_, impl Serialize>]) -> Result<String> {
            mutation(self.0.insert(batch(vectors)?)?).await
        }

        /// Replace entire vectors, including their metadata. Returns the accepted
        /// mutation ID. Remote indexing finishes asynchronously.
        pub async fn upsert(&self, vectors: &[Vector<'_, impl Serialize>]) -> Result<String> {
            mutation(self.0.upsert(batch(vectors)?)?).await
        }

        /// Queue deletion by vector ID. Returns the accepted mutation ID.
        pub async fn delete(&self, ids: &[&str]) -> Result<String> {
            validate_ids(ids.iter().copied())?;
            mutation(self.0.delete(encode(ids)?)?).await
        }
    }
}
