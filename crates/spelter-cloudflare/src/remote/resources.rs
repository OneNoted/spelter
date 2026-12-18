//! What a Worker is given, managed through Cloudflare's REST API: KV
//! namespaces, queues, R2 buckets, D1 databases and Vectorize indexes,
//! and the AI Search instances and Secrets Store secrets a stack looks up.
//!
//! None of these carries tags, so ownership follows from state and from the
//! name. An object state recorded is known by its ID, or, for R2 and
//! Vectorize, which have none, by its name and the time Cloudflare created
//! it: one of the same name made by someone else after this stack's was
//! deleted is not this stack's, even under a name Spelter generated.
//! When state has no record, as after a create whose reply was lost, a
//! name Spelter generated decides: it ends in the suffix of the instance
//! the engine chose when it planned the create, and the engine records
//! that instance before it asks for the object, so an object found under
//! exactly that name is this resource's own. Anything else, such as an
//! object found under a name the program fixed by hand, is not this
//! stack's until a deploy adopts it. A domain is this stack's when it
//! routes to a script that carries its Worker's owner tag.

use std::collections::BTreeMap;
use std::future::Future;

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{
    Apply, Delete, Error, Forecast, Found, Identity, NameOptions, Observe, Planning, PublicAttrs,
    Resource, Result,
};

use super::Cloudflare;
use super::api::Api;
use crate::ai::{SearchInstance, SearchInstanceAttrs};
use crate::d1::{Database, DatabaseAttrs};
use crate::kv::{Namespace, NamespaceAttrs};
use crate::queues::{Queue, QueueAttrs};
use crate::r2::{Bucket, BucketAttrs, StorageClass};
use crate::secrets_store::{Secret, SecretAttrs};
use crate::vectorize::{Index, IndexAttrs, MetadataType};
use crate::worker::{Domain, DomainAttrs};

/// A name for a new object, from the stack, stage and ID: lowercase
/// letters, digits and hyphens, as every one of these services accepts.
fn generated(identity: Identity<'_>, max: usize) -> String {
    identity.physical_name_with(&NameOptions::default().lowercase().max_length(max))
}

#[derive(Deserialize)]
struct D1Record {
    uuid: String,
    name: String,
    #[serde(default)]
    read_replication: Option<Value>,
}

/// Every page of a list: `page` and `per_page` until a short page.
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

/// The lifecycle of one kind through the REST API. The provider's own
/// flow, the same for every kind, adds the account and ownership.
pub(crate) trait Remote: Resource {
    /// The kind, in a physical key.
    const KIND: &'static str;

    /// The name the object has.
    fn name(identity: Identity<'_>, props: &Self::Props) -> String;

    /// True when Spelter generated the name, rather than the program
    /// fixing it by hand.
    fn generated(props: &Self::Props) -> bool;

    /// True when `found` is the object state recorded as `recorded`.
    fn same(found: &PublicAttrs<Self>, recorded: &PublicAttrs<Self>) -> bool;

    /// Whether `recorded` tells this object from another of the same
    /// name: by an ID, or a name and the time it was created. State
    /// written before the time was recorded does not.
    fn identifies(_recorded: &PublicAttrs<Self>) -> bool {
        true
    }

    /// What tells the object apart, in words: `ID …` or `created …`.
    fn identity(attrs: &PublicAttrs<Self>) -> String;

    /// Whether the object says itself that it is this stack's, beside its
    /// name and state. Only a domain can: by the script it routes to.
    fn vouches(
        _: &Api,
        _: &str,
        _: &Self::Props,
        _: &PublicAttrs<Self>,
    ) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }

    /// The address a rollback compares: the name, unless the object keeps
    /// its identity when renamed.
    fn address(identity: Identity<'_>, props: &Self::Props) -> String {
        Self::name(identity, props)
    }

    /// The name of an object as found.
    fn found_name(attrs: &PublicAttrs<Self>) -> &str;

    /// Find the object, by what last identified it if that is known.
    fn find(
        api: &Api,
        account: &str,
        name: &str,
        hint: Option<&PublicAttrs<Self>>,
    ) -> impl Future<Output = Result<Option<PublicAttrs<Self>>>> + Send;

    fn create(
        api: &Api,
        account: &str,
        name: &str,
        props: &Self::Props,
    ) -> impl Future<Output = Result<PublicAttrs<Self>>> + Send;

