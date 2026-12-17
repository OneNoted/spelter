//! What a Worker is given, managed through Cloudflare's REST API: KV
//! namespaces, queues, R2 buckets, D1 databases and Vectorize indexes,
//! and the AI Search instances and Secrets Store secrets a stack looks up.
//!
//! None of these carries tags, so ownership cannot live on the object.
//! It lives in claims: before the provider creates an object it claims
//! its name for the resource instance, in a small D1 database in the
//! account (`spelter-claims`), and it releases the claim when it deletes
//! the object. D1 is strongly consistent. An object at a claimed name is
//! ours even when the reply to its creation was lost; an object nobody
//! claimed, or someone else claimed, is not, and is never changed or
//! deleted without adoption.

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
use crate::secrets::{Secret, SecretAttrs};
use crate::vectorize::{Index, IndexAttrs, MetadataType};
use crate::worker::{Domain, DomainAttrs};

/// The database that holds the account's claims.
pub(crate) const CLAIMS_DATABASE: &str = "spelter-claims";
pub(crate) const CLAIMS_INIT: &str = "CREATE TABLE IF NOT EXISTS claims (kind TEXT NOT NULL, name TEXT NOT NULL, owner TEXT NOT NULL, PRIMARY KEY (kind, name))";
pub(crate) const CLAIMS_TAKE: &str = "INSERT INTO claims (kind, name, owner) VALUES (?1, ?2, ?3) ON CONFLICT (kind, name) DO NOTHING";
pub(crate) const CLAIMS_ADOPT: &str = "INSERT INTO claims (kind, name, owner) VALUES (?1, ?2, ?3) ON CONFLICT (kind, name) DO UPDATE SET owner = excluded.owner";
pub(crate) const CLAIMS_READ: &str = "SELECT owner FROM claims WHERE kind = ?1 AND name = ?2";
pub(crate) const CLAIMS_RELEASE: &str =
    "DELETE FROM claims WHERE kind = ?1 AND name = ?2 AND owner = ?3";

fn owner(identity: Identity<'_>) -> String {
    format!("spelter-owner-{}", identity.instance)
}

/// A name for a new object, from the stack, stage and ID: lowercase
/// letters, digits and hyphens, as every one of these services accepts.
fn generated(identity: Identity<'_>, max: usize) -> String {
    identity.physical_name_with(&NameOptions::default().lowercase().max_length(max))
}

#[derive(Deserialize)]
struct Statement {
    success: bool,
    #[serde(default)]
    results: Vec<Value>,
}

#[derive(Deserialize)]
struct D1Record {
    uuid: String,
    name: String,
    #[serde(default)]
    read_replication: Option<Value>,
}

impl Cloudflare {
    /// The account's claims database, found or created once.
    async fn claims_endpoint(&self, api: &Api, account: &str) -> Result<&str> {
        self.claims
            .get_or_try_init(|| async {
                let prefix = format!("/accounts/{account}/d1/database");
                let find = || async {
                    let request = api
                        .request(Method::GET, &prefix)
                        .query(&[("name", CLAIMS_DATABASE)]);
                    let found: Vec<D1Record> = api.send(request).await?;
                    Ok::<_, Error>(found.into_iter().find(|db| db.name == CLAIMS_DATABASE))
                };
                let database = match find().await? {
                    Some(database) => database,
                    None => {
                        let created: Result<D1Record> = api
                            .send(
                                api.request(Method::POST, &prefix)
                                    .json(&json!({"name": CLAIMS_DATABASE})),
                            )
                            .await;
                        match created {
                            Ok(created) => created,
                            // Another deployer created it first.
                            Err(_) => find().await?.ok_or_else(|| {
                                Error::msg("could not create the account's claims database")
                            })?,
                        }
                    }
                };
                let endpoint = format!("{prefix}/{}/query", database.uuid);
                run(api, &endpoint, CLAIMS_INIT, &[]).await?;
                Ok(endpoint)
            })
            .await
            .map(String::as_str)
    }

