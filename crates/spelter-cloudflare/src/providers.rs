//! The Cloudflare provider of every Worker resource, locally and on
//! Cloudflare. In local development each resource stands in for itself
//! (see `local`); otherwise the REST API manages it (see `remote`).

use spelter::{
    Apply, Bindings, Delete, Error, Forecast, Found, Observe, Planning, Provider, PublicAttrs,
    Result,
};

use crate::Cloudflare;
use crate::ai::{SearchInstance, SearchInstanceAttrs};
use crate::d1::{Database, DatabaseAttrs};
use crate::kv::{Namespace, NamespaceAttrs};
use crate::local::{self, LocalWorker};
use crate::queues::{Consumer, ConsumerAttrs, Queue, QueueAttrs};
use crate::r2::{Bucket, BucketAttrs};
use crate::secrets_store::{Secret, SecretAttrs};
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
            jurisdiction: props.jurisdiction.clone(),
        }
    }
}

impl Standing for crate::worker::Domain {
    const KIND: &'static str = "domains";
    fn local_attrs(_: spelter::Identity<'_>, props: &Self::Props) -> crate::worker::DomainAttrs {
        crate::worker::DomainAttrs {
            id: local::id(&props.hostname),
            url: format!("https://{}", props.hostname),
            zone_id: None,
            account_id: None,
            worker: props.worker.clone(),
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
            delivery_delay: props.delivery_delay,
            message_retention_period: props.message_retention_period,
        }
    }
}

impl Standing for Consumer {
    const KIND: &'static str = "consumers";
    fn local_attrs(_: spelter::Identity<'_>, props: &Self::Props) -> ConsumerAttrs {
        ConsumerAttrs {
            queue: props.queue.clone(),
            script: props.script.clone(),
            consumer_id: None,
            queue_id: None,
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
            storage_class: props.storage_class,
            created: None,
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
            read_replication: props.read_replication,
        }
    }
}

