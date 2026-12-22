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
    /// Secret inputs Cloudflare never returns.
    const WRITE_ONLY: &'static [&'static str] = &[];
    /// What Cloudflare keeps under one object and will not delete with it,
    /// by the path below the object and a noun for one of them.
    const INSIDE: Option<(&'static str, &'static str)> = None;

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

/// A replacement under a name fixed by hand has the address of what it
/// replaces, so the engine deletes that first instead of taking it for
/// someone else's.
pub(crate) fn address<R: Plain>(identity: Identity<'_>, props: &R::Props) -> String {
    name::<R>(identity, props)
}

fn deletes_first<R: Plain>(request: &Planning<'_, R>) -> bool {
    let (Some(prior), changes) = (request.prior, request.changes) else {
        return false;
    };
    R::immutable_props().iter().any(|prop| changes.prop(prop))
        && named::<R>(prior.props).is_some()
        && !changes.prop("name")
        && !changes.unknown("name")
}

pub(crate) fn unsettled<R: Plain>(request: &Planning<'_, R>, forecast: Forecast<R>) -> Forecast<R> {
    if deletes_first(request) {
        return Forecast::replace_delete_first();
    }
    forecast
}

fn read<T: DeserializeOwned>(mut record: Value, account: &str) -> Result<T> {
    if let Some(fields) = record.as_object_mut() {
        fields.insert("account_id".into(), json!(account));
    }
    serde_json::from_value(record)
        .map_err(|error| Error::msg(format!("unexpected Cloudflare record: {error}")))
}

fn alike(found: &Value, declared: &Value) -> bool {
    match (found.as_str(), declared.as_str()) {
        (Some(found), Some(declared)) => {
            found.replace("\r\n", "\n").trim() == declared.replace("\r\n", "\n").trim()
        }
        _ => found == declared,
    }
}