    /// Bring an existing object to the props.
    fn update(
        api: &Api,
        account: &str,
        name: &str,
        props: &Self::Props,
        found: PublicAttrs<Self>,
    ) -> impl Future<Output = Result<PublicAttrs<Self>>> + Send;

    fn delete(
        api: &Api,
        account: &str,
        found: &PublicAttrs<Self>,
    ) -> impl Future<Output = Result<()>> + Send;

    /// What a plan can say before anything is created.
    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self>;
}

/// The account a resource was deployed in must be the one the provider
/// manages now: a changed account would leave the object behind.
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
    DomainAttrs
);

impl Cloudflare {
    pub(crate) async fn remote_plan<R: Remote>(
        &self,
        request: Planning<'_, R>,
    ) -> Result<Forecast<R>> {
        let forecast = request.forecast();
        let Some(props) = request.props else {
            return Ok(forecast);
        };
        let account = self.account_id()?;
        let name = R::name(request.identity, props);
        Ok(R::forecast(&request, &name, &account, forecast))
    }

    /// Whether `found` is this resource's: the object state recorded,
    /// when state can tell it from another of the same name; else one
    /// under the name Spelter generated for this instance, or the object
    /// recorded by name. One that vouches for itself is too.
    async fn owns<R: Remote>(
        api: &Api,
        account: &str,
        identity: Identity<'_>,
        props: &R::Props,
        found: &PublicAttrs<R>,
        recorded: Option<&PublicAttrs<R>>,
    ) -> Result<bool> {
        if let Some(recorded) = recorded.filter(|recorded| R::identifies(recorded)) {
            if R::same(found, recorded) {
                return Ok(true);
            }
            return R::vouches(api, account, props, found).await;
        }
        if R::generated(props) && R::found_name(found) == R::name(identity, props) {
            return Ok(true);
        }
        if recorded.is_some_and(|recorded| R::same(found, recorded)) {
            return Ok(true);
        }
        R::vouches(api, account, props, found).await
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
        let Some(found) = R::find(api, &account, &name, request.attrs).await? else {
            return Ok(None);
        };
        let owned = Self::owns::<R>(
            api,
            &account,
            request.identity,
            request.props,
            &found,
            request.attrs,
        )
        .await?;
        Ok(Some(if owned {
            Found::ours(found)
        } else {
            Found::foreign(found)
        }))
    }

    pub(crate) async fn remote_apply<R: Remote>(
        &self,
        request: Apply<'_, R>,
    ) -> Result<PublicAttrs<R>>
    where
        PublicAttrs<R>: Accounted,
    {
        let account = self.account_id()?;
        same_account(request.attrs.and_then(Accounted::account), &account)?;
        let api = self.api().await?;
        let name = R::name(request.identity, request.props);
        match R::find(api, &account, &name, request.attrs).await? {
            None if request.prior.is_some() => Err(Error::not_found(format!(
                "{name} no longer exists. Plan again to create it"
            ))),
            None => R::create(api, &account, &name, request.props).await,
            Some(found) => {
                let owned = Self::owns::<R>(
                    api,
                    &account,
                    request.identity,
                    request.props,
                    &found,
                    request.attrs,
                )
                .await?;
                if !owned && !request.adopting {
                    return Err(replaced::<R>(&found, request.attrs)
                        .unwrap_or_else(|| not_ours::<R>(R::found_name(&found))));
                }
                R::update(api, &account, &name, request.props, found).await
            }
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
        let Some(found) = R::find(api, &account, &name, request.attrs).await? else {
            return Ok(());
        };
        if !Self::owns::<R>(
            api,
            &account,
            request.identity,
            request.props,
            &found,
            request.attrs,
        )
        .await?
        {
            return Err(replaced::<R>(&found, request.attrs).unwrap_or_else(|| {
                Error::conflict(format!(
                    "refusing to delete {}: nothing shows that this stack created it. Deploy with --adopt to take it over first, or delete it by hand",
                    R::found_name(&found)
                ))
            }));
        }
        R::delete(api, &account, &found).await
    }
}

/// The error for an object found under the name of one state recorded,
/// that is not that one: someone deleted this stack's and made another.
fn replaced<R: Remote>(found: &PublicAttrs<R>, recorded: Option<&PublicAttrs<R>>) -> Option<Error> {
    let recorded = recorded.filter(|recorded| R::identifies(recorded))?;
    let name = R::found_name(found);
    (name == R::found_name(recorded)).then(|| {
        Error::conflict(format!(
            "{} {name} is not the one this stack created: Cloudflare reports {}, and this stack recorded {}. This stack's was deleted and another made under its name, so Spelter changes and deletes nothing of it. Delete it by hand if it should go; to keep it and stop managing it, declare the resource as kept on removal and deploy, then remove it, or take it over with --adopt",
            R::TYPE,
            R::identity(found),
            R::identity(recorded)
        ))
    })
}

/// The error for an object that exists under a name the program fixed by
/// hand, and that nothing shows this stack created.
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

impl Remote for Namespace {
    const KIND: &'static str = "kv";