impl Standing for Index {
    const KIND: &'static str = "vectorize";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> IndexAttrs {
        IndexAttrs {
            name: props.name.clone().unwrap_or_else(|| local::name(identity)),
            account_id: None,
            metadata_indexes: props.metadata_indexes.clone(),
            created: None,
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
        return Ok(Some(Found::foreign(R::local_attrs(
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

/// A resource the provider creates: a local stand-in, or the REST API.
/// `holds` finishes a plan's "this also deletes ..." for one it deletes.
macro_rules! managed_provider {
    ($resource:ty $(, $generic:ident)?; $holds:expr) => {
        impl$(<$generic: 'static>)? Provider<$resource> for Cloudflare {
            fn holds(&self, _: &<$resource as spelter::Resource>::Props) -> Option<String> {
                $holds.map(str::to_owned)
            }

            /// The provider needs to create, change and delete exactly what
            /// the props describe, and nothing else in the account.
            fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
                spelter::Description {
                    access: Some(serde_json::json!({ "manages": r.props })),
                    ..Default::default()
                }
            }

            fn physical_key(
                &self,
                identity: spelter::Identity<'_>,
                props: &<$resource as spelter::Resource>::Props,
            ) -> Result<String> {
                let address = <$resource as crate::remote::Remote>::address(identity, props);
                if self.is_local() {
                    return Ok(address);
                }
                Ok(format!(
                    "{}/{}/{address}",
                    self.account_id()?,
                    <$resource as crate::remote::Remote>::KIND
                ))
            }

            async fn plan(&self, request: Planning<'_, $resource>) -> Result<Forecast<$resource>> {
                if self.is_local() {
                    return local_plan(request).await;
                }
                self.remote_plan(request).await
            }

            async fn observe(
                &self,
                request: Observe<'_, $resource>,
            ) -> Result<Option<Found<PublicAttrs<$resource>>>> {
                if self.is_local() {
                    return local_observe(request);
                }
                self.remote_observe(request).await
            }

            async fn apply(&self, request: Apply<'_, $resource>) -> Result<PublicAttrs<$resource>> {
                if self.is_local() {
                    return local_apply(request);
                }
                self.remote_apply(request).await
            }

            async fn delete(&self, request: Delete<'_, $resource>) -> Result<()> {
                if self.is_local() {
                    return local::delete(<$resource as Standing>::KIND, request.identity);
                }
                self.remote_delete(request).await
            }
        }
    };
}

managed_provider!(Namespace; Some("every key and value in it"));
managed_provider!(Queue<T>, T; Some("every message in it not yet delivered"));
// Cloudflare refuses to delete a bucket that holds objects, and Spelter
// never empties one, so deleting a bucket cannot take an object with it.
managed_provider!(Bucket; None::<&str>);
managed_provider!(Database; Some("every table and row in it"));
managed_provider!(Index; Some("every vector in it"));
managed_provider!(crate::worker::Domain; None::<&str>);

/// Something outside the stack that the program looks up: never created,
/// changed or deleted.
macro_rules! lookup_provider {
    ($resource:ty, $find:path) => {
        impl Provider<$resource> for Cloudflare {
            async fn plan(&self, request: Planning<'_, $resource>) -> Result<Forecast<$resource>> {
                local_plan(request).await
            }

            async fn observe(
                &self,
                request: Observe<'_, $resource>,
            ) -> Result<Option<Found<PublicAttrs<$resource>>>> {
                if self.is_local() {
                    return local_observe(request);
                }
                $find(self, request).await
            }

            async fn apply(&self, _: Apply<'_, $resource>) -> Result<PublicAttrs<$resource>> {
                Err(Error::invalid(format!(
                    "Spelter does not create {}; declare it with `cx.lookup`",
                    <$resource as spelter::Resource>::TYPE
                )))
            }

            async fn delete(&self, _: Delete<'_, $resource>) -> Result<()> {
                Err(Error::invalid(format!(
                    "Spelter does not delete {}, which it only looks up",
                    <$resource as spelter::Resource>::TYPE
                )))
            }
        }
    };
}

lookup_provider!(SearchInstance, crate::remote::find_search_instance);

/// A queue's consumer. Its physical key is the queue: a queue has one
/// consumer, so two Workers that consume one queue claim the same object
/// and the plan refuses them.
impl Provider<Consumer> for Cloudflare {
    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description {
            access: Some(serde_json::json!({ "manages": r.props })),
            ..Default::default()
        }
    }

    fn physical_key(
        &self,
        _: spelter::Identity<'_>,
        props: &crate::queues::ConsumerProps,
    ) -> Result<String> {
        let address = format!("queue-consumer/{}", props.queue);
        if self.is_local() {
            return Ok(address);
        }
        Ok(format!("{}/{address}", self.account_id()?))
    }

    async fn plan(&self, request: Planning<'_, Consumer>) -> Result<Forecast<Consumer>> {
        if let Some(props) = request.props {
            crate::queues::check_consumer(props)?;
        }
        if self.is_local() {
            return local_plan(request).await;
        }
        self.consumer_plan(request).await
    }

    async fn observe(
        &self,
        request: Observe<'_, Consumer>,
    ) -> Result<Option<Found<ConsumerAttrs>>> {
        if self.is_local() {
            return local_observe(request);
        }
        self.consumer_observe(request).await
    }

    async fn apply(&self, request: Apply<'_, Consumer>) -> Result<ConsumerAttrs> {
        crate::queues::check_consumer(request.props)?;
        if self.is_local() {
            let props = request.props;
            let attrs = local_apply(request)?;
            local::deliver(props)?;
            return Ok(attrs);
        }
        self.consumer_apply(request).await
    }

    async fn exists(&self, destination: Option<&str>, addresses: &[String]) -> Result<Vec<bool>> {
        if self.is_local() || destination.is_some() {
            return Ok(vec![true; addresses.len()]);
        }
        let deliveries = self.worker_contents(None).await?.waits;
        Ok(addresses
            .iter()
            .map(|address| deliveries.iter().any(|d| d.address == *address))
            .collect())
    }

    async fn contents(&self, request: Delete<'_, Consumer>) -> Result<spelter::Contents> {
        if self.is_local() {
            return Ok(Default::default());
        }
        self.consumer_contents(request).await
    }

    async fn delete(&self, request: Delete<'_, Consumer>) -> Result<()> {
        if self.is_local() {
            local::forget_delivery(&request.props.queue)?;
            return local::delete(<Consumer as Standing>::KIND, request.identity);
        }
        self.consumer_delete(request).await
    }
}
lookup_provider!(Secret, crate::remote::find_secret);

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
        let name = local::name(identity);
        if self.is_local() {
            return Ok(name);
        }
        Ok(format!("{}/workers/{name}", self.account_id()?))
    }

    async fn plan(&self, request: Planning<'_, Worker<B>>) -> Result<Forecast<Worker<B>>> {
        let owner = crate::remote::owner_tag(request.identity);
        if !self.is_local() {
            let name = crate::remote::script_name(request.identity);
            let mut forecast = request
                .forecast()
                .know(|w| &w.name, &name)
                .know(|w| &w.owner, &owner)
                .know(|w| &w.account_id, &Some(self.account_id()?))
                .know(|w| &w.config, &None)
                .know(|w| &w.fixtures, &None)
                .unknown(|w| &w.digest)
                .unknown(|w| &w.version);
            if let Some(props) = request.props {
                forecast = forecast
                    .know(|w| &w.public, &props.public)
                    .know(|w| &w.service, &crate::remote::service_name(&name, props))
                    .know(|w| &w.url, &self.worker_url(&name, props.public).await?);
            }
            return Ok(forecast);
        }
        let name = local::name(request.identity);
        let config = local::worker_config(&std::path::absolute(local::root())?, &name);
        let mut forecast = request
            .forecast()
            .know(|w| &w.name, &name)
            .know(|w| &w.owner, &owner)
            .know(|w| &w.url, &None)
            .know(|w| &w.version, &None)
            .know(|w| &w.account_id, &None)
            .know(|w| &w.config, &Some(config.to_string_lossy().into_owned()))
            .unknown(|w| &w.digest)
            .unknown(|w| &w.fixtures);
        if let Some(props) = request.props {
            forecast = forecast
                .know(|w| &w.public, &props.public)
                .know(|w| &w.service, &crate::remote::service_name(&name, props));
        }
        Ok(forecast)
    }

    async fn exists(&self, destination: Option<&str>, addresses: &[String]) -> Result<Vec<bool>> {
        <Self as Provider<Consumer>>::exists(self, destination, addresses).await
    }

    async fn contents(&self, request: Delete<'_, Worker<B>>) -> Result<spelter::Contents> {
        if self.is_local() {
            return Ok(Default::default());
        }
        self.worker_contents(Some(&crate::remote::script_name(request.identity)))
            .await
    }

    async fn observe(&self, request: Observe<'_, Worker<B>>) -> Result<Option<Found<WorkerAttrs>>> {
        if !self.is_local() {
            return self.worker_observe(request.identity, request.props).await;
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
            service: crate::remote::service_name(&name, request.props),
            owner: crate::remote::owner_tag(request.identity),
            name,
            url: None,
            digest,
            version: None,
            account_id: None,
            config: Some(config.to_string_lossy().into_owned()),
            public: request.props.public,
            fixtures,
        };
        Ok(Some(if ours {
            Found::ours(attrs)
        } else {
            Found::foreign(attrs)
        }))
    }

    async fn apply(&self, request: Apply<'_, Worker<B>>) -> Result<WorkerAttrs> {
        let (allow, secrets) = crate::binding::split(request.given)?;
        if !self.is_local() {
            return self
                .worker_apply(
                    request.identity,
                    request.props,
                    allow,
                    &secrets,
                    request.changes.given(),
                )
                .await;
        }
        let worker = LocalWorker::new(request.identity, request.props, allow, &secrets)?;
        worker.write()?;
        Ok(WorkerAttrs {
            fixtures: worker.fixtures()?,
            digest: worker.digest(),
            config: Some(worker.config.to_string_lossy().into_owned()),
            service: crate::remote::service_name(&worker.name, request.props),
            owner: crate::remote::owner_tag(request.identity),
            name: worker.name,
            url: None,
            version: None,
            account_id: None,
            public: request.props.public,
        })
    }

    async fn delete(&self, request: Delete<'_, Worker<B>>) -> Result<()> {
        if !self.is_local() {
            return self.worker_delete(request.identity).await;
        }
        LocalWorker::delete(&local::name(request.identity))
    }
}
