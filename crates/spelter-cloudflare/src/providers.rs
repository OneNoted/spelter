//! The Cloudflare provider of every Worker resource, locally and on
//! Cloudflare. In local development each resource stands in for itself
//! (see `local`); otherwise the REST API manages it (see `remote`).

use spelter::{
    Apply, Bindings, Delete, Error, Forecast, Found, Observe, Planning, Provider, PublicAttrs,
    Result, allowed,
};

use crate::Cloudflare;
use crate::ai::{SearchInstance, SearchInstanceAttrs};
use crate::d1::{Database, DatabaseAttrs};
use crate::kv::{Namespace, NamespaceAttrs};
use crate::local::{self, LocalWorker};
use crate::queues::{Queue, QueueAttrs};
use crate::r2::{Bucket, BucketAttrs};
use crate::secrets::{Secret, SecretAttrs};
use crate::vectorize::{Index, IndexAttrs};
use crate::worker::{Worker, WorkerAttrs};

/// What a local stand-in reports, worked out from its declaration alone.
trait Standing: spelter::Resource {
    const KIND: &'static str;
    /// Something Spelter only looks up: it exists outside the stack.
    const LOOKUP: bool = false;
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> PublicAttrs<Self>;
}

impl Standing for Namespace {
    const KIND: &'static str = "kv";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> NamespaceAttrs {
        let title = props.title.clone().unwrap_or_else(|| local::name(identity));
        NamespaceAttrs {
            id: local::id(&title),
            title,
            account_id: None,
        }
    }
}

impl<T: 'static> Standing for Queue<T> {
    const KIND: &'static str = "queues";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> QueueAttrs {
        QueueAttrs {
            name: props.name.clone().unwrap_or_else(|| local::name(identity)),
            id: None,
            account_id: None,
        }
    }
}

impl Standing for Bucket {
    const KIND: &'static str = "r2";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> BucketAttrs {
        BucketAttrs {
            name: props.name.clone().unwrap_or_else(|| local::name(identity)),
            account_id: None,
        }
    }
}

impl Standing for Database {
    const KIND: &'static str = "d1";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> DatabaseAttrs {
        let name = props.name.clone().unwrap_or_else(|| local::name(identity));
        DatabaseAttrs {
            id: local::id(&name),
            name,
            account_id: None,
        }
    }
}

impl Standing for Index {
    const KIND: &'static str = "vectorize";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> IndexAttrs {
        IndexAttrs {
            name: props.name.clone().unwrap_or_else(|| local::name(identity)),
            account_id: None,
        }
    }
}

impl Standing for SearchInstance {
    const KIND: &'static str = "ai-search";
    const LOOKUP: bool = true;
    fn local_attrs(_: spelter::Identity<'_>, props: &Self::Props) -> SearchInstanceAttrs {
        SearchInstanceAttrs {
            name: props.name.clone(),
        }
    }
}

impl Standing for Secret {
    const KIND: &'static str = "secrets";
    const LOOKUP: bool = true;
    fn local_attrs(_: spelter::Identity<'_>, props: &Self::Props) -> SecretAttrs {
        SecretAttrs {
            store_id: props.store_id.clone(),
            name: props.name.clone(),
        }
    }
}

async fn local_plan<R: Standing>(request: Planning<'_, R>) -> Result<Forecast<R>> {
    let forecast = request.forecast();
    Ok(match request.props {
        Some(props) => forecast.attrs(&R::local_attrs(request.identity, props)),
        None => forecast,
    })
}

fn local_observe<R: Standing>(request: Observe<'_, R>) -> Result<Option<Found<PublicAttrs<R>>>> {
    if R::LOOKUP {
        // It stands in for something outside the stack, which is there.
        return Ok(Some(Found::Unowned(R::local_attrs(
            request.identity,
            request.props,
        ))));
    }
    local::observe(R::KIND, request.identity)
}

fn local_apply<R: Standing>(request: Apply<'_, R>) -> Result<PublicAttrs<R>> {
    if R::LOOKUP {
        return Err(Error::invalid(format!(
            "Spelter does not create {}; declare it with `cx.lookup`",
            R::TYPE
        )));
    }
    let attrs = R::local_attrs(request.identity, request.props);
    local::apply(R::KIND, request.identity, &attrs)?;
    Ok(attrs)
}

/// The remote halves of these resources are managed through Cloudflare's
/// REST API, resource by resource.
fn remote<R: spelter::Resource>(cloud: &Cloudflare) -> Result<&Cloudflare> {
    let _ = cloud;
    Err(Error::invalid(format!(
        "{} cannot be deployed to Cloudflare yet; run it with `cargo spelter dev`",
        R::TYPE
    )))
}