    fn name(identity: Identity<'_>, props: &Self::Props) -> String {
        props
            .title
            .clone()
            .unwrap_or_else(|| generated(identity, 512))
    }

    fn generated(props: &Self::Props) -> bool {
        props.title.is_none()
    }

    fn same(found: &NamespaceAttrs, recorded: &NamespaceAttrs) -> bool {
        found.id == recorded.id
    }

    fn identity(attrs: &NamespaceAttrs) -> String {
        format!("ID {}", attrs.id)
    }

    fn found_name(attrs: &NamespaceAttrs) -> &str {
        &attrs.title
    }

    /// A namespace keeps its ID when its title changes.
    fn address(identity: Identity<'_>, _: &Self::Props) -> String {
        identity.instance.to_owned()
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        hint: Option<&NamespaceAttrs>,
    ) -> Result<Option<NamespaceAttrs>> {
        let path = format!("/accounts/{account}/storage/kv/namespaces");
        let mut all: Vec<KvRecord> = pages(api, &path, &[]).await?;
        // A namespace is known by its ID once created; its title can change.
        // The ID recorded can be that of an earlier, deleted namespace.
        let by_id = hint.and_then(|hint| all.iter().position(|ns| ns.id == hint.id));
        let found = by_id.or_else(|| all.iter().position(|ns| ns.title == name));
        Ok(found.map(|index| all.swap_remove(index).attrs(account)))
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        props: &Self::Props,
    ) -> Result<NamespaceAttrs> {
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
        _: &Self::Props,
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

    fn name(identity: Identity<'_>, props: &Self::Props) -> String {
        props
            .name
            .clone()
            .unwrap_or_else(|| generated(identity, 63))
    }

    fn generated(props: &Self::Props) -> bool {
        props.name.is_none()
    }

    fn same(found: &QueueAttrs, recorded: &QueueAttrs) -> bool {
        found.id.is_some() && found.id == recorded.id
    }

    fn identifies(recorded: &QueueAttrs) -> bool {
        recorded.id.is_some()
    }

    fn identity(attrs: &QueueAttrs) -> String {
        format!("ID {}", attrs.id.as_deref().unwrap_or("unknown"))
    }

    fn found_name(attrs: &QueueAttrs) -> &str {
        &attrs.name
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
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
        props: &Self::Props,
    ) -> Result<QueueAttrs> {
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
        props: &Self::Props,
        found: QueueAttrs,
    ) -> Result<QueueAttrs> {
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

    fn name(identity: Identity<'_>, props: &Self::Props) -> String {
        props
            .name
            .clone()
            .unwrap_or_else(|| generated(identity, 63))
    }

    fn generated(props: &Self::Props) -> bool {
        props.name.is_none()
    }

    /// A bucket has no ID beside its name; the time it was created tells
    /// it from another of the same name.
    fn same(found: &BucketAttrs, recorded: &BucketAttrs) -> bool {
        found.name == recorded.name
            && (recorded.created.is_none() || found.created == recorded.created)
    }

    fn identifies(recorded: &BucketAttrs) -> bool {
        recorded.created.is_some()
    }

    fn identity(attrs: &BucketAttrs) -> String {
        format!(
            "created {}",
            attrs.created.as_deref().unwrap_or("at an unknown time")
        )
    }

    fn found_name(attrs: &BucketAttrs) -> &str {
        &attrs.name
    }

    /// The list of buckets comes in pages a cursor continues; every page
    /// is read until the bucket is found or there are no more.
    async fn find(
        api: &Api,
        account: &str,
        name: &str,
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
        props: &Self::Props,
    ) -> Result<BucketAttrs> {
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
        props: &Self::Props,
        found: BucketAttrs,
    ) -> Result<BucketAttrs> {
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

    /// Cloudflare refuses to delete a bucket that holds objects. The error
    /// says so; Spelter never empties a bucket.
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

    fn name(identity: Identity<'_>, props: &Self::Props) -> String {
        props
            .name
            .clone()
            .unwrap_or_else(|| generated(identity, 64))
    }

    fn generated(props: &Self::Props) -> bool {
        props.name.is_none()
    }

    fn same(found: &DatabaseAttrs, recorded: &DatabaseAttrs) -> bool {
        found.id == recorded.id
    }

    fn identity(attrs: &DatabaseAttrs) -> String {
        format!("ID {}", attrs.id)
    }

    fn found_name(attrs: &DatabaseAttrs) -> &str {
        &attrs.name
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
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
        // A list leaves out read replication; only the database itself
        // says it.
        let database: D1Record = api
            .get(&format!("/accounts/{account}/d1/database/{}", listed.uuid))
            .await?;
        Ok(Some(database.attrs(account)))
    }

    async fn create(
        api: &Api,
        account: &str,
        name: &str,
        props: &Self::Props,
    ) -> Result<DatabaseAttrs> {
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
        Ok(created.attrs(account))
    }

    async fn update(
        api: &Api,
        account: &str,
        _: &str,
        props: &Self::Props,
        found: DatabaseAttrs,
    ) -> Result<DatabaseAttrs> {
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

    fn name(identity: Identity<'_>, props: &Self::Props) -> String {
        props
            .name
            .clone()
            .unwrap_or_else(|| generated(identity, 64))
    }

    fn generated(props: &Self::Props) -> bool {
        props.name.is_none()
    }

    /// An index has no ID beside its name; the time it was created tells
    /// it from another of the same name.
    fn same(found: &IndexAttrs, recorded: &IndexAttrs) -> bool {
        found.name == recorded.name
            && (recorded.created.is_none() || found.created == recorded.created)
    }

    fn identifies(recorded: &IndexAttrs) -> bool {
        recorded.created.is_some()
    }

    fn identity(attrs: &IndexAttrs) -> String {
        format!(
            "created {}",
            attrs.created.as_deref().unwrap_or("at an unknown time")
        )
    }

    fn found_name(attrs: &IndexAttrs) -> &str {
        &attrs.name
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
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
        props: &Self::Props,
    ) -> Result<IndexAttrs> {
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
        Self::update(api, account, name, props, found).await
    }

    async fn update(
        api: &Api,
        account: &str,
        name: &str,
        props: &Self::Props,
        found: IndexAttrs,
    ) -> Result<IndexAttrs> {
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
        // Vectorize applies these changes later: each answers with the ID
        // of a mutation. Report the index once it lists what was asked for.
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

/// The active zone of the account that holds `hostname`, the hostname
/// itself or the nearest name above it: its ID and name.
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

    fn identity(attrs: &DomainAttrs) -> String {
        format!("ID {}", attrs.id)
    }

    /// A domain is this stack's when it routes to a script that carries
    /// the owner tag of the Worker it goes with.
    async fn vouches(
        api: &Api,
        account: &str,
        props: &Self::Props,
        found: &DomainAttrs,
    ) -> Result<bool> {
        let path = format!("/accounts/{account}/workers/workers/{}", found.worker);
        let worker: Value = match api.get(&path).await {
            Ok(worker) => worker,
            Err(error) if error.kind() == spelter::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        Ok(worker["tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|tag| tag == &props.owner)))
    }

    fn found_name(attrs: &DomainAttrs) -> &str {
        attrs.url.trim_start_matches("https://")
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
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
        props: &Self::Props,
    ) -> Result<DomainAttrs> {
        valid_hostname(name)?;
        let (zone_id, zone_name) = zone_for(api, account, name).await?;
        // The reference lists `enabled` and `previews_enabled` as required,
        // with defaults; they are sent as they should be, routing the
        // hostname and no previews. Cloudflare issues the certificate after
        // it answers, and a deploy does not wait for it.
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
        props: &Self::Props,
        found: DomainAttrs,
    ) -> Result<DomainAttrs> {
        if found.worker == props.worker {
            return Ok(found);
        }
        Self::create(api, account, name, props).await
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

/// An existing AI Search instance, in the account's default namespace.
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
        .map(|instance| Found::foreign(SearchInstanceAttrs { name: instance.id })))
}

/// An existing Secrets Store secret, by name. Its value is never read.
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
            Found::foreign(SecretAttrs {
                store_id: props.store_id.clone(),
                name: secret.name,
            })
        }))
}
