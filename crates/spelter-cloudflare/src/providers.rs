use spelter::{
    Apply, Bindings, Delete, Error, Forecast, Found, Observe, Planning, Provider, PublicAttrs,
    Result,
};

use crate::Cloudflare;
use crate::ai::{SearchInstance, SearchInstanceAttrs};
use crate::container::ImageSource;
use crate::d1::{Database, DatabaseAttrs, Migrations};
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
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> Result<Self::Attrs>;

    fn kept_locally(_: &Apply<'_, Self>, _: &Self::Attrs) -> Result<()> {
        Ok(())
    }

    fn forgotten_locally(_: &Self::Props, _: &Self::Attrs) -> Result<()> {
        Ok(())
    }
}

fn public<R: spelter::Resource>(attrs: &R::Attrs) -> Result<PublicAttrs<R>> {
    Ok(serde_json::from_value(serde_json::to_value(attrs)?)?)
}

impl Standing for Namespace {
    const KIND: &'static str = "kv";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> Result<NamespaceAttrs> {
        let title = props.title.clone().unwrap_or_else(|| local::name(identity));
        Ok(NamespaceAttrs {
            id: local::id(&title),
            title,
            account_id: None,
            jurisdiction: props.jurisdiction.clone(),
        })
    }
}

impl Standing for crate::worker::Domain {
    const KIND: &'static str = "domains";
    fn local_attrs(
        _: spelter::Identity<'_>,
        props: &Self::Props,
    ) -> Result<crate::worker::DomainAttrs> {
        Ok(crate::worker::DomainAttrs {
            id: local::id(&props.hostname),
            url: format!("https://{}", props.hostname),
            zone_id: None,
            account_id: None,
            worker: props.worker.clone(),
        })
    }
}

impl Standing for crate::identity::Identity {
    const KIND: &'static str = "worker-ids";
    fn local_attrs(
        _: spelter::Identity<'_>,
        props: &Self::Props,
    ) -> Result<crate::identity::IdentityAttrs> {
        let id = local::id(&props.name);
        Ok(crate::identity::IdentityAttrs::new(
            id,
            props.name.clone(),
            None,
        ))
    }
}

impl Standing for crate::container::Application {
    const KIND: &'static str = "containers";
    fn local_attrs(
        identity: spelter::Identity<'_>,
        props: &Self::Props,
    ) -> Result<crate::container::ApplicationAttrs> {
        let name = local::name(identity);
        Ok(crate::container::ApplicationAttrs {
            id: local::id(&name),
            name,
            image: match &props.image {
                ImageSource::Executable { digest: image, .. }
                | ImageSource::Reference(image)
                | ImageSource::Directory { path: image } => image.clone(),
            },
            instance: props.instance,
            max_instances: props.max_instances,
            internet: None,
            namespace_id: None,
            account_id: None,
        })
    }

    fn kept_locally(request: &Apply<'_, Self>, _: &Self::Attrs) -> Result<()> {
        local::contain(request.props, request.changes.prop("files"))
    }

    fn forgotten_locally(props: &Self::Props, _: &Self::Attrs) -> Result<()> {
        local::forget_container(&props.script, &props.class)
    }
}

impl<T: 'static> Standing for Queue<T> {
    const KIND: &'static str = "queues";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> Result<QueueAttrs> {
        Ok(QueueAttrs {
            name: props.name.clone().unwrap_or_else(|| local::name(identity)),
            id: None,
            account_id: None,
            delivery_delay: props.delivery_delay,
            message_retention_period: props.message_retention_period,
        })
    }
}

impl Standing for Consumer {
    const KIND: &'static str = "consumers";
    fn local_attrs(_: spelter::Identity<'_>, props: &Self::Props) -> Result<ConsumerAttrs> {
        Ok(ConsumerAttrs {
            queue: props.queue.clone(),
            script: props.script.clone(),
            consumer_id: None,
            queue_id: None,
            account_id: None,
        })
    }
}

impl Standing for Bucket {
    const KIND: &'static str = "r2";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> Result<BucketAttrs> {
        Ok(BucketAttrs {
            name: props.name.clone().unwrap_or_else(|| local::name(identity)),
            account_id: None,
            storage_class: props.storage_class,
            created: None,
        })
    }
}