    async fn claim(
        &self,
        api: &Api,
        account: &str,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Value>> {
        let endpoint = self.claims_endpoint(api, account).await?;
        run(api, endpoint, sql, params).await
    }

    /// Who claims `kind` `name`, if anyone does.
    async fn claimant(
        &self,
        api: &Api,
        account: &str,
        kind: &str,
        name: &str,
    ) -> Result<Option<String>> {
        let rows = self.claim(api, account, CLAIMS_READ, &[kind, name]).await?;
        Ok(rows
            .first()
            .and_then(|row| row["owner"].as_str())
            .map(str::to_owned))
    }

    /// Claim `kind` `name` for `owner`, or take it over when adopting.
    async fn take(
        &self,
        api: &Api,
        account: &str,
        kind: &str,
        name: &str,
        owner: &str,
        adopting: bool,
    ) -> Result<()> {
        let sql = if adopting { CLAIMS_ADOPT } else { CLAIMS_TAKE };
        self.claim(api, account, sql, &[kind, name, owner]).await?;
        match self.claimant(api, account, kind, name).await? {
            Some(claimant) if claimant == owner => Ok(()),
            _ => Err(Error::conflict(format!(
                "{name} belongs to another stack. Use --adopt to take it over"
            ))),
        }
    }

    async fn release(
        &self,
        api: &Api,
        account: &str,
        kind: &str,
        name: &str,
        owner: &str,
    ) -> Result<()> {
        self.claim(api, account, CLAIMS_RELEASE, &[kind, name, owner])
            .await
            .map(drop)
    }
}

async fn run(api: &Api, endpoint: &str, sql: &str, params: &[&str]) -> Result<Vec<Value>> {
    let statements: Vec<Statement> = api
        .send(
            api.request(Method::POST, endpoint)
                .json(&json!({"sql": sql, "params": params})),
        )
        .await?;
    match statements.into_iter().next() {
        Some(statement) if statement.success => Ok(statement.results),
        _ => Err(Error::msg("a claim query failed")),
    }
}

/// Every page of a list: `page` and `per_page` until a short page.
async fn pages<T: serde::de::DeserializeOwned>(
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
/// flow, the same for every kind, adds the account and the claims.
pub(crate) trait Remote: Resource {
    /// The kind a claim names.
    const KIND: &'static str;

    /// The name the object has: what a claim is for.
    fn name(identity: Identity<'_>, props: &Self::Props) -> String;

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
        // A claim is for the name the object was given. Found renamed out
        // of band, it is still the object that name was claimed for.
        let ours = Some(owner(request.identity));
        let mut owned = self.claimant(api, &account, R::KIND, &name).await? == ours;
        if !owned && R::found_name(&found) != name {
            owned = self
                .claimant(api, &account, R::KIND, R::found_name(&found))
                .await?
                == ours;
        }
        Ok(Some(if owned {
            Found::Owned(found)
        } else {
            Found::Unowned(found)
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
        let ours = owner(request.identity);
        self.take(api, &account, R::KIND, &name, &ours, request.adopting)
            .await?;
        let attrs = match R::find(api, &account, &name, request.attrs).await? {
            None if request.prior.is_some() => {
                return Err(Error::not_found(format!(
                    "{name} no longer exists. Plan again to create it"
                )));
            }
            None => R::create(api, &account, &name, request.props).await?,
            Some(found) => {
                let previous = R::found_name(&found).to_owned();
                if previous != name
                    && self
                        .claimant(api, &account, R::KIND, &previous)
                        .await?
                        .is_some_and(|claimant| claimant != ours)
                {
                    return Err(Error::conflict(format!(
                        "{previous} belongs to another stack"
                    )));
                }
                let attrs = R::update(api, &account, &name, request.props, found).await?;
                if previous != name {
                    self.release(api, &account, R::KIND, &previous, &ours)
                        .await?;
                }
                attrs
            }
        };
        Ok(attrs)
    }

    pub(crate) async fn remote_delete<R: Remote>(&self, request: Delete<'_, R>) -> Result<()>
    where
        PublicAttrs<R>: Accounted,
    {
        let account = self.account_id()?;
        same_account(request.attrs.and_then(Accounted::account), &account)?;
        let api = self.api().await?;
        let name = R::name(request.identity, request.props);
        let ours = owner(request.identity);
        if let Some(found) = R::find(api, &account, &name, request.attrs).await? {
            let found_name = R::found_name(&found).to_owned();
            let claimed = |claimed: Option<String>| claimed.as_deref() == Some(ours.as_str());
            if !claimed(self.claimant(api, &account, R::KIND, &name).await?)
                && !claimed(self.claimant(api, &account, R::KIND, &found_name).await?)
            {
                return Err(Error::conflict(format!(
                    "refusing to delete {found_name}, which this stack does not own"
                )));
            }
            R::delete(api, &account, &found).await?;
            self.release(api, &account, R::KIND, &found_name, &ours)
                .await?;
        }
        self.release(api, &account, R::KIND, &name, &ours).await
    }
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
        let path = format!("/accounts/{account}/storage/kv/namespaces/{}", found.id);
        let _: Value = api.send(api.request(Method::DELETE, &path)).await?;
        Ok(())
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

    fn found_name(attrs: &QueueAttrs) -> &str {
        &attrs.name
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        _: Option<&QueueAttrs>,
    ) -> Result<Option<QueueAttrs>> {
        let all: Vec<QueueRecord> = pages(api, &format!("/accounts/{account}/queues"), &[]).await?;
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
        let _: Value = api
            .send(api.request(Method::DELETE, &format!("/accounts/{account}/queues/{id}")))
            .await?;
        Ok(())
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

    fn found_name(attrs: &BucketAttrs) -> &str {
        &attrs.name
    }

    async fn find(
        api: &Api,
        account: &str,
        name: &str,
        _: Option<&BucketAttrs>,
    ) -> Result<Option<BucketAttrs>> {
        let request = api
            .request(Method::GET, &format!("/accounts/{account}/r2/buckets"))
            .query(&[("name_contains", name), ("per_page", "1000")]);
        let list: BucketList = api.send(request).await?;
        Ok(list
            .buckets
            .into_iter()
            .find(|b| b.name == name)
            .map(|b| b.attrs(account)))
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
        Ok(updated.attrs(account))
    }

    async fn delete(api: &Api, account: &str, found: &BucketAttrs) -> Result<()> {
        let path = format!("/accounts/{account}/r2/buckets/{}", found.name);
        let _: Value = api.send(api.request(Method::DELETE, &path)).await?;
        Ok(())
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let props = request.props.expect("planned with props");
        forecast
            .know(|b| &b.name, &name.to_owned())
            .know(|b| &b.account_id, &Some(account.to_owned()))
            .know(
                |b| &b.storage_class,
                &Some(props.storage_class.unwrap_or_default()),
            )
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
        Ok(all
            .into_iter()
            .find(|db| db.name == name)
            .map(|db| db.attrs(account)))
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
        let path = format!("/accounts/{account}/d1/database/{}", found.id);
        let _: Value = api.send(api.request(Method::DELETE, &path)).await?;
        Ok(())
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
        if !all.iter().any(|index| index.name == name) {
            return Ok(None);
        }
        Ok(Some(IndexAttrs {
            name: name.to_owned(),
            account_id: Some(account.to_owned()),
            metadata_indexes: metadata_indexes(api, account, name).await?,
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
        let _: Value = api
            .send(api.request(Method::POST, &path).json(&body))
            .await?;
        let found = IndexAttrs {
            name: name.to_owned(),
            account_id: Some(account.to_owned()),
            metadata_indexes: BTreeMap::new(),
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
        for (property, kind) in &found.metadata_indexes {
            if props.metadata_indexes.get(property) != Some(kind) {
                let _: Value = api
                    .send(
                        api.request(Method::POST, &format!("{base}/delete"))
                            .json(&json!({"propertyName": property})),
                    )
                    .await?;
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
            }
        }
        Ok(IndexAttrs {
            metadata_indexes: props.metadata_indexes.clone(),
            ..found
        })
    }

    async fn delete(api: &Api, account: &str, found: &IndexAttrs) -> Result<()> {
        let path = format!("/accounts/{account}/vectorize/v2/indexes/{}", found.name);
        let _: Value = api.send(api.request(Method::DELETE, &path)).await?;
        Ok(())
    }

    fn forecast(
        request: &Planning<'_, Self>,
        name: &str,
        account: &str,
        forecast: Forecast<Self>,
    ) -> Forecast<Self> {
        let props = request.props.expect("planned with props");
        forecast.attrs(&IndexAttrs {
            name: name.to_owned(),
            account_id: Some(account.to_owned()),
            metadata_indexes: props.metadata_indexes.clone(),
        })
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

/// The active zone of the account that holds `hostname`: the hostname
/// itself, or the nearest name above it.
async fn zone_for(api: &Api, account: &str, hostname: &str) -> Result<String> {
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
            return Ok(zone.id);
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
        let zone = zone_for(api, account, name).await?;
        let path = format!("/accounts/{account}/workers/domains");
        let created: DomainRecord = api
            .send(api.request(Method::PUT, &path).json(&json!({
                "hostname": name,
                "service": props.worker,
                "zone_id": zone,
                "environment": "production",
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
        let path = format!("/accounts/{account}/workers/domains/{}", found.id);
        let _: Value = api.send(api.request(Method::DELETE, &path)).await?;
        Ok(())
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
        .map(|instance| Found::Unowned(SearchInstanceAttrs { name: instance.id })))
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
            Found::Unowned(SecretAttrs {
                store_id: props.store_id.clone(),
                name: secret.name,
            })
        }))
}