macro_rules! stand_in_provider {
    ($resource:ty $(, $generic:ident)?) => {
        impl$(<$generic: 'static>)? Provider<$resource> for Cloudflare {
            async fn plan(&self, request: Planning<'_, $resource>) -> Result<Forecast<$resource>> {
                if self.is_local() {
                    return local_plan(request).await;
                }
                remote::<$resource>(self)?;
                Ok(request.forecast())
            }

            async fn observe(
                &self,
                request: Observe<'_, $resource>,
            ) -> Result<Option<Found<PublicAttrs<$resource>>>> {
                if self.is_local() {
                    return local_observe(request);
                }
                remote::<$resource>(self)?;
                Ok(None)
            }

            async fn apply(&self, request: Apply<'_, $resource>) -> Result<PublicAttrs<$resource>> {
                if self.is_local() {
                    return local_apply(request);
                }
                remote::<$resource>(self)?;
                Err(Error::invalid("unreachable"))
            }

            async fn delete(&self, request: Delete<'_, $resource>) -> Result<()> {
                if self.is_local() {
                    return local::delete(<$resource as Standing>::KIND, request.identity);
                }
                remote::<$resource>(self)?;
                Ok(())
            }
        }
    };
}

stand_in_provider!(Namespace);
stand_in_provider!(Queue<T>, T);
stand_in_provider!(Bucket);
stand_in_provider!(Database);
stand_in_provider!(Index);
stand_in_provider!(SearchInstance);
stand_in_provider!(Secret);

impl<B: Bindings<Worker>> Provider<Worker<B>> for Cloudflare {
    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        let mut description = spelter::Description::default();
        match r.props["module"]["digest"].as_str() {
            Some(digest) => {
                description.artifacts.insert("module".into(), digest.into());
            }
            None => description.unpinned.push("module".into()),
        }
        let mut access = serde_json::Map::new();
        for field in ["public", "crons", "events"] {
            if let Some(value) = r.props.get(field) {
                access.insert(field.into(), value.clone());
            }
        }
        description.access = Some(serde_json::Value::Object(access));
        description
    }

    /// A local configuration is cheap to read, and a session repairs one
    /// that was edited or removed.
    fn observation(&self) -> spelter::Observation {
        if self.is_local() {
            spelter::Observation::Always
        } else {
            spelter::Observation::OnChange
        }
    }

    fn physical_key(
        &self,
        identity: spelter::Identity<'_>,
        _: &crate::worker::WorkerProps,
    ) -> Result<String> {
        Ok(local::name(identity))
    }

    async fn plan(&self, request: Planning<'_, Worker<B>>) -> Result<Forecast<Worker<B>>> {
        if !self.is_local() {
            remote::<Worker<B>>(self)?;
        }
        let name = local::name(request.identity);
        let config = local::worker_config(&std::path::absolute(local::root())?, &name);
        let mut forecast = request
            .forecast()
            .know(|w| &w.name, &name)
            .know(|w| &w.url, &None)
            .know(|w| &w.version, &None)
            .know(|w| &w.account_id, &None)
            .know(|w| &w.config, &Some(config.to_string_lossy().into_owned()))
            .know(|w| &w.consumes, &Vec::new())
            .unknown(|w| &w.digest)
            .unknown(|w| &w.fixtures);
        if let Some(props) = request.props {
            forecast = forecast.know(|w| &w.public, &props.public);
        }
        Ok(forecast)
    }

    async fn observe(&self, request: Observe<'_, Worker<B>>) -> Result<Option<Found<WorkerAttrs>>> {
        if !self.is_local() {
            remote::<Worker<B>>(self)?;
        }
        let name = local::name(request.identity);
        let Some(digest) = LocalWorker::digest_on_disk(&name)? else {
            return Ok(None);
        };
        let config = local::worker_config(&std::path::absolute(local::root())?, &name);
        let ours = LocalWorker::name_on_disk(&name)?.as_deref() == Some(name.as_str());
        let fixtures = if LocalWorker::uses_fixtures(&name)? {
            local::fixtures_digest()?
        } else {
            None
        };
        let attrs = WorkerAttrs {
            name,
            url: None,
            digest,
            version: None,
            account_id: None,
            config: Some(config.to_string_lossy().into_owned()),
            consumes: Vec::new(),
            public: request.props.public,
            fixtures,
        };
        Ok(Some(if ours {
            Found::Owned(attrs)
        } else {
            Found::Unowned(attrs)
        }))
    }

    async fn apply(&self, request: Apply<'_, Worker<B>>) -> Result<WorkerAttrs> {
        if !self.is_local() {
            remote::<Worker<B>>(self)?;
        }
        let (allow, _) = allowed::<Worker>(request.given)?;
        let worker = LocalWorker::new(request.identity, request.props, allow)?;
        worker.write()?;
        Ok(WorkerAttrs {
            fixtures: worker.fixtures()?,
            digest: worker.digest(),
            config: Some(worker.config.to_string_lossy().into_owned()),
            name: worker.name,
            url: None,
            version: None,
            account_id: None,
            consumes: Vec::new(),
            public: request.props.public,
        })
    }

    async fn delete(&self, request: Delete<'_, Worker<B>>) -> Result<()> {
        if !self.is_local() {
            remote::<Worker<B>>(self)?;
        }
        LocalWorker::delete(&local::name(request.identity))
    }
}
