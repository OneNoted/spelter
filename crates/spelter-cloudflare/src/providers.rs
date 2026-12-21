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

trait Standing: spelter::Resource {
    const KIND: &'static str;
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

fn manages(r: &spelter::Inspection<'_>) -> spelter::Description {
    spelter::Description {
        access: Some(serde_json::json!({ "manages": r.props })),
        ..Default::default()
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
        let attrs = R::local_attrs(request.identity, request.props);
        return Ok(Some(Found::new(attrs, spelter::Evidence::default())));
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

macro_rules! managed_provider {
    ($resource:ty $(, $generic:ident)?; $holds:expr) => {
        impl$(<$generic: 'static>)? Provider<$resource> for Cloudflare {
            fn holds(&self, _: &<$resource as spelter::Resource>::Props) -> Option<String> {
                $holds.map(str::to_owned)
            }

            fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
                manages(r)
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
managed_provider!(Bucket; None::<&str>);
managed_provider!(Database; Some("every table and row in it"));
managed_provider!(Index; Some("every vector in it"));
managed_provider!(crate::worker::Domain; None::<&str>);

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

impl Provider<Consumer> for Cloudflare {
    fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
        manages(r)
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
        crate::remote::worker_description(r, &["public", "crons", "events"], "module", None)
    }

    fn holds(&self, props: &crate::worker::WorkerProps) -> Option<String> {
        let classes = !self.is_local() && !props.classes.is_empty();
        classes.then(|| "the storage of every object of its Durable Object classes".to_owned())
    }

    fn observation(&self) -> spelter::Observation {
        if self.is_local() {
            spelter::Observation::Always
        } else {
            spelter::Observation::OnChange
        }
    }

    fn version(&self) -> u32 {
        u32::from(!self.is_local())
    }

    fn upgrade(&self, from: u32) -> Option<String> {
        let tags =
            "writes its stack, stage and ID tags, and uploads nothing when its code did not change";
        (from == 0).then(|| tags.to_owned())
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
            crate::remote::tags(request.identity)?;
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
                let prior = request.prior.map(|prior| prior.props);
                for note in crate::durable::notes(props, prior) {
                    forecast = forecast.note(note);
                }
                let removed = crate::durable::removed(props, prior);
                if !removed.is_empty() {
                    let stored = self.stored(&name, removed).await?;
                    let objects = crate::durable::storage(&self.account_id()?, &name, stored);
                    if !objects.is_empty() {
                        forecast = forecast.takes(spelter::Contents {
                            objects,
                            ..Default::default()
                        });
                    }
                }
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
        let script = crate::remote::script_name(request.identity);
        let mut contents = self.worker_contents(Some(&script)).await?;
        if !request.props.classes.is_empty() {
            let stored = self.stored(&script, &request.props.classes).await?;
            let account = self.account_id()?;
            (contents.objects).extend(crate::durable::storage(&account, &script, stored));
        }
        Ok(contents)
    }

    async fn observe(&self, request: Observe<'_, Worker<B>>) -> Result<Option<Found<WorkerAttrs>>> {
        if !self.is_local() {
            return self.worker_observe(request.identity, request.props).await;
        }
        let name = local::name(request.identity);
        let Some(on_disk) = LocalWorker::on_disk(&name)? else {
            return Ok(None);
        };
        let config = local::worker_config(&std::path::absolute(local::root())?, &name);
        let evidence = spelter::Evidence {
            named_for_instance: on_disk.name.as_deref() == Some(name.as_str()),
            ..spelter::Evidence::default()
        };
        let attrs = WorkerAttrs {
            service: crate::remote::service_name(&name, request.props),
            owner: crate::remote::owner_tag(request.identity),
            name,
            url: None,
            digest: on_disk.digest,
            version: None,
            account_id: None,
            config: Some(config.to_string_lossy().into_owned()),
            public: request.props.public,
            fixtures: on_disk.fixtures,
        };
        Ok(Some(Found::new(attrs, evidence)))
    }

    async fn apply(&self, request: Apply<'_, Worker<B>>) -> Result<WorkerAttrs> {
        let (allow, secrets) = crate::binding::split(request.given)?;
        if !self.is_local() {
            return self
                .worker_apply(
                    request.identity,
                    (request.props, request.prior.map(|prior| prior.props)),
                    allow,
                    &secrets,
                    request.changes.given(),
                    |evidence| request.may_write(evidence),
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
            let may_write = |evidence: &spelter::Evidence| request.may_write(evidence);
            return self.worker_delete(request.identity, may_write).await;
        }
        LocalWorker::delete(&local::name(request.identity))
    }
}
