use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use spelter::{Apply, Error, Forecast, Identity, Planning, PublicAttrs, Resource, Result};

use super::api::Api;

/// A kind the API reference describes as a collection under the account:
/// list, create, read one, update and delete by an ID Cloudflare assigns.
/// Its props are the request body, so a prop has Cloudflare's name. Its
/// attrs hold `name`, `account_id`, the ID, and every field an update can
/// change, under the same names, so drift shows; never a field every write
/// changes.
pub(crate) trait Plain: Resource<Props: Serialize> {
    const KIND: &'static str;
    const PATH: &'static str;
    const ID: &'static str;
    const LONGEST: usize;
    const HOLDS: Option<&'static str> = None;
    /// Cloudflare changes it in place with a PUT of every field a create
    /// takes, but those that replace it.
    const PUT: bool = false;
    /// Fields Cloudflare makes, which a list leaves out and a read of the
    /// one object carries.
    const ONE_ONLY: &'static [&'static str] = &[];
    /// Cloudflare refuses a second object with the same name, so a
    /// replacement under a name fixed by hand deletes first.
    const UNIQUE: bool = false;
    /// Secret inputs Cloudflare never returns.
    const WRITE_ONLY: &'static [&'static str] = &[];

    /// What Cloudflare gives a field the request leaves out.
    fn absent() -> Map<String, Value> {
        Map::new()
    }

    /// The secret inputs of the request body, under Cloudflare's names.
    fn secret_body(_: &Self::Secrets) -> Map<String, Value> {
        Map::new()
    }

    fn local(_: &mut Value) {}
}

#[cfg(any(test, feature = "testing"))]
pub(crate) struct Spec {
    pub path: &'static str,
    pub id: &'static str,
    pub put: bool,
    pub one_only: &'static [&'static str],
    pub unique: bool,
    pub write_only: &'static [&'static str],
}

#[cfg(any(test, feature = "testing"))]
const fn spec<R: Plain>() -> Spec {
    Spec {
        path: R::PATH,
        id: R::ID,
        put: R::PUT,
        one_only: R::ONE_ONLY,
        unique: R::UNIQUE,
        write_only: R::WRITE_ONLY,
    }
}

#[cfg(any(test, feature = "testing"))]
pub(crate) const KINDS: &[Spec] = &[
    spec::<crate::secrets_store::Store>(),
    spec::<crate::turnstile::Widget>(),
    spec::<crate::mtls::Certificate>(),
];

fn json(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or_default()
}

fn path<R: Plain>(account: &str) -> String {
    format!("/accounts/{account}/{}", R::PATH)
}

fn named<R: Plain>(props: &R::Props) -> Option<String> {
    json(props)["name"].as_str().map(str::to_owned)
}

pub(crate) fn name<R: Plain>(identity: Identity<'_>, props: &R::Props) -> String {
    named::<R>(props).unwrap_or_else(|| super::resources::generated(identity, R::LONGEST))
}

pub(crate) fn generated<R: Plain>(props: &R::Props) -> bool {
    named::<R>(props).is_none()
}

pub(crate) fn same<R: Plain>(found: &PublicAttrs<R>, recorded: &PublicAttrs<R>) -> bool {
    let id = json(recorded)[R::ID].clone();
    !id.is_null() && json(found)[R::ID] == id
}

pub(crate) fn id<R: Plain>(found: &PublicAttrs<R>) -> String {
    json(found)[R::ID].as_str().unwrap_or_default().to_owned()
}

/// A kind renamed in place keeps its address, so the engine sees an update.
pub(crate) fn address<R: Plain>(identity: Identity<'_>, props: &R::Props) -> String {
    if R::immutable_props().contains(&"name") {
        name::<R>(identity, props)
    } else {
        identity.instance.to_owned()
    }
}

fn read<T: DeserializeOwned>(mut record: Value, account: &str) -> Result<T> {
    if let Some(fields) = record.as_object_mut() {
        fields.insert("account_id".into(), json!(account));
    }
    serde_json::from_value(record)
        .map_err(|error| Error::msg(format!("unexpected Cloudflare record: {error}")))
}

async fn records<R: Plain>(api: &Api, account: &str) -> Result<Vec<Value>> {
    const PER_PAGE: usize = 100;
    let path = path::<R>(account);
    let mut all: Vec<Value> = Vec::new();
    for page in 1usize.. {
        let request = api
            .request(Method::GET, &path)
            .query(&[("page", page), ("per_page", PER_PAGE)]);
        let (items, info): (Vec<Value>, Value) = api.send_listing(request).await?;
        let full = items.len() >= PER_PAGE;
        if items
            .first()
            .is_some_and(|first| all.iter().any(|seen| seen[R::ID] == first[R::ID]))
        {
            break;
        }
        all.extend(items);
        let last = info["total_pages"].as_u64();
        if !full || last.is_some_and(|last| page as u64 >= last) {
            break;
        }
    }
    Ok(all)
}