impl Standing for Database {
    const KIND: &'static str = "d1";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> Result<DatabaseAttrs> {
        let name = props.name.clone().unwrap_or_else(|| local::name(identity));
        Ok(DatabaseAttrs {
            id: local::id(&name),
            name,
            account_id: None,
            read_replication: props.read_replication,
        })
    }

    fn kept_locally(request: &Apply<'_, Self>, attrs: &Self::Attrs) -> Result<()> {
        local::keep_migrations(&attrs.id, request.props.migrations.as_ref())
    }

    fn forgotten_locally(_: &Self::Props, attrs: &Self::Attrs) -> Result<()> {
        local::keep_migrations(&attrs.id, None)
    }
}

impl Standing for Index {
    const KIND: &'static str = "vectorize";
    fn local_attrs(identity: spelter::Identity<'_>, props: &Self::Props) -> Result<IndexAttrs> {
        Ok(IndexAttrs {
            name: props.name.clone().unwrap_or_else(|| local::name(identity)),
            account_id: None,
            metadata_indexes: props.metadata_indexes.clone(),
            created: None,
        })
    }
}

impl Standing for SearchInstance {
    const KIND: &'static str = "ai-search";
    const LOOKUP: bool = true;
    fn local_attrs(_: spelter::Identity<'_>, props: &Self::Props) -> Result<SearchInstanceAttrs> {
        Ok(SearchInstanceAttrs {
            name: props.name.clone(),
        })
    }
}

impl Standing for Secret {
    const KIND: &'static str = "secrets";
    const LOOKUP: bool = true;
    fn local_attrs(_: spelter::Identity<'_>, props: &Self::Props) -> Result<SecretAttrs> {
        Ok(SecretAttrs {
            store_id: props.store_id.clone(),
            name: props.name.clone(),
        })
    }
}

fn manages(r: &spelter::Inspection<'_>) -> spelter::Description {
    let mut props = r.props.clone();
    let mut description = spelter::Description::default();
    let image = &r.props["image"];
    if let Some(fields) = props.as_object_mut()
        && ["reference", "directory"]
            .iter()
            .all(|kind| image[kind].is_null())
        && fields.remove("image").is_some()
    {
        for (key, digest) in [
            ("executable", "/executable/executable/digest"),
            ("image", "/executable/digest"),
        ] {
            match image.pointer(digest).and_then(|digest| digest.as_str()) {
                Some(digest) => drop(description.artifacts.insert(key.into(), digest.into())),
                None => description.unpinned.push(key.into()),
            }
        }
    }
    if let Some(Migrations { directory, files }) = (props.as_object_mut())
        .and_then(|props| serde_json::from_value(props.remove("migrations")?).ok())
    {
        let files = files.into_iter();
        let named = files.map(|(name, digest)| (format!("{directory}/{name}"), digest));
        description.artifacts.extend(named);
    }
    description.access = Some(serde_json::json!({ "manages": props }));
    description
}

async fn local_plan<R: Standing>(request: Planning<'_, R>) -> Result<Forecast<R>> {
    let forecast = request.forecast();
    Ok(match request.props {
        Some(props) => forecast.attrs(&public::<R>(&R::local_attrs(request.identity, props)?)?),
        None => forecast,
    })
}

fn local_observe<R: Standing>(request: Observe<'_, R>) -> Result<Option<Found<PublicAttrs<R>>>> {
    if R::LOOKUP || request.identity.instance == "lookup" {
        let attrs = public::<R>(&R::local_attrs(request.identity, request.props)?)?;
        return Ok(Some(Found::new(attrs, spelter::Evidence::default())));
    }
    local::observe(R::KIND, request.identity)
}

fn local_apply<R: Standing>(request: Apply<'_, R>) -> Result<R::Attrs> {
    if R::LOOKUP {
        return Err(Error::invalid(format!(
            "Spelter does not create {}; declare it with `cx.lookup`",
            R::TYPE
        )));
    }
    let attrs = R::local_attrs(request.identity, request.props)?;
    R::kept_locally(&request, &attrs)?;
    local::apply(R::KIND, request.identity, &attrs)?;
    Ok(attrs)
}