fn shown(value: &Value) -> String {
    let text = value.to_string();
    match text.char_indices().nth(80) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

fn one<R: Plain>(account: &str, id: &str) -> String {
    format!("{}/{id}", path::<R>(account))
}

/// Every object, page by page until Cloudflare says there are no more. Only
/// for finding a name with no record: whether one object is there is a read
/// of that object.
async fn records<R: Plain>(api: &Api, account: &str) -> Result<Vec<Value>> {
    listed(api, &path::<R>(account), R::ID).await
}

async fn listed(api: &Api, path: &str, id: &str) -> Result<Vec<Value>> {
    const PER_PAGE: usize = 100;
    let mut all: Vec<Value> = Vec::new();
    for page in 1usize.. {
        let request = api
            .request(Method::GET, path)
            .query(&[("page", page), ("per_page", PER_PAGE)]);
        let (items, info): (Vec<Value>, Value) = api.send_listing(request).await?;
        if items.is_empty() {
            break;
        }
        if items
            .iter()
            .any(|item| all.iter().any(|seen| seen[id] == item[id]))
        {
            return Err(Error::msg(format!(
                "Cloudflare answered page {page} with objects it had already listed at {path}, so the list cannot be trusted. Try again"
            )));
        }
        all.extend(items);
        if info["total_pages"]
            .as_u64()
            .is_some_and(|last| page as u64 >= last)
        {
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
    if let Some(id) = recorded.as_ref().and_then(Value::as_str)
        && let Some(found) = api.found(&one::<R>(account, id)).await?
    {
        return Ok(Some(read(found, account)?));
    }
    let all = records::<R>(api, account).await?;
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
    api.get(&one::<R>(
        account,
        record[R::ID].as_str().unwrap_or_default(),
    ))
    .await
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
        .filter(|(field, value)| current.get(*field).is_some_and(|now| !alike(now, value)))
        .map(|(field, _)| field.clone())
        .collect();
    if let Some(field) = differs
        .iter()
        .find(|f| R::immutable_props().contains(&f.as_str()))
    {
        return Err(Error::conflict(format!(
            "{} {name} has {field} {} on Cloudflare, and the program declares {}. Cloudflare cannot change it in place: declare what is there, or remove the object and deploy again",
            R::TYPE,
            shown(&current[field]),
            shown(&wanted[field])
        )));
    }
    let mut sent = R::secret_body(request.secrets);
    let unread: Vec<&str> = (R::WRITE_ONLY.iter().copied())
        .filter(|field| request.prior.is_some() && request.changes.prop(field))
        .collect();
    sent.retain(|field, _| unread.contains(&field.as_str()));
    let removed = unread.iter().any(|field| !sent.contains_key(*field));
    let differs: Vec<String> = (differs.into_iter())
        .chain(unread.iter().map(|f| f.to_string()))
        .collect();
    if differs.is_empty() {
        return read(complete::<R>(api, account, current).await?, account);
    }
    if !R::PUT || removed {
        return Err(Error::conflict(format!(
            "{} {name} cannot be changed in place, and its {} changed. Change something that replaces it as well",
            R::TYPE,
            differs.join(", ")
        )));
    }
    wanted.retain(|field, _| !R::immutable_props().contains(&field.as_str()));
    wanted.extend(sent);
    let one = one::<R>(account, current[R::ID].as_str().unwrap_or_default());
    let record: Value = api
        .send(api.request(Method::PUT, &one).json(&wanted))
        .await?;
    read(complete::<R>(api, account, record).await?, account)
}

pub(crate) async fn delete<R: Plain>(api: &Api, account: &str, id: &str) -> Result<()> {
    let one = one::<R>(account, id);
    match api.delete(&one).await {
        Ok(()) => {}
        Err(refused) if api.found(&one).await?.is_some() => return Err(refused),
        Err(_) => return Ok(()),
    }
    const READS: u32 = 20;
    let pause = std::time::Duration::from_millis(if cfg!(test) { 1 } else { 500 });
    for _ in 0..READS {
        if api.found(&one).await?.is_none() {
            return Ok(());
        }
        tokio::time::sleep(pause).await;
    }
    Err(Error::not_ready(format!(
        "{} {id} is still there after Cloudflare accepted its delete. Deploy again in a moment",
        R::TYPE
    )))
}

/// What a deletion would leave behind and so waits for.
pub(crate) async fn contents<R: Plain>(
    api: &Api,
    account: &str,
    found: &PublicAttrs<R>,
) -> Result<spelter::Contents> {
    let mut contents = spelter::Contents::default();
    let Some((below, noun)) = R::INSIDE else {
        return Ok(contents);
    };
    let id = id::<R>(found);
    for item in listed(api, &format!("{}/{below}", one::<R>(account, &id)), "id").await? {
        let name = item["name"].as_str().unwrap_or_default();
        contents.waits.push(spelter::Inside {
            kind: Some(noun.to_owned()),
            ..spelter::Inside::at(format!("{account}/{}/{id}/{below}/{name}", R::KIND))
        });
    }
    Ok(contents)
}

pub(crate) fn forecast<R: Plain>(
    request: &Planning<'_, R>,
    name: &str,
    account: &str,
    forecast: Forecast<R>,
) -> Forecast<R> {
    if deletes_first(request) {
        return Forecast::replace_delete_first();
    }
    let (Some(prior), Some(props)) = (request.prior, request.props) else {
        return forecast;
    };
    let changes = request.changes;
    if (R::immutable_props().iter()).any(|prop| changes.prop(prop) || changes.unknown(prop)) {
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

/// What an update sets that Cloudflare holds differently while the program
/// did not change it: drift the deploy repairs.
pub(crate) async fn drifted<R: Plain>(
    api: &Api,
    account: &str,
    request: &Planning<'_, R>,
    name: &str,
) -> Result<Vec<String>> {
    let (Some(prior), Some(props)) = (request.prior, request.props) else {
        return Ok(Vec::new());
    };
    let changes = request.changes;
    if (R::immutable_props().iter()).any(|prop| changes.prop(prop)) {
        return Ok(Vec::new());
    }
    let Some(found) = api.found(&one::<R>(account, &id::<R>(prior.attrs))).await? else {
        return Ok(Vec::new());
    };
    let notes = desired::<R>(name, props)
        .into_iter()
        .filter_map(|(field, value)| {
            let held = found
                .get(&field)
                .filter(|held| !alike(held, &value) && !changes.prop(&field))?;
            Some(format!(
                "{field} is {} on Cloudflare; this deploy sets it to {}",
                shown(held),
                shown(&value)
            ))
        });
    Ok(notes.collect())
}

pub(crate) fn local<R: Plain>(identity: Identity<'_>, props: &R::Props) -> Result<R::Attrs> {
    let name = named::<R>(props).unwrap_or_else(|| crate::local::name(identity));
    let mut record = Value::Object(desired::<R>(&name, props));
    record[R::ID] = json!(crate::local::id(&name));
    R::local(&mut record);
    Ok(serde_json::from_value(record)?)
}
