use std::collections::BTreeMap;
use std::future::Future;

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{
    Apply, AsRecorded, Delete, Error, Evidence, Forecast, Found, Identity, NameOptions, Observe,
    Parent, Planning, PublicAttrs, Resource, Result,
};

use super::Cloudflare;
use super::api::Api;
use super::tags_of;
use super::worker::Whose;
use crate::ai::{SearchInstance, SearchInstanceAttrs};
use crate::d1::{Database, DatabaseAttrs};
use crate::identity::{Identity as WorkerIdentity, IdentityAttrs};
use crate::kv::{Namespace, NamespaceAttrs};
use crate::queues::{Queue, QueueAttrs};
use crate::r2::{Bucket, BucketAttrs, StorageClass};
use crate::secrets_store::{Secret, SecretAttrs};
use crate::vectorize::{Index, IndexAttrs, MetadataType};
use crate::worker::{Domain, DomainAttrs};

pub(crate) fn generated(identity: Identity<'_>, max: usize) -> String {
    identity.physical_name_with(&NameOptions::default().lowercase().max_length(max))
}

#[derive(Deserialize)]
struct D1Record {
    uuid: String,
    name: String,
    #[serde(default)]
    read_replication: Option<Value>,
}

pub(super) async fn pages<T: serde::de::DeserializeOwned>(
    api: &Api,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Vec<T>> {
    const PER_PAGE: usize = 100;
    let mut all = Vec::new();
    for page in 1.. {
        let page = page.to_string();
        let per_page = PER_PAGE.to_string();
        let request = api
            .request(Method::GET, path)
            .query(query)
            .query(&[("page", page.as_str()), ("per_page", per_page.as_str())]);
        let items: Vec<T> = api.send(request).await?;
        let done = items.len() < PER_PAGE;
        all.extend(items);
        if done {
            break;
        }
    }
    Ok(all)
}

pub(crate) trait Remote: Resource {
    const KIND: &'static str;
    const DRIFTS: bool = false;

    fn name(identity: Identity<'_>, props: &Self::Props) -> String;

    fn generated(props: &Self::Props) -> bool;

    fn same(found: &PublicAttrs<Self>, recorded: &PublicAttrs<Self>) -> bool;

    fn identifies(_attrs: &PublicAttrs<Self>) -> bool {
        true
    }

    fn held(
        _: &Api,
        _: &str,
        _: Identity<'_>,
        _: &Self::Props,
        _: &PublicAttrs<Self>,
    ) -> impl Future<Output = Result<(Option<Parent>, Option<String>)>> + Send {
        async { Ok((None, None)) }
    }

    fn declares(_: &Self::Props, _: &Parent) -> bool {
        false
    }

    fn address(identity: Identity<'_>, props: &Self::Props) -> String {
        Self::name(identity, props)
    }

    fn claim(identity: Identity<'_>, props: &Self::Props) -> String {
        Self::address(identity, props)
    }

    fn found_name(attrs: &PublicAttrs<Self>) -> &str;

    fn object_id(attrs: &PublicAttrs<Self>) -> String {
        Self::found_name(attrs).to_owned()
    }

    fn find(
        api: &Api,
        account: &str,
        name: &str,
        props: &Self::Props,
        hint: Option<&PublicAttrs<Self>>,
    ) -> impl Future<Output = Result<Option<PublicAttrs<Self>>>> + Send;

    fn create(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
    ) -> impl Future<Output = Result<Self::Attrs>> + Send;

    fn update(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
        found: PublicAttrs<Self>,
    ) -> impl Future<Output = Result<Self::Attrs>> + Send;

    fn delete(
        api: &Api,
        account: &str,
        found: &PublicAttrs<Self>,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Finishes a removal that stopped after the object itself was deleted.
    fn gone(_: &Api, _: &str, _: &str) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self>;

    fn unsettled(_: &Planning<'_, Self>, forecast: Forecast<Self>) -> Forecast<Self> {
        forecast
    }

    fn drifted(
        _: &Api,
        _: &str,
        _: &Planning<'_, Self>,
        _: &str,
    ) -> impl Future<Output = Result<Vec<String>>> + Send {
        async { Ok(Vec::new()) }
    }

    fn not_looked_up(
        _: &Api,
        _: &str,
        _: &str,
        _: &Self::Props,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    fn contents(
        _: &Api,
        _: &str,
        _: &PublicAttrs<Self>,
    ) -> impl Future<Output = Result<spelter::Contents>> + Send {
        async { Ok(spelter::Contents::default()) }
    }
}

fn same_account(recorded: Option<&String>, account: &str) -> Result<()> {
    match recorded {
        Some(recorded) if recorded != account => Err(Error::conflict(format!(
            "this resource is in account {recorded}, and the provider now manages {account}. Destroy it there first"
        ))),
        _ => Ok(()),
    }
}

pub(crate) trait Accounted {
    fn account(&self) -> Option<&String>;
}

macro_rules! accounted {
    ($($attrs:ty),*) => {$(
        impl Accounted for $attrs {
            fn account(&self) -> Option<&String> {
                self.account_id.as_ref()
            }
        }
    )*};
}

accounted!(
    NamespaceAttrs,
    QueueAttrs,
    BucketAttrs,
    DatabaseAttrs,
    IndexAttrs,
    DomainAttrs,
    IdentityAttrs,
    crate::container::ApplicationAttrs
);

impl Cloudflare {
    pub(crate) async fn remote_plan<R: Remote>(
        &self,
        request: Planning<'_, R>,
    ) -> Result<Forecast<R>> {
        let forecast = request.forecast();
        let Some(props) = request.props else {
            return Ok(R::unsettled(&request, forecast));
        };
        let account = self.account_id()?;
        let name = R::name(request.identity, props);
        let mut forecast = R::forecast(&request, &name, &account, forecast);
        if R::DRIFTS {
            for note in R::drifted(self.api().await?, &account, &request, &name).await? {
                forecast = forecast.note(note);
            }
        }
        Ok(forecast)
    }

    async fn evidence<R: Remote>(
        api: &Api,
        account: &str,
        identity: Identity<'_>,
        props: &R::Props,
        found: &PublicAttrs<R>,
        recorded: Option<&PublicAttrs<R>>,
    ) -> Result<Evidence> {
        let recorded = as_recorded::<R>(found, recorded);
        let (parent, never_taken) = match recorded {
            AsRecorded::Same => (None, None),
            _ => R::held(api, account, identity, props, found).await?,
        };
        let address = R::address(identity, props);
        let written = super::api::written_key(R::KIND, &address, identity.instance);
        let ours = api
            .written(&written)
            .is_some_and(|id| id == R::object_id(found));
        Ok(Evidence {
            recorded,
            named_for_instance: ours
                || R::generated(props) && R::found_name(found) == R::name(identity, props),
            parent,
            never_taken,
            ..Evidence::default()
        })
    }

    pub(crate) async fn remote_observe<R: Remote>(
        &self,
        request: Observe<'_, R>,
    ) -> Result<Option<Found<PublicAttrs<R>>>>
    where
        PublicAttrs<R>: Accounted,
    {
        let account = self.account_id()?;
        same_account(request.attrs.and_then(Accounted::account), &account)?;
        let api = self.api().await?;
        let name = R::name(request.identity, request.props);
        let Some(found) = R::find(api, &account, &name, request.props, request.attrs).await? else {
            if request.identity.instance == "lookup" {
                R::not_looked_up(api, &account, &name, request.props).await?;
            }
            return Ok(None);
        };
        let evidence = Self::evidence::<R>(
            api,
            &account,
            request.identity,
            request.props,
            &found,
            request.attrs,
        )
        .await?;
        Ok(Some(Found::new(found, evidence)))
    }

    pub(crate) async fn remote_apply<R: Remote>(&self, request: Apply<'_, R>) -> Result<R::Attrs>
    where
        PublicAttrs<R>: Accounted,
    {
        let account = self.account_id()?;
        same_account(request.attrs.and_then(Accounted::account), &account)?;
        let api = self.api().await?;
        let name = R::name(request.identity, request.props);
        match R::find(api, &account, &name, request.props, request.attrs).await? {
            None if request.prior.is_some() || request.adopting => Err(Error::not_found(format!(
                "{name} no longer exists. Plan again to create it"
            ))),
            None => R::create(api, &account, &name, &request).await,
            Some(found) => {
                let fresh = Self::evidence::<R>(
                    api,
                    &account,
                    request.identity,
                    request.props,
                    &found,
                    request.attrs,
                )
                .await?;
                let parent = fresh.parent.as_ref();
                let declared = parent.map(|parent| R::declares(request.props, parent));
                if !request.may_write_under(&fresh, declared) {
                    return Err(if request.adopting {
                        Error::conflict(format!(
                            "{} {name} changed since adoption was approved. Plan again",
                            R::TYPE
                        ))
                    } else {
                        changed::<R>(&found, request.attrs)
                            .unwrap_or_else(|| not_ours::<R>(R::found_name(&found)))
                    });
                }
                R::update(api, &account, &name, &request, found).await
            }
        }
    }

    pub(crate) async fn remote_contents<R: Remote>(
        &self,
        request: Delete<'_, R>,
    ) -> Result<spelter::Contents> {
        let account = self.account_id()?;
        let api = self.api().await?;
        let name = R::name(request.identity, request.props);
        match R::find(api, &account, &name, request.props, request.attrs).await? {
            Some(found) => R::contents(api, &account, &found).await,
            None => Ok(spelter::Contents::default()),
        }
    }

    pub(crate) async fn remote_delete<R: Remote>(&self, request: Delete<'_, R>) -> Result<()>
    where
        PublicAttrs<R>: Accounted,
    {
        let account = self.account_id()?;
        same_account(request.attrs.and_then(Accounted::account), &account)?;
        let api = self.api().await?;
        let name = R::name(request.identity, request.props);
        let Some(found) = R::find(api, &account, &name, request.props, request.attrs).await? else {
            return R::gone(api, &account, &name).await;
        };
        let fresh = Self::evidence::<R>(
            api,
            &account,
            request.identity,
            request.props,
            &found,
            request.attrs,
        )
        .await?;
        let parent = fresh.parent.as_ref();
        let declared = parent.map(|parent| R::declares(request.props, parent));
        if !request.may_write_under(&fresh, declared) {
            return Err(changed::<R>(&found, request.attrs).unwrap_or_else(|| {
                Error::conflict(format!(
                    "refusing to delete {}: nothing shows that this stack created it. Deploy with --adopt to take it over first, or delete it by hand",
                    R::found_name(&found)
                ))
            }));
        }
        R::delete(api, &account, &found).await
    }
}

fn as_recorded<R: Remote>(found: &PublicAttrs<R>, recorded: Option<&PublicAttrs<R>>) -> AsRecorded {
    match recorded {
        Some(recorded) if R::same(found, recorded) => AsRecorded::Same,
        Some(recorded) if R::identifies(recorded) && R::identifies(found) => AsRecorded::Different,
        _ => AsRecorded::Unknown,
    }
}

fn changed<R: Remote>(found: &PublicAttrs<R>, recorded: Option<&PublicAttrs<R>>) -> Option<Error> {
    let recorded = recorded?;
    let name = R::found_name(found);
    let replaced = as_recorded::<R>(found, Some(recorded)) == AsRecorded::Different;
    (replaced && name == R::found_name(recorded)).then(|| {
        Error::conflict(format!(
            "{} {name} changed since it was planned. Plan again",
            R::TYPE
        ))
    })
}

fn not_ours<R: Remote>(name: &str) -> Error {
    Error::conflict(format!(
        "{} {name} already exists, and nothing shows that this stack created it: Cloudflare keeps no owner on it, and the name was fixed by hand rather than generated for this stack. If it is this stack's, for example after a deploy that lost Cloudflare's reply, deploy with --adopt to take it over",
        R::TYPE
    ))
}

#[derive(Deserialize)]
struct KvRecord {
    id: String,
    title: String,
    #[serde(default)]
    jurisdiction: Option<String>,
}

impl KvRecord {
    fn attrs(self, account: &str) -> NamespaceAttrs {
        NamespaceAttrs {
            id: self.id,
            title: self.title,
            account_id: Some(account.to_owned()),
            jurisdiction: self.jurisdiction,
        }
    }
}

macro_rules! remote_name {
    ($attrs:ty, $field:ident, $limit:literal) => {
        fn name(identity: Identity<'_>, props: &Self::Props) -> String {
            props
                .$field
                .clone()
                .unwrap_or_else(|| generated(identity, $limit))
        }

        fn generated(props: &Self::Props) -> bool {
            props.$field.is_none()
        }

        fn found_name(attrs: &$attrs) -> &str {
            &attrs.$field
        }
    };
}

impl Remote for Namespace {
    const KIND: &'static str = "kv";

    remote_name!(NamespaceAttrs, title, 512);

    fn same(found: &NamespaceAttrs, recorded: &NamespaceAttrs) -> bool {
        found.id == recorded.id
    }

    /// A namespace [keeps its ID](https://developers.cloudflare.com/api/kv/namespaces/methods/update/) when its title changes.
    fn address(identity: Identity<'_>, _: &Self::Props) -> String {
        identity.instance.to_owned()
    }

    fn claim(identity: Identity<'_>, props: &Self::Props) -> String {
        Self::name(identity, props)
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        _: &Self::Props,
        hint: Option<&NamespaceAttrs>,
    ) -> Result<Option<NamespaceAttrs>> {
        let path = format!("/accounts/{account}/storage/kv/namespaces");
        let mut all: Vec<KvRecord> = pages(api, &path, &[]).await?;
        let by_id = hint.and_then(|hint| all.iter().position(|ns| ns.id == hint.id));
        let found = by_id.or_else(|| all.iter().position(|ns| ns.title == name));
        Ok(found.map(|index| all.swap_remove(index).attrs(account)))
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
    ) -> Result<NamespaceAttrs> {
        let props = request.props;
        let mut body = json!({"title": name});
        if let Some(jurisdiction) = &props.jurisdiction {
            body["jurisdiction"] = json!(jurisdiction);
        }
        let path = format!("/accounts/{account}/storage/kv/namespaces");
        let created: KvRecord = api
            .send(api.request(Method::POST, &path).json(&body))
            .await?;
        Ok(created.attrs(account))
    }

    async fn update(
        api: &Api,
        account: &str,
        name: &str,
        _: &Apply<'_, Self>,
        found: NamespaceAttrs,
    ) -> Result<NamespaceAttrs> {
        if found.title == name {
            return Ok(found);
        }
        let path = format!("/accounts/{account}/storage/kv/namespaces/{}", found.id);
        let _: Value = api
            .send(
                api.request(Method::PUT, &path)
                    .json(&json!({"title": name})),
            )
            .await?;
        Ok(NamespaceAttrs {
            title: name.to_owned(),
            ..found
        })
    }

    async fn delete(api: &Api, account: &str, found: &NamespaceAttrs) -> Result<()> {
        api.delete(&format!(
            "/accounts/{account}/storage/kv/namespaces/{}",
            found.id
        ))
        .await
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let props = request.props.expect("planned with props");
        let forecast = forecast
            .know(|ns| &ns.title, &name.to_owned())
            .know(|ns| &ns.account_id, &Some(account.to_owned()))
            .know(|ns| &ns.jurisdiction, &props.jurisdiction);
        match request.prior {
            Some(prior) => forecast.know(|ns| &ns.id, &prior.attrs.id),
            None => forecast,
        }
    }
}

#[derive(Deserialize, Default)]
struct QueueSettings {
    #[serde(default)]
    delivery_delay: Option<u32>,
    #[serde(default)]
    message_retention_period: Option<u32>,
}

#[derive(Deserialize)]
struct QueueRecord {
    queue_id: String,
    queue_name: String,
    #[serde(default)]
    settings: Option<QueueSettings>,
}

impl QueueRecord {
    fn attrs(self, account: &str) -> QueueAttrs {
        let settings = self.settings.unwrap_or_default();
        QueueAttrs {
            name: self.queue_name,
            id: Some(self.queue_id),
            account_id: Some(account.to_owned()),
            delivery_delay: settings.delivery_delay,
            message_retention_period: settings.message_retention_period,
        }
    }
}

fn queue_settings(props: &crate::queues::QueueProps) -> Value {
    let mut settings = json!({});
    if let Some(delay) = props.delivery_delay {
        settings["delivery_delay"] = json!(delay);
    }
    if let Some(retention) = props.message_retention_period {
        settings["message_retention_period"] = json!(retention);
    }
    settings
}

impl<T: 'static> Remote for Queue<T> {
    const KIND: &'static str = "queue";

    remote_name!(QueueAttrs, name, 63);

    fn same(found: &QueueAttrs, recorded: &QueueAttrs) -> bool {
        found.id.is_some() && found.id == recorded.id
    }

    fn identifies(attrs: &QueueAttrs) -> bool {
        attrs.id.is_some()
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        _: &Self::Props,
        _: Option<&QueueAttrs>,
    ) -> Result<Option<QueueAttrs>> {
        let all: Vec<QueueRecord> = pages(
            api,
            &format!("/accounts/{account}/queues"),
            &[("name", name)],
        )
        .await?;
        Ok(all
            .into_iter()
            .find(|q| q.queue_name == name)
            .map(|q| q.attrs(account)))
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
    ) -> Result<QueueAttrs> {
        let props = request.props;
        let path = format!("/accounts/{account}/queues");
        let body = json!({"queue_name": name, "settings": queue_settings(props)});
        let created: QueueRecord = api
            .send(api.request(Method::POST, &path).json(&body))
            .await?;
        Ok(created.attrs(account))
    }

    async fn update(
        api: &Api,
        account: &str,
        _: &str,
        request: &Apply<'_, Self>,
        found: QueueAttrs,
    ) -> Result<QueueAttrs> {
        let props = request.props;
        let delay_changes =
            props.delivery_delay.is_some() && props.delivery_delay != found.delivery_delay;
        let retention_changes = props.message_retention_period.is_some()
            && props.message_retention_period != found.message_retention_period;
        if !delay_changes && !retention_changes {
            return Ok(found);
        }
        let id = found
            .id
            .clone()
            .ok_or_else(|| Error::msg("a queue without an ID"))?;
        let path = format!("/accounts/{account}/queues/{id}");
        let updated: QueueRecord = api
            .send(
                api.request(Method::PATCH, &path)
                    .json(&json!({"settings": queue_settings(props)})),
            )
            .await?;
        Ok(updated.attrs(account))
    }

    async fn delete(api: &Api, account: &str, found: &QueueAttrs) -> Result<()> {
        let id = found
            .id
            .as_deref()
            .ok_or_else(|| Error::msg("a queue without an ID"))?;
        api.delete(&format!("/accounts/{account}/queues/{id}"))
            .await
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let forecast = forecast
            .know(|q| &q.name, &name.to_owned())
            .know(|q| &q.account_id, &Some(account.to_owned()));
        match request.prior {
            Some(prior) => forecast.know(|q| &q.id, &prior.attrs.id),
            None => forecast,
        }
    }
}

#[derive(Deserialize)]
struct BucketRecord {
    name: String,
    #[serde(default)]
    storage_class: Option<StorageClass>,
    #[serde(default)]
    creation_date: Option<String>,
}

#[derive(Deserialize)]
struct BucketList {
    #[serde(default)]
    buckets: Vec<BucketRecord>,
}

impl BucketRecord {
    fn attrs(self, account: &str) -> BucketAttrs {
        BucketAttrs {
            name: self.name,
            account_id: Some(account.to_owned()),
            storage_class: Some(self.storage_class.unwrap_or_default()),
            created: self.creation_date,
        }
    }
}

impl Remote for Bucket {
    const KIND: &'static str = "r2";

    remote_name!(BucketAttrs, name, 63);

    /// The [R2 API](https://developers.cloudflare.com/api/r2/buckets/methods/get/) identifies a bucket by name.
    fn same(found: &BucketAttrs, recorded: &BucketAttrs) -> bool {
        found.name == recorded.name
            && (recorded.created.is_none() || found.created == recorded.created)
    }

    fn identifies(attrs: &BucketAttrs) -> bool {
        attrs.created.is_some()
    }

    /// The list of buckets comes in pages a [cursor](https://developers.cloudflare.com/api/r2/buckets/methods/list/) continues.
    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        _: &Self::Props,
        _: Option<&BucketAttrs>,
    ) -> Result<Option<BucketAttrs>> {
        let path = format!("/accounts/{account}/r2/buckets");
        let mut cursor: Option<String> = None;
        loop {
            let mut request = api
                .request(Method::GET, &path)
                .query(&[("name_contains", name), ("per_page", "1000")]);
            if let Some(cursor) = &cursor {
                request = request.query(&[("cursor", cursor)]);
            }
            let (list, info): (BucketList, Value) = api.send_listing(request).await?;
            if let Some(bucket) = list.buckets.into_iter().find(|b| b.name == name) {
                return Ok(Some(bucket.attrs(account)));
            }
            match info["cursor"].as_str().filter(|next| !next.is_empty()) {
                Some(next) if cursor.as_deref() != Some(next) => cursor = Some(next.to_owned()),
                _ => return Ok(None),
            }
        }
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
    ) -> Result<BucketAttrs> {
        let props = request.props;
        let mut body =
            json!({"name": name, "storageClass": props.storage_class.unwrap_or_default()});
        if let Some(location) = &props.location {
            body["locationHint"] = json!(location);
        }
        let path = format!("/accounts/{account}/r2/buckets");
        let created: BucketRecord = api
            .send(api.request(Method::POST, &path).json(&body))
            .await?;
        Ok(created.attrs(account))
    }

    async fn update(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
        found: BucketAttrs,
    ) -> Result<BucketAttrs> {
        let props = request.props;
        let wanted = props.storage_class.unwrap_or_default();
        if found.storage_class == Some(wanted) {
            return Ok(found);
        }
        let class = match wanted {
            StorageClass::Standard => "Standard",
            StorageClass::InfrequentAccess => "InfrequentAccess",
        };
        let path = format!("/accounts/{account}/r2/buckets/{name}");
        let updated: BucketRecord = api
            .send(
                api.request(Method::PATCH, &path)
                    .header("cf-r2-storage-class", class),
            )
            .await?;
        let created = found.created;
        Ok(BucketAttrs {
            created: updated.creation_date.clone().or(created),
            ..updated.attrs(account)
        })
    }

    /// [Deleting a nonempty bucket](https://developers.cloudflare.com/r2/buckets/delete-buckets/#behavior) returns an error.
    async fn delete(api: &Api, account: &str, found: &BucketAttrs) -> Result<()> {
        api.delete(&format!("/accounts/{account}/r2/buckets/{}", found.name))
            .await
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let props = request.props.expect("planned with props");
        let forecast = forecast
            .know(|b| &b.name, &name.to_owned())
            .know(|b| &b.account_id, &Some(account.to_owned()))
            .know(
                |b| &b.storage_class,
                &Some(props.storage_class.unwrap_or_default()),
            );
        match request.prior {
            Some(prior) if prior.attrs.created.is_some() => {
                forecast.know(|b| &b.created, &prior.attrs.created)
            }
            _ => forecast,
        }
    }
}

fn replication(record: &D1Record) -> Option<bool> {
    record
        .read_replication
        .as_ref()
        .and_then(|mode| mode["mode"].as_str())
        .map(|mode| mode == "auto")
}

impl D1Record {
    fn attrs(self, account: &str) -> DatabaseAttrs {
        DatabaseAttrs {
            read_replication: Some(replication(&self).unwrap_or(false)),
            id: self.uuid,
            name: self.name,
            account_id: Some(account.to_owned()),
        }
    }
}

fn replication_mode(enabled: bool) -> Value {
    json!({"mode": if enabled { "auto" } else { "disabled" }})
}

impl Remote for Database {
    const KIND: &'static str = "d1";
    const DRIFTS: bool = true;

    async fn drifted(
        api: &Api,
        account: &str,
        request: &Planning<'_, Self>,
        name: &str,
    ) -> Result<Vec<String>> {
        super::migrations::foresee(api, account, request, name).await
    }

    remote_name!(DatabaseAttrs, name, 64);

    fn same(found: &DatabaseAttrs, recorded: &DatabaseAttrs) -> bool {
        found.id == recorded.id
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        _: &Self::Props,
        _: Option<&DatabaseAttrs>,
    ) -> Result<Option<DatabaseAttrs>> {
        let all: Vec<D1Record> = pages(
            api,
            &format!("/accounts/{account}/d1/database"),
            &[("name", name)],
        )
        .await?;
        let Some(listed) = all.into_iter().find(|db| db.name == name) else {
            return Ok(None);
        };
        // The D1 list JSON schema omits read_replication. The database detail schema includes it.
        // https://developers.cloudflare.com/api/d1/methods/list/
        // https://developers.cloudflare.com/api/d1/methods/get/
        let database: D1Record = api
            .get(&format!("/accounts/{account}/d1/database/{}", listed.uuid))
            .await?;
        Ok(Some(database.attrs(account)))
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
    ) -> Result<DatabaseAttrs> {
        let props = request.props;
        let mut body = json!({"name": name});
        if let Some(location) = &props.location {
            body["primary_location_hint"] = json!(location);
        }
        if let Some(enabled) = props.read_replication {
            body["read_replication"] = replication_mode(enabled);
        }
        let path = format!("/accounts/{account}/d1/database");
        let created: D1Record = api
            .send(api.request(Method::POST, &path).json(&body))
            .await?;
        let created = created.attrs(account);
        match super::migrations::run(api, account, &created, props, true).await {
            Ok(()) => Ok(created),
            Err(failed) => Err(match Self::delete(api, account, &created).await {
                Ok(()) => failed.context(format!("the new database {name} is removed again")),
                Err(_) => failed.context(format!("the new database {name} is not finished")),
            }),
        }
    }

    async fn update(
        api: &Api,
        account: &str,
        _: &str,
        request: &Apply<'_, Self>,
        found: DatabaseAttrs,
    ) -> Result<DatabaseAttrs> {
        let props = request.props;
        super::migrations::run(api, account, &found, props, false).await?;
        let wanted = props.read_replication.unwrap_or(false);
        if found.read_replication == Some(wanted) {
            return Ok(found);
        }
        let path = format!("/accounts/{account}/d1/database/{}", found.id);
        let updated: D1Record = api
            .send(
                api.request(Method::PATCH, &path)
                    .json(&json!({"read_replication": replication_mode(wanted)})),
            )
            .await?;
        Ok(updated.attrs(account))
    }

    async fn delete(api: &Api, account: &str, found: &DatabaseAttrs) -> Result<()> {
        api.delete(&format!("/accounts/{account}/d1/database/{}", found.id))
            .await
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let props = request.props.expect("planned with props");
        let forecast = forecast
            .know(|db| &db.name, &name.to_owned())
            .know(|db| &db.account_id, &Some(account.to_owned()))
            .know(
                |db| &db.read_replication,
                &Some(props.read_replication.unwrap_or(false)),
            );
        match request.prior {
            Some(prior) => forecast.know(|db| &db.id, &prior.attrs.id),
            None => forecast,
        }
    }
}

#[derive(Deserialize)]
struct IndexRecord {
    name: String,
    #[serde(default)]
    created_on: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataIndex {
    property_name: String,
    index_type: MetadataType,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataIndexes {
    #[serde(default)]
    metadata_indexes: Vec<MetadataIndex>,
}

async fn metadata_indexes(
    api: &Api,
    account: &str,
    name: &str,
) -> Result<BTreeMap<String, MetadataType>> {
    let path = format!("/accounts/{account}/vectorize/v2/indexes/{name}/metadata_index/list");
    let list: MetadataIndexes = api.get(&path).await?;
    Ok(list
        .metadata_indexes
        .into_iter()
        .map(|index| (index.property_name, index.index_type))
        .collect())
}

impl Remote for Index {
    const KIND: &'static str = "vectorize";

    remote_name!(IndexAttrs, name, 64);

    /// The [Vectorize API](https://developers.cloudflare.com/api/vectorize/methods/get/) identifies an index by name.
    fn same(found: &IndexAttrs, recorded: &IndexAttrs) -> bool {
        found.name == recorded.name
            && (recorded.created.is_none() || found.created == recorded.created)
    }

    fn identifies(attrs: &IndexAttrs) -> bool {
        attrs.created.is_some()
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        _: &Self::Props,
        _: Option<&IndexAttrs>,
    ) -> Result<Option<IndexAttrs>> {
        let all: Vec<IndexRecord> = api
            .get(&format!("/accounts/{account}/vectorize/v2/indexes"))
            .await?;
        let Some(index) = all.into_iter().find(|index| index.name == name) else {
            return Ok(None);
        };
        Ok(Some(IndexAttrs {
            name: name.to_owned(),
            account_id: Some(account.to_owned()),
            metadata_indexes: metadata_indexes(api, account, name).await?,
            created: index.created_on,
        }))
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
    ) -> Result<IndexAttrs> {
        let props = request.props;
        let mut body = json!({
            "name": name,
            "config": {"dimensions": props.dimensions, "metric": props.metric},
        });
        if let Some(description) = &props.description {
            body["description"] = json!(description);
        }
        let path = format!("/accounts/{account}/vectorize/v2/indexes");
        let created: IndexRecord = api
            .send(api.request(Method::POST, &path).json(&body))
            .await?;
        let found = IndexAttrs {
            name: name.to_owned(),
            account_id: Some(account.to_owned()),
            metadata_indexes: BTreeMap::new(),
            created: created.created_on,
        };
        Self::update(api, account, name, request, found).await
    }

    async fn update(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
        found: IndexAttrs,
    ) -> Result<IndexAttrs> {
        let props = request.props;
        if props.metadata_indexes.len() > 10 {
            return Err(Error::invalid(
                "a Vectorize index filters on at most ten properties",
            ));
        }
        let base = format!("/accounts/{account}/vectorize/v2/indexes/{name}/metadata_index");
        let mut changed = false;
        for (property, kind) in &found.metadata_indexes {
            if props.metadata_indexes.get(property) != Some(kind) {
                let _: Value = api
                    .send(
                        api.request(Method::POST, &format!("{base}/delete"))
                            .json(&json!({"propertyName": property})),
                    )
                    .await?;
                changed = true;
            }
        }
        for (property, kind) in &props.metadata_indexes {
            if found.metadata_indexes.get(property) != Some(kind) {
                let _: Value = api
                    .send(
                        api.request(Method::POST, &format!("{base}/create"))
                            .json(&json!({"propertyName": property, "indexType": kind})),
                    )
                    .await?;
                changed = true;
            }
        }
        // Vectorize returns a mutation ID before applying a metadata index change.
        // https://developers.cloudflare.com/api/vectorize/metadata-indexes/methods/create/
        // https://developers.cloudflare.com/api/vectorize/metadata-indexes/methods/delete/
        let mut pause = std::time::Duration::from_millis(250);
        while changed && metadata_indexes(api, account, name).await? != props.metadata_indexes {
            if pause > std::time::Duration::from_secs(8) {
                return Err(Error::not_ready(format!(
                    "waiting for Vectorize to apply the metadata index changes of {name}"
                )));
            }
            tokio::time::sleep(pause).await;
            pause *= 2;
        }
        Ok(IndexAttrs {
            metadata_indexes: props.metadata_indexes.clone(),
            ..found
        })
    }

    async fn delete(api: &Api, account: &str, found: &IndexAttrs) -> Result<()> {
        api.delete(&format!(
            "/accounts/{account}/vectorize/v2/indexes/{}",
            found.name
        ))
        .await
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let props = request.props.expect("planned with props");
        let forecast = forecast
            .know(|i| &i.name, &name.to_owned())
            .know(|i| &i.account_id, &Some(account.to_owned()))
            .know(|i| &i.metadata_indexes, &props.metadata_indexes);
        match request.prior {
            Some(prior) if prior.attrs.created.is_some() => {
                forecast.know(|i| &i.created, &prior.attrs.created)
            }
            _ => forecast,
        }
    }
}

#[derive(Deserialize)]
struct DomainRecord {
    id: String,
    hostname: String,
    service: String,
    zone_id: String,
}

impl DomainRecord {
    fn attrs(self, account: &str) -> DomainAttrs {
        DomainAttrs {
            url: format!("https://{}", self.hostname),
            id: self.id,
            zone_id: Some(self.zone_id),
            account_id: Some(account.to_owned()),
            worker: self.service,
        }
    }
}

async fn zone_for(api: &Api, account: &str, hostname: &str) -> Result<(String, String)> {
    #[derive(Deserialize)]
    struct Zone {
        id: String,
        name: String,
    }
    let labels: Vec<&str> = hostname.split('.').collect();
    for start in 0..labels.len().saturating_sub(1) {
        let name = labels[start..].join(".");
        let request = api.request(Method::GET, "/zones").query(&[
            ("name", name.as_str()),
            ("status", "active"),
            ("account.id", account),
        ]);
        let zones: Vec<Zone> = api.send(request).await?;
        if let Some(zone) = zones.into_iter().find(|zone| zone.name == name) {
            return Ok((zone.id, zone.name));
        }
    }
    Err(Error::invalid(format!(
        "no active zone in the account holds {hostname}"
    )))
}

fn valid_hostname(hostname: &str) -> Result<()> {
    if hostname.len() > 253
        || !hostname.contains('.')
        || hostname.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
    {
        return Err(Error::invalid(format!(
            "expected an exact lowercase hostname, not {hostname:?}"
        )));
    }
    Ok(())
}

async fn worker_parent(api: &Api, account: &str, worker: &str) -> Result<Parent> {
    let tags = tags_of(api, account, worker).await?;
    Ok(Parent {
        kind: crate::worker::TYPE.to_owned(),
        address: format!("{account}/workers/{worker}"),
        mark: super::owner_mark(&tags),
    })
}

impl Remote for WorkerIdentity {
    const KIND: &'static str = "worker-id";
    const DRIFTS: bool = true;

    async fn drifted(
        api: &Api,
        account: &str,
        request: &Planning<'_, Self>,
        name: &str,
    ) -> Result<Vec<String>> {
        let Some(props) = request.props.filter(|_| request.prior.is_none()) else {
            return Ok(Vec::new());
        };
        let there = Self::find(api, account, name, props, None).await?;
        Ok(vec![match there {
            Some(_) => format!("{} is there already. This only reads its ID.", props.worker),
            None => format!(
                "Makes {} without code first, so that what trusts its ID is there before the code.",
                props.worker
            ),
        }])
    }

    fn name(_: Identity<'_>, props: &Self::Props) -> String {
        props.name.clone()
    }

    fn generated(_: &Self::Props) -> bool {
        false
    }

    fn same(found: &IdentityAttrs, recorded: &IdentityAttrs) -> bool {
        found.id == recorded.id
    }

    async fn held(
        api: &Api,
        account: &str,
        _: Identity<'_>,
        props: &Self::Props,
        _: &IdentityAttrs,
    ) -> Result<(Option<Parent>, Option<String>)> {
        let parent = worker_parent(api, account, &props.name).await?;
        Ok((
            Some(parent),
            Some(format!("the owner of Worker {}", props.name)),
        ))
    }

    fn declares(props: &Self::Props, parent: &Parent) -> bool {
        super::carries(&props.owner, &parent.mark)
    }

    fn found_name(attrs: &IdentityAttrs) -> &str {
        &attrs.name
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        _: &Self::Props,
        _: Option<&IdentityAttrs>,
    ) -> Result<Option<IdentityAttrs>> {
        let path = format!("/accounts/{account}/workers/workers/{name}");
        let found = super::worker_record(api, &path).await?;
        let attrs = |id| IdentityAttrs::new(id, name.to_owned(), Some(account.to_owned()));
        Ok(found.map(|worker| attrs(worker.id)))
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
    ) -> Result<IdentityAttrs> {
        let props = request.props;
        let instance = props
            .owner
            .strip_prefix(super::OWNER_TAG)
            .unwrap_or_default();
        let tags = super::tags(Identity {
            id: &props.worker,
            instance,
            naming_id: None,
            ..request.identity
        })?;
        let service = super::Service {
            account_id: account.to_owned(),
            name: name.to_owned(),
            owner: props.owner.clone(),
        };
        let worker = service.create(api, &tags).await?;
        let account = Some(account.to_owned());
        Ok(IdentityAttrs::new(worker.id, name.to_owned(), account))
    }

    async fn update(
        _: &Api,
        _: &str,
        _: &str,
        _: &Apply<'_, Self>,
        found: IdentityAttrs,
    ) -> Result<IdentityAttrs> {
        Ok(found)
    }

    async fn delete(_: &Api, _: &str, _: &IdentityAttrs) -> Result<()> {
        Ok(())
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let forecast = forecast
            .know(|i| &i.name, &name.to_owned())
            .know(|i| &i.account_id, &Some(account.to_owned()))
            .know(|i| &i.issuer, &crate::identity::issuer(account));
        match request.prior {
            Some(prior) => forecast
                .know(|i| &i.id, &prior.attrs.id)
                .know(|i| &i.subject, &prior.attrs.subject),
            None => forecast,
        }
    }
}

impl Remote for Domain {
    const KIND: &'static str = "domain";

    fn name(_: Identity<'_>, props: &Self::Props) -> String {
        props.hostname.clone()
    }

    fn generated(_: &Self::Props) -> bool {
        false
    }

    fn same(found: &DomainAttrs, recorded: &DomainAttrs) -> bool {
        found.id == recorded.id
    }

    async fn held(
        api: &Api,
        account: &str,
        identity: Identity<'_>,
        props: &Self::Props,
        found: &DomainAttrs,
    ) -> Result<(Option<Parent>, Option<String>)> {
        let worker = &found.worker;
        if *worker == props.worker {
            return Ok((Some(worker_parent(api, account, worker).await?), None));
        }
        let held = Whose::of(api, account, worker, identity).await? == Whose::Spelter;
        Ok((None, held.then(|| format!("the owner of Worker {worker}"))))
    }

    fn declares(props: &Self::Props, parent: &Parent) -> bool {
        super::carries(&props.owner, &parent.mark)
    }

    fn found_name(attrs: &DomainAttrs) -> &str {
        attrs.url.trim_start_matches("https://")
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        _: &Self::Props,
        _: Option<&DomainAttrs>,
    ) -> Result<Option<DomainAttrs>> {
        let request = api
            .request(Method::GET, &format!("/accounts/{account}/workers/domains"))
            .query(&[("hostname", name)]);
        let found: Vec<DomainRecord> = api.send(request).await?;
        Ok(found
            .into_iter()
            .find(|domain| domain.hostname == name)
            .map(|domain| domain.attrs(account)))
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
    ) -> Result<DomainAttrs> {
        let props = request.props;
        valid_hostname(name)?;
        let (zone_id, zone_name) = zone_for(api, account, name).await?;
        // The JSON schema requires `enabled` and `previews_enabled` despite their defaults.
        // Cloudflare provisions the certificate for the hostname.
        // https://developers.cloudflare.com/api/workers/domains/methods/update/
        // https://developers.cloudflare.com/workers/configuration/routing/custom-domains/#certificates
        let path = format!("/accounts/{account}/workers/domains");
        let created: DomainRecord = api
            .send(api.request(Method::PUT, &path).json(&json!({
                "hostname": name,
                "service": props.worker,
                "zone_id": zone_id,
                "zone_name": zone_name,
                "enabled": true,
                "previews_enabled": false,
            })))
            .await?;
        Ok(created.attrs(account))
    }

    async fn update(
        api: &Api,
        account: &str,
        name: &str,
        request: &Apply<'_, Self>,
        found: DomainAttrs,
    ) -> Result<DomainAttrs> {
        let props = request.props;
        if found.worker == props.worker {
            return Ok(found);
        }
        Self::create(api, account, name, request).await
    }

    async fn delete(api: &Api, account: &str, found: &DomainAttrs) -> Result<()> {
        api.delete(&format!("/accounts/{account}/workers/domains/{}", found.id))
            .await
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let forecast = forecast
            .know(|d| &d.url, &format!("https://{name}"))
            .know(|d| &d.account_id, &Some(account.to_owned()));
        match request.props {
            Some(props) => forecast.know(|d| &d.worker, &props.worker),
            None => forecast,
        }
    }
}

pub(crate) async fn find_search_instance(
    cloud: &Cloudflare,
    request: Observe<'_, SearchInstance>,
) -> Result<Option<Found<SearchInstanceAttrs>>> {
    let account = cloud.account_id()?;
    let api = cloud.api().await?;
    let name = &request.props.name;
    #[derive(Deserialize)]
    struct Instance {
        id: String,
    }
    let path = format!("/accounts/{account}/ai-search/namespaces/default/instances");
    let all: Vec<Instance> = pages(api, &path, &[]).await?;
    Ok(all
        .into_iter()
        .find(|instance| &instance.id == name)
        .map(|instance| {
            Found::new(
                SearchInstanceAttrs { name: instance.id },
                Evidence::default(),
            )
        }))
}

pub(crate) async fn find_secret(
    cloud: &Cloudflare,
    request: Observe<'_, Secret>,
) -> Result<Option<Found<SecretAttrs>>> {
    let account = cloud.account_id()?;
    let api = cloud.api().await?;
    let props = request.props;
    super::validate_id(&props.store_id)?;
    #[derive(Deserialize)]
    struct Listed {
        name: String,
    }
    let path = format!(
        "/accounts/{account}/secrets_store/stores/{}/secrets",
        props.store_id
    );
    let all: Vec<Listed> = pages(api, &path, &[("search", props.name.as_str())]).await?;
    Ok(all
        .into_iter()
        .find(|secret| secret.name == props.name)
        .map(|secret| {
            let attrs = SecretAttrs {
                store_id: props.store_id.clone(),
                name: secret.name,
            };
            Found::new(attrs, Evidence::default())
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_differs_only_where_both_sides_have_one() {
        let bucket = |created: Option<&str>| -> crate::r2::BucketAttrs {
            serde_json::from_value(serde_json::json!({"name": "files", "created": created}))
                .unwrap()
        };
        let index = |created: Option<&str>| -> crate::vectorize::IndexAttrs {
            serde_json::from_value(serde_json::json!({"name": "docs", "created": created})).unwrap()
        };
        let made = Some("2026-12-20T10:00:00Z");
        let again = Some("2026-12-21T10:00:00Z");
        let compare = |found, recorded| {
            as_recorded::<crate::r2::Bucket>(&bucket(found), Some(&bucket(recorded)))
        };
        assert_eq!(compare(made, made), AsRecorded::Same);
        assert_eq!(compare(again, made), AsRecorded::Different);
        assert_eq!(compare(None, made), AsRecorded::Unknown);
        assert_eq!(compare(made, None), AsRecorded::Same);
        let compare = |found, recorded| {
            as_recorded::<crate::vectorize::Index>(&index(found), Some(&index(recorded)))
        };
        assert_eq!(compare(again, made), AsRecorded::Different);
        assert_eq!(compare(None, made), AsRecorded::Unknown);
    }
}