impl Cloudflare {
    fn placed<R: crate::remote::Remote>(&self, name: String) -> Result<String> {
        if self.is_local() {
            return Ok(name);
        }
        Ok(format!("{}/{}/{name}", self.account_id()?, R::KIND))
    }
}

macro_rules! managed_provider {
    ($resource:ty $(, $generic:ident)*; $holds:expr) => {
        impl<$($generic: 'static),*> Provider<$resource> for Cloudflare {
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
                self.placed::<$resource>(address)
            }

            fn claim(
                &self,
                identity: spelter::Identity<'_>,
                props: &<$resource as spelter::Resource>::Props,
            ) -> Result<String> {
                let claim = <$resource as crate::remote::Remote>::claim(identity, props);
                self.placed::<$resource>(claim)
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

            async fn apply(
                &self,
                request: Apply<'_, $resource>,
            ) -> Result<<$resource as spelter::Resource>::Attrs> {
                if self.is_local() {
                    return local_apply(request);
                }
                self.remote_apply(request).await
            }

            async fn contents(&self, request: Delete<'_, $resource>) -> Result<spelter::Contents> {
                if self.is_local() {
                    return Ok(spelter::Contents::default());
                }
                self.remote_contents(request).await
            }

            async fn delete(&self, request: Delete<'_, $resource>) -> Result<()> {
                if self.is_local() {
                    let attrs = <$resource as Standing>::local_attrs(request.identity, request.props)?;
                    <$resource as Standing>::forgotten_locally(request.props, &attrs)?;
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
managed_provider!(crate::identity::Identity; None::<&str>);
managed_provider!(crate::container::Application; Some("the disk of every container it runs"));

macro_rules! lookup_provider {
    ($resource:ty, $find:path) => {
        impl Provider<$resource> for Cloudflare {
            fn describe(&self, r: &spelter::Inspection<'_>) -> spelter::Description {
                manages(r)
            }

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

            async fn apply(
                &self,
                _: Apply<'_, $resource>,
            ) -> Result<<$resource as spelter::Resource>::Attrs> {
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

macro_rules! plain_provider {
    ($resource:ty, $attrs:ty $(, $generic:ident)*) => {
        impl<$($generic: 'static),*> crate::remote::Remote for $resource {
            const KIND: &'static str = <$resource as crate::remote::plain::Plain>::KIND;
            const DRIFTS: bool = true;

            async fn drifted(
                api: &crate::remote::Api,
                account: &str,
                request: &Planning<'_, Self>,
                name: &str,
            ) -> Result<Vec<String>> {
                crate::remote::plain::drifted::<Self>(api, account, request, name).await
            }

            async fn not_looked_up(
                api: &crate::remote::Api,
                account: &str,
                name: &str,
                props: &Self::Props,
            ) -> Result<()> {
                crate::remote::plain::alone::<Self>(api, account, name, props).await
            }

            fn name(identity: spelter::Identity<'_>, props: &Self::Props) -> String {
                crate::remote::plain::name::<Self>(identity, props)
            }

            fn generated(props: &Self::Props) -> bool {
                crate::remote::plain::generated::<Self>(props)
            }

            fn same(found: &$attrs, recorded: &$attrs) -> bool {
                crate::remote::plain::same::<Self>(found, recorded)
            }

            fn address(identity: spelter::Identity<'_>, props: &Self::Props) -> String {
                crate::remote::plain::address::<Self>(identity, props)
            }

            fn claim(identity: spelter::Identity<'_>, props: &Self::Props) -> String {
                <Self as crate::remote::plain::Plain>::claim(props)
                    .unwrap_or_else(|| Self::address(identity, props))
            }

            fn found_name(attrs: &$attrs) -> &str {
                &attrs.name
            }

            fn object_id(attrs: &$attrs) -> String {
                crate::remote::plain::id::<Self>(attrs)
            }

            async fn find(
                api: &crate::remote::Api,
                account: &str,
                name: &str,
                props: &Self::Props,
                hint: Option<&$attrs>,
            ) -> Result<Option<$attrs>> {
                crate::remote::plain::find::<Self>(api, account, name, props, hint).await
            }

            async fn create(
                api: &crate::remote::Api,
                account: &str,
                name: &str,
                request: &Apply<'_, Self>,
            ) -> Result<Self::Attrs> {
                crate::remote::plain::create::<Self>(api, account, name, request).await
            }

            async fn update(
                api: &crate::remote::Api,
                account: &str,
                name: &str,
                request: &Apply<'_, Self>,
                found: $attrs,
            ) -> Result<Self::Attrs> {
                crate::remote::plain::update::<Self>(api, account, name, request, found).await
            }

            async fn contents(
                api: &crate::remote::Api,
                account: &str,
                found: &$attrs,
            ) -> Result<spelter::Contents> {
                crate::remote::plain::contents::<Self>(api, account, found).await
            }

            async fn delete(api: &crate::remote::Api, account: &str, found: &$attrs) -> Result<()> {
                crate::remote::plain::delete::<Self>(api, account, found).await
            }

            fn unsettled(request: &Planning<'_, Self>, forecast: Forecast<Self>) -> Forecast<Self> {
                crate::remote::plain::unsettled::<Self>(request, forecast)
            }

            fn forecast(
                request: &Planning<'_, Self>,
                name: &str,
                account: &str,
                forecast: Forecast<Self>,
            ) -> Forecast<Self> {
                let forecast = crate::remote::plain::forecast::<Self>(request, name, account, forecast);
                forecast.know(|attrs| &attrs.name, &name.to_owned())
            }
        }

        impl crate::remote::Accounted for $attrs {
            fn account(&self) -> Option<&String> {
                self.account_id.as_ref()
            }
        }

        impl<$($generic: 'static),*> Standing for $resource {
            const KIND: &'static str = <$resource as crate::remote::plain::Plain>::KIND;
            fn local_attrs(
                identity: spelter::Identity<'_>,
                props: &Self::Props,
            ) -> Result<Self::Attrs> {
                crate::remote::plain::local::<Self>(identity, props)
            }

            fn kept_locally(request: &Apply<'_, Self>, attrs: &Self::Attrs) -> Result<()> {
                <Self as crate::remote::plain::Plain>::kept_locally(request, attrs)
            }

            fn forgotten_locally(_: &Self::Props, attrs: &Self::Attrs) -> Result<()> {
                <Self as crate::remote::plain::Plain>::forgotten_locally(attrs)
            }
        }

        managed_provider!($resource $(, $generic)*; <$resource as crate::remote::plain::Plain>::HOLDS);
    };
}

plain_provider!(
    crate::secrets_store::Store,
    crate::secrets_store::StoreAttrs
);
plain_provider!(
    crate::turnstile::Widget,
    crate::turnstile::PublicWidgetAttrs
);
plain_provider!(crate::mtls::Certificate, crate::mtls::CertificateAttrs);
plain_provider!(crate::tunnel::Tunnel, crate::tunnel::PublicTunnelAttrs);
plain_provider!(crate::hyperdrive::Config, crate::hyperdrive::ConfigAttrs);
plain_provider!(crate::private::Service, crate::private::ServiceAttrs);
plain_provider!(crate::private::Postgres, crate::private::PostgresAttrs);
plain_provider!(
    crate::workflows::Subscription,
    crate::workflows::SubscriptionAttrs
);
plain_provider!(crate::flags::App, crate::flags::AppAttrs);
plain_provider!(crate::flags::Flag<T, A>, crate::flags::FlagAttrs, T, A);
plain_provider!(crate::tunnel::Ingress, crate::tunnel::IngressAttrs);
plain_provider!(
    crate::secrets_store::ManagedSecret,
    crate::secrets_store::ManagedSecretAttrs
);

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
        let mut description = crate::remote::worker_description(
            r,
            &crate::remote::disclosed!(crate::worker::WorkerProps {
                public, crons, events, classes, containers, online, workflows, entrypoints;
                module, compatibility_date, compatibility_flags, logs, cpu_ms, subrequests,
                renamed_classes, schemas, jobs, object_updates, assets, asset_handling, placement
            }),
            "module",
            Some("assets"),
        );
        if let Some(serde_json::Value::Object(access)) = &mut description.access {
            let none = |value: &serde_json::Value| value.as_array().is_some_and(Vec::is_empty);
            access.retain(|field, value| {
                !(["classes", "workflows"].contains(&field.as_str()) && none(value))
            });
        }
        description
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

    fn named_only_there(&self, by: &str) -> bool {
        !self.is_local() && by == <Worker<()> as spelter::Resource>::TYPE
    }

    fn stable_identity(&self, identity: spelter::Identity<'_>) -> Option<Forecast<Worker<B>>> {
        let forecast = Forecast::<Worker<B>>::update()
            .know(|w| &w.name, &local::name(identity))
            .know(|w| &w.owner, &crate::remote::owner_tag(identity));
        Some(forecast)
    }

    async fn plan(&self, request: Planning<'_, Worker<B>>) -> Result<Forecast<Worker<B>>> {
        let owner = crate::remote::owner_tag(request.identity);
        if let Some(files) = request.props.and_then(|props| props.assets.as_ref()) {
            crate::remote::worker::check_files(files)?;
        }
        if self.is_local() {
            local::check_signed(request.given())?;
        }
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
            forecast = match crate::tail::consumers(request.given()) {
                Some(consumers) => {
                    forecast.know(|w| &w.tailed_by, &crate::tail::recorded(consumers))
                }
                None => forecast.unknown(|w| &w.tailed_by),
            };
            if let Some(prior) = request.prior
                && let Some(refusal) = crate::mtls::replaced_in_use(request.given(), prior.given)
            {
                return Err(Error::invalid(refusal));
            }
            if let Some(props) = request.props {
                let prior = request.prior.map(|prior| prior.props);
                if let Some(occupied) = crate::durable::occupied(props, prior) {
                    return Err(Error::invalid(occupied));
                }
                if !props.schemas.is_empty() {
                    let last = request.prior.map(|p| (p.props, &*p.attrs.digest));
                    let had = self.schemas_ran(request.identity, last).await?;
                    if let Some(edited) = crate::durable::edited(props, &had) {
                        return Err(edited);
                    }
                }
                if let Some(long) = crate::workflows::too_long(&name, props) {
                    return Err(Error::invalid(long));
                }
                let (flows, objects) = self.workflow_changes(&name, &props.workflows).await?;
                for note in crate::durable::notes(props, prior).into_iter().chain(flows) {
                    forecast = forecast.note(note);
                }
                let given = request.changes.given();
                if let Some(note) = crate::durable::update_note(props, prior, given) {
                    forecast = forecast.note(note);
                }
                let removed = crate::durable::removed(props, prior);
                if !removed.is_empty() || !objects.is_empty() {
                    forecast = forecast.takes(spelter::Contents {
                        unseen: crate::durable::storage(&name, removed),
                        objects,
                        ..Default::default()
                    });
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
            .know(|w| &w.tailed_by, &None)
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

    fn tell(&self, before: Option<&WorkerAttrs>, now: &WorkerAttrs) -> Option<String> {
        let url = now
            .url
            .as_deref()
            .filter(|url| url.ends_with(".workers.dev"))?;
        let new = before.is_none_or(|before| before.url.as_deref() != Some(url));
        new.then(|| {
            format!(
                "{url} is a new address. For up to half a minute Cloudflare can answer 404 with error code 1042."
            )
        })
    }

    async fn contents(&self, request: Delete<'_, Worker<B>>) -> Result<spelter::Contents> {
        if self.is_local() {
            return Ok(Default::default());
        }
        let script = crate::remote::script_name(request.identity);
        let mut contents = self.worker_contents(Some(&script)).await?;
        (contents.unseen).extend(crate::durable::storage(&script, &request.props.classes));
        let (_, instances) = self.workflow_changes(&script, &[]).await?;
        contents.objects.extend(instances);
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
            tailed_by: None,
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
                    (
                        request.props,
                        request.prior.map(|p| (p.props, &*p.attrs.digest)),
                    ),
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
            tailed_by: None,
        })
    }

    async fn delete(&self, request: Delete<'_, Worker<B>>) -> Result<()> {
        if !self.is_local() {
            let script = crate::remote::script_name(request.identity);
            self.circle_may_go(&script, request.circle).await?;
            self.delete_undeclared(&script, &[]).await?;
            let may_write = |evidence: &spelter::Evidence| request.may_write(evidence);
            return self
                .worker_delete(request.identity, request.circle, may_write)
                .await;
        }
        LocalWorker::delete(&local::name(request.identity))
    }
}