pub(crate) async fn find<R: Plain>(
    api: &Api,
    account: &str,
    name: &str,
    hint: Option<&PublicAttrs<R>>,
) -> Result<Option<PublicAttrs<R>>> {
    let recorded = hint.map(|hint| json(hint)[R::ID].clone());
    let all = records::<R>(api, account).await?;
    if let Some(found) = all.iter().find(|r| Some(&r[R::ID]) == recorded.as_ref()) {
        return Ok(Some(read(found.clone(), account)?));
    }
    let named: Vec<&Value> = all.iter().filter(|r| r["name"] == name).collect();
    match named.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(read((*one).clone(), account)?)),
        several => Err(Error::conflict(format!(
            "{} objects named {name} are on Cloudflare as {}, and none is the one this stack recorded, so Spelter cannot tell which is its own. Delete the others or choose another name",
            several.len(),
            R::TYPE
        ))),
    }
}

fn desired<R: Plain>(name: &str, props: &R::Props) -> Map<String, Value> {
    let mut body = R::absent();
    if let Value::Object(fields) = json(props) {
        body.extend(fields.into_iter().filter(|(_, value)| !value.is_null()));
    }
    body.insert("name".into(), json!(name));
    body
}

async fn complete<R: Plain>(api: &Api, account: &str, record: Value) -> Result<Value> {
    if R::ONE_ONLY.iter().all(|field| record.get(*field).is_some()) {
        return Ok(record);
    }
    let id = record[R::ID].as_str().unwrap_or_default();
    api.get(&format!("{}/{id}", path::<R>(account))).await
}

pub(crate) async fn create<R: Plain>(
    api: &Api,
    account: &str,
    name: &str,
    request: &Apply<'_, R>,
) -> Result<R::Attrs> {
    let mut body = desired::<R>(name, request.props);
    body.extend(R::secret_body(request.secrets));
    let path = path::<R>(account);
    let record: Value = api
        .send(api.request(Method::POST, &path).json(&body))
        .await?;
    read(complete::<R>(api, account, record).await?, account)
}

pub(crate) async fn update<R: Plain>(
    api: &Api,
    account: &str,
    name: &str,
    request: &Apply<'_, R>,
    found: PublicAttrs<R>,
) -> Result<R::Attrs> {
    let current = json(&found);
    let mut wanted = desired::<R>(name, request.props);
    let differs: Vec<String> = (wanted.iter())
        .filter(|(field, value)| current.get(*field).is_some_and(|now| now != *value))
        .map(|(field, _)| field.clone())
        .collect();
    let secrets: Map<String, Value> = R::secret_body(request.secrets)
        .into_iter()
        .filter(|(field, _)| request.prior.is_some() && request.changes.prop(field))
        .collect();
    let differs: Vec<String> = differs.into_iter().chain(secrets.keys().cloned()).collect();
    if differs.is_empty() {
        return read(complete::<R>(api, account, current).await?, account);
    }
    if !R::PUT {
        return Err(Error::conflict(format!(
            "{} {name} cannot be changed in place, and its {} changed. Change something that replaces it as well",
            R::TYPE,
            differs.join(", ")
        )));
    }
    wanted.retain(|field, _| !R::immutable_props().contains(&field.as_str()));
    wanted.extend(secrets);
    let one = format!(
        "{}/{}",
        path::<R>(account),
        current[R::ID].as_str().unwrap_or_default()
    );
    let record: Value = api
        .send(api.request(Method::PUT, &one).json(&wanted))
        .await?;
    read(complete::<R>(api, account, record).await?, account)
}

pub(crate) async fn delete<R: Plain>(api: &Api, account: &str, id: &str) -> Result<()> {
    match api.delete(&format!("{}/{id}", path::<R>(account))).await {
        Ok(()) => Ok(()),
        Err(refused)
            if records::<R>(api, account)
                .await?
                .iter()
                .any(|r| r[R::ID] == id) =>
        {
            Err(refused)
        }
        Err(_) => Ok(()),
    }
}

pub(crate) fn forecast<R: Plain>(
    request: &Planning<'_, R>,
    name: &str,
    account: &str,
    forecast: Forecast<R>,
) -> Forecast<R> {
    let (Some(prior), Some(props)) = (request.prior, request.props) else {
        return forecast;
    };
    let changes = request.changes;
    if (R::immutable_props().iter()).any(|prop| changes.prop(prop) || changes.unknown(prop)) {
        if R::UNIQUE
            && named::<R>(props).is_some_and(|fixed| fixed == name)
            && !changes.prop("name")
        {
            return Forecast::replace_delete_first();
        }
        return forecast;
    }
    let mut attrs = json(prior.attrs);
    for (field, value) in desired::<R>(name, props) {
        if let Some(known) = attrs.get_mut(&field) {
            *known = value;
        }
    }
    match read(attrs, account) {
        Ok(attrs) => forecast.attrs(&attrs),
        Err(_) => forecast,
    }
}

pub(crate) fn local<R: Plain>(identity: Identity<'_>, props: &R::Props) -> Result<R::Attrs> {
    let name = named::<R>(props).unwrap_or_else(|| crate::local::name(identity));
    let mut record = Value::Object(desired::<R>(&name, props));
    record[R::ID] = json!(crate::local::id(&name));
    R::local(&mut record);
    Ok(serde_json::from_value(record)?)
}
