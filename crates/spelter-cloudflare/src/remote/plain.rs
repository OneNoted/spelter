use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use spelter::{Apply, Error, Forecast, Identity, Planning, PublicAttrs, Resource, Result};

use super::api::Api;

#[derive(PartialEq, Eq)]
pub(crate) enum Update {
    Never,
    Put,
    PutSome,
    Patch,
}

/// A collection whose objects name another by its ID, at one of these pointers.
pub(crate) struct User {
    pub(crate) path: &'static str,
    pub(crate) id: &'static str,
    pub(crate) kind: &'static str,
    pub(crate) noun: &'static str,
    pub(crate) at: &'static [&'static str],
}

/// How a list is given.
#[derive(Clone, Copy)]
pub(crate) enum Paging {
    Numbered,
    Cursor,
    Whole,
}

pub(crate) trait Plain: Resource<Props: Serialize> {
    const KIND: &'static str;
    const PATH: &'static str;
    const ID: &'static str;
    const LONGEST: usize;
    const HOLDS: Option<&'static str> = None;
    const UPDATE: Update = Update::Never;
    const MANY: bool = false;
    const READY: Option<(&'static str, &'static str)> = None;
    const ONE_ONLY: &'static [&'static str] = &[];
    const WRITE_ONLY: &'static [&'static str] = &[];
    const INSIDE: Option<(&'static str, &'static str, &'static str)> = None;
    const MISSING: Option<(u16, u64)> = None;
    const ONE_PER_ACCOUNT: bool = false;
    const SETS: &'static [&'static str] = &[];
    const PARENT_GONE: Option<(u16, u64)> = None;
    const GONE_WHEN: Option<&'static str> = None;
    const SECRET_FROM: Option<(&'static str, &'static str)> = None;
    const DOCUMENT: Option<(&'static str, &'static str)> = None;
    const LOOSE: &'static [&'static str] = &[];
    const LISTED: &'static [(&'static str, &'static str)] = &[];
    const FIXED: &'static [&'static str] = &[];
    const KEPT: &'static [&'static str] = &[];
    const PAGING: Paging = Paging::Numbered;
    /// The ID is the name, which no two objects share.
    const KEYED: bool = false;
    /// A read of one object answers for a while what was there before. The list
    /// does not.
    const READ_LATE: bool = false;
    /// Others own fields of the object, which a write has to give back:
    /// [`Plain::joined`].
    const SHARED: bool = false;
    /// Its deletion takes these: their path below it, their ID, what they are
    /// called and their kind.
    const TAKES: Option<(&'static str, &'static str, &'static str, &'static str)> = None;
    /// Cloudflare deletes the object while these use it, and says nothing.
    const USED_BY: &'static [User] = &[];
    /// Users nothing lists, and why.
    const UNSEEN_USERS: Option<(&'static str, &'static str)> = None;

    fn note_on(_: &dyn Fn(&str) -> bool) -> Option<&'static str> {
        None
    }

    /// Why Cloudflare would not do what these say, though it takes them.
    fn check(_: &Self::Props) -> Option<String> {
        None
    }

    /// Puts what others own of the `held` object into what is `wanted`, or
    /// says why the two do not go together.
    fn joined(_: &mut Map<String, Value>, _: &Value, _: Option<&Self::Props>) -> Option<String> {
        None
    }

    fn absent() -> Map<String, Value> {
        Map::new()
    }

    fn secret_body(_: &Self::Secrets) -> Map<String, Value> {
        Map::new()
    }

    fn shaped(_: &mut Map<String, Value>) {}

    fn read_back(_: &mut Map<String, Value>) {}

    const IN_USE: Option<(u64, &'static str)> = None;

    /// In words, for the code and message Cloudflare answers.
    fn refusal(_: u64, _: &str) -> Option<String> {
        None
    }

    /// What only one object may have, beside its name.
    fn claim(_: &Self::Props) -> Option<String> {
        None
    }

    /// Cloudflare refuses a write like this for a few seconds after it made
    /// something the object needs.
    fn passes(_: u64, _: &str) -> bool {
        false
    }

    fn local(_: &mut Value) {}

    fn kept_locally(_: &Apply<'_, Self>, _: &Self::Attrs) -> Result<()> {
        Ok(())
    }

    fn forgotten_locally(_: &Self::Attrs) -> Result<()> {
        Ok(())
    }
}

fn json(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or_default()
}

fn holes<R: Plain>() -> impl Iterator<Item = &'static str> {
    holes_in(R::PATH)
}

pub(super) fn holes_in(path: &str) -> impl Iterator<Item = &str> {
    path.split('/')
        .filter_map(|part| part.strip_prefix('{')?.strip_suffix('}'))
}

pub(super) fn fill(path: &str, fields: &Value) -> std::result::Result<String, String> {
    let mut filled = path.to_owned();
    for hole in holes_in(path) {
        let value = fields[hole].as_str().filter(|value| !value.is_empty());
        filled = filled.replace(&format!("{{{hole}}}"), value.ok_or(hole)?);
    }
    Ok(filled)
}

pub(crate) struct Place {
    account: String,
    path: String,
    parents: Map<String, Value>,
}

impl Place {
    fn placed(&self, mut record: Value) -> Value {
        if let Some(fields) = record.as_object_mut() {
            for (parent, id) in &self.parents {
                fields.entry(parent).or_insert_with(|| id.clone());
            }
        }
        record
    }

    fn one(&self, id: &str) -> String {
        format!("{}/{id}", self.path)
    }
}

fn spot<R: Plain>(at: &Place, id: &str) -> String {
    match R::DOCUMENT {
        Some(_) => at.path.clone(),
        None => at.one(id),
    }
}

fn uuid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(at, c)| match at {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn flattened<R: Plain>(mut record: Value) -> Option<Value> {
    let Some((field, _)) = R::DOCUMENT else {
        return Some(record);
    };
    let document = record.get_mut(field).map(Value::take).unwrap_or_default();
    if document.is_null() {
        return None;
    }
    let fields = record.as_object_mut()?;
    fields.remove(field);
    fields.extend(document.as_object().cloned().unwrap_or_default());
    fields.insert("name".into(), json!(field));
    Some(record)
}

fn cleared<R: Plain>(record: &Value) -> bool {
    let Some((_, cleared)) = R::DOCUMENT else {
        return false;
    };
    let cleared: Map<String, Value> = serde_json::from_str(cleared).unwrap_or_default();
    (cleared.iter()).all(|(field, value)| alike_value(&record[field], value))
}

fn place<R: Plain>(account: &str, fields: &Value) -> Result<Place> {
    for hole in holes::<R>() {
        if let Some(value) = fields[hole].as_str()
            && super::validate_id(value).is_err()
            && !uuid(value)
        {
            return Err(Error::invalid(format!(
                "{} {hole} {value:?} is not a Cloudflare ID: expected 32 hexadecimal digits or a UUID",
                R::TYPE
            )));
        }
    }
    let path = fill(R::PATH, fields)
        .map_err(|hole| Error::invalid(format!("{} has no {hole} to find it under", R::TYPE)))?;
    Ok(Place {
        account: account.to_owned(),
        path: format!("/accounts/{account}/{path}"),
        parents: (holes::<R>())
            .map(|hole| (hole.to_owned(), fields[hole].clone()))
            .collect(),
    })
}

fn named<R: Plain>(props: &R::Props) -> Option<String> {
    json(props)["name"].as_str().map(str::to_owned)
}

pub(crate) fn name<R: Plain>(identity: Identity<'_>, props: &R::Props) -> String {
    if let Some((field, _)) = R::DOCUMENT {
        return field.to_owned();
    }
    named::<R>(props).unwrap_or_else(|| super::resources::generated(identity, R::LONGEST))
}

pub(crate) fn generated<R: Plain>(props: &R::Props) -> bool {
    R::DOCUMENT.is_none() && named::<R>(props).is_none()
}

pub(crate) fn same<R: Plain>(found: &PublicAttrs<R>, recorded: &PublicAttrs<R>) -> bool {
    let (found, recorded) = (json(found), json(recorded));
    let same = |field: &str| found[field] == recorded[field];
    !recorded[R::ID].is_null() && same(R::ID) && same("created_at")
}

pub(crate) fn id<R: Plain>(found: &PublicAttrs<R>) -> String {
    json(found)[R::ID].as_str().unwrap_or_default().to_owned()
}

pub(crate) fn address<R: Plain>(identity: Identity<'_>, props: &R::Props) -> String {
    let fields = json(props);
    let parents = holes::<R>().map(|hole| fields[hole].as_str().unwrap_or_default().to_owned());
    let name = name::<R>(identity, props);
    parents
        .chain(std::iter::once(name))
        .collect::<Vec<_>>()
        .join("/")
}

fn checked<R: Plain>(name: &str, props: &R::Props) -> Result<()> {
    match R::check(props) {
        Some(why) => Err(Error::invalid(format!("{} {name}: {why}", R::TYPE))),
        None => Ok(()),
    }
}

fn deletes_first<R: Plain>(request: &Planning<'_, R>) -> bool {
    let (Some(prior), changes) = (request.prior, request.changes) else {
        return false;
    };
    R::immutable_props().iter().any(|prop| changes.prop(prop))
        && (R::ONE_PER_ACCOUNT
            || named::<R>(prior.props).is_some()
                && !changes.prop("name")
                && !changes.unknown("name"))
}

fn one_per_account<R: Plain>(other: &Value) -> Error {
    let (name, id) = (other["name"].as_str().unwrap_or_default(), &other[R::ID]);
    Error::conflict(format!(
        "the account already has a {} named {name} (ID {id}), and Cloudflare keeps one per account. To use it, look it up with `cx.lookup` and `.name(\"{name}\")`. To own it from this stack, declare it with `.name(\"{name}\")` and deploy with `--adopt`",
        R::TYPE
    ))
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

fn sorted(value: &Value) -> Value {
    let mut items = value.as_array().cloned().unwrap_or_default();
    items.sort_by_key(Value::to_string);
    Value::Array(items)
}

fn alike<R: Plain>(field: &str, found: &Value, declared: &Value) -> bool {
    if R::SETS.contains(&field) && found.is_array() {
        return sorted(found) == sorted(declared);
    }
    if R::LOOSE.contains(&field) {
        let text = |value: &Value| match value {
            Value::Null => Some(String::new()),
            Value::String(text) => Some(text.replace("\r\n", "\n").trim().to_owned()),
            _ => None,
        };
        if let (Some(found), Some(declared)) = (text(found), text(declared)) {
            return found == declared;
        }
    }
    alike_value(found, declared)
}

fn alike_value(found: &Value, declared: &Value) -> bool {
    match (found, declared) {
        (Value::Array(found), Value::Array(declared)) => {
            found.len() == declared.len()
                && found.iter().zip(declared).all(|(f, d)| alike_value(f, d))
        }
        (Value::Object(found), Value::Object(declared)) => {
            let none = Value::Null;
            (found.keys().chain(declared.keys())).all(|key| {
                alike_value(
                    found.get(key).unwrap_or(&none),
                    declared.get(key).unwrap_or(&none),
                )
            })
        }
        _ => found == declared,
    }
}

fn compared<R: Plain>(mut fields: Map<String, Value>) -> Map<String, Value> {
    R::read_back(&mut fields);
    fields
}

fn fixed<R: Plain>(field: &str) -> bool {
    R::immutable_props().contains(&field) || R::FIXED.contains(&field)
}

fn cleared_props<R: Plain>(prior: &R::Props, props: &R::Props) -> Vec<String> {
    let (before, now) = (json(prior), json(props));
    let before = before.as_object().cloned().unwrap_or_default();
    (before.into_iter())
        .filter(|(field, value)| !value.is_null() && now[field].is_null())
        .map(|(field, _)| field)
        .collect()
}

fn refuse_dropping_kept<R: Plain>(name: &str, prior: &R::Props, props: &R::Props) -> Result<()> {
    let dropped = cleared_props::<R>(prior, props);
    let Some(field) = (dropped.iter()).find(|field| R::KEPT.contains(&field.as_str())) else {
        return Ok(());
    };
    Err(Error::invalid(format!(
        "{} {name} no longer declares {field}, and Cloudflare keeps the last one it was given, {}. Declare the {field} you want",
        R::TYPE,
        json(prior)[field]
    )))
}

fn shown(value: &Value) -> String {
    let text = value.to_string();
    match text.char_indices().nth(80) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

async fn read_one<R: Plain>(api: &Api, at: &Place, id: &str) -> Result<Option<Value>> {
    let missing: Vec<(u16, u64)> = R::MISSING.into_iter().chain(R::PARENT_GONE).collect();
    let read = match R::READ_LATE {
        true => (listed(api, &at.path, R::ID, &missing, &[("search", id)]).await)
            .map(|all| all.into_iter().find(|record| record[R::ID] == id)),
        false => api.found(&spot::<R>(at, id), &missing).await,
    };
    let gone = |record: &Value| R::GONE_WHEN.is_some_and(|field| !record[field].is_null());
    let placed = |record| at.placed(record);
    read.map(|found| (found.filter(|record| !gone(record)).and_then(flattened::<R>)).map(placed))
        .map_err(|error| match error.kind() {
        spelter::ErrorKind::NotReady => error,
        _ => Error::conflict(format!(
            "{error}. Spelter does not know that answer as {} {id} being there or gone, so it neither changes nor forgets it. If it is gone, or you will remove it by hand, declare it with .retain() and deploy: Spelter then forgets it without deleting it",
            R::TYPE
        )),
    })
}

async fn records<R: Plain>(api: &Api, at: &Place) -> Result<Vec<Value>> {
    let all = match R::PAGING {
        Paging::Numbered => {
            listed(api, &at.path, R::ID, R::PARENT_GONE.as_slice(), R::LISTED).await?
        }
        Paging::Cursor => by_cursor(api, &at.path).await?,
        Paging::Whole => serde_json::from_value(api.get(&at.path).await?)?,
    };
    let gone = |record: &Value| R::GONE_WHEN.is_some_and(|field| !record[field].is_null());
    Ok(all.into_iter().filter(|record| !gone(record)).collect())
}

async fn by_cursor(api: &Api, path: &str) -> Result<Vec<Value>> {
    let mut all: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut request = api.request(Method::GET, path).query(&[("limit", "200")]);
        if let Some(cursor) = &cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        let (items, info): (Vec<Value>, Value) = api.send_listing(request).await?;
        let none = items.is_empty();
        all.extend(items);
        match info["cursor"].as_str().filter(|next| !next.is_empty()) {
            Some(next) if !none && cursor.as_deref() != Some(next) => {
                cursor = Some(next.to_owned())
            }
            _ => return Ok(all),
        }
    }
}

async fn listed(
    api: &Api,
    path: &str,
    id: &str,
    gone: &[(u16, u64)],
    only: &[(&str, &str)],
) -> Result<Vec<Value>> {
    let all = listed_unless(api, path, id, gone, only).await?;
    Ok(all.unwrap_or_default())
}

async fn listed_unless(
    api: &Api,
    path: &str,
    id: &str,
    gone: &[(u16, u64)],
    only: &[(&str, &str)],
) -> Result<Option<Vec<Value>>> {
    const PER_PAGE: usize = 100;
    let mut all: Vec<Value> = Vec::new();
    for page in 1usize.. {
        let request = api
            .request(Method::GET, path)
            .query(&[("page", page), ("per_page", PER_PAGE)])
            .query(only);
        let (items, info): (Vec<Value>, Value) = match gone {
            [] => api.send_listing(request).await?,
            gone => match api.listing_unless(request, gone).await? {
                Some((items, info)) => (serde_json::from_value(items)?, info),
                None => return Ok(None),
            },
        };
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
    Ok(Some(all))
}

pub(crate) async fn find<R: Plain>(
    api: &Api,
    account: &str,
    name: &str,
    props: &R::Props,
    hint: Option<&PublicAttrs<R>>,
) -> Result<Option<PublicAttrs<R>>> {
    let at = place::<R>(account, &json(props))?;
    if R::DOCUMENT.is_some() {
        let found = read_one::<R>(api, &at, "").await?;
        let free = |found: &Value| hint.is_none() && cleared::<R>(found);
        let found = found.filter(|found| !free(found));
        return found.map(|found| read(found, account)).transpose();
    }
    let recorded = hint.map(|hint| json(hint)[R::ID].clone());
    if let Some(id) = recorded.as_ref().and_then(Value::as_str)
        && let Some(found) = read_one::<R>(api, &at, id).await?
    {
        return Ok(Some(read(found, account)?));
    }
    if R::KEYED {
        let found = read_one::<R>(api, &at, name).await?;
        return found.map(|found| read(found, account)).transpose();
    }
    let all = records::<R>(api, &at).await?;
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
        let hole = |field: &str| holes::<R>().any(|hole| hole == field);
        body.extend(
            fields
                .into_iter()
                .filter(|(field, value)| !value.is_null() && !hole(field)),
        );
    }
    for field in R::SETS {
        if let Some(set) = body.get_mut(*field) {
            *set = sorted(set);
        }
    }
    if R::DOCUMENT.is_none() {
        body.insert("name".into(), json!(name));
    }
    R::shaped(&mut body);
    body
}

fn wrapped<R: Plain>(mut body: Map<String, Value>, create: bool) -> Value {
    if create {
        body.retain(|_, value| !value.is_null());
    }
    R::shaped(&mut body);
    match (R::DOCUMENT, R::MANY && create) {
        (Some((field, _)), _) => json!({ field: body }),
        (None, true) => json!([body]),
        (None, false) => Value::Object(body),
    }
}

fn told(error: &Value) -> (u64, &str) {
    let code = error["code"].as_u64().unwrap_or_default();
    (code, error["message"].as_str().unwrap_or_default())
}

async fn sent<R: Plain>(api: &Api, request: reqwest::RequestBuilder, name: &str) -> Result<Value> {
    let words = |error: &Value| {
        let (code, said) = told(error);
        R::refusal(code, said)
    };
    let mut tried = 1;
    loop {
        let again = request.try_clone().ok_or_else(|| {
            Error::msg("spelter bug: a request to Cloudflare cannot be sent again")
        })?;
        let sent = api.send_or_errors(again, |errors| words(&errors[0]).is_some());
        let errors = match sent.await? {
            Ok(record) => return Ok(record),
            Err(errors) => errors,
        };
        let (code, said) = told(&errors[0]);
        if R::passes(code, said) && tried < READS / 2 {
            tried += 1;
            tokio::time::sleep(pause()).await;
            continue;
        }
        let why = words(&errors[0]).unwrap_or_default();
        let code = match code {
            0 => String::new(),
            code => format!(" (code {code})"),
        };
        return Err(Error::invalid(format!(
            "Cloudflare refused {} {name}: {why}{code}",
            R::TYPE,
        )));
    }
}

async fn written_back<R: Plain>(
    api: &Api,
    at: &Place,
    method: Method,
    id: &str,
    name: &str,
    body: Value,
) -> Result<Value> {
    let path = match (R::DOCUMENT, method == Method::POST) {
        (None, true) => at.path.clone(),
        _ => spot::<R>(at, id),
    };
    let record = sent::<R>(api, api.request(method, &path).json(&body), name).await?;
    flattened::<R>(single(record)).ok_or_else(|| {
        Error::msg(format!(
            "Cloudflare answered a write of {} {id} with nothing in it",
            R::TYPE
        ))
    })
}

fn single(record: Value) -> Value {
    match record {
        Value::Array(mut records) if !records.is_empty() => records.swap_remove(0),
        record => record,
    }
}

async fn settled<R: Plain>(api: &Api, at: &Place, record: Value) -> Result<Value> {
    let Some((field, ready)) = R::READY else {
        return complete::<R>(api, at, record).await;
    };
    let id = record[R::ID].as_str().unwrap_or_default().to_owned();
    let mut record = record;
    for read in 0..=READS {
        if record[field] == ready {
            return complete::<R>(api, at, record).await;
        }
        if read == READS {
            break;
        }
        tokio::time::sleep(pause()).await;
        record = read_one::<R>(api, at, &id).await?.ok_or_else(|| {
            Error::not_ready(format!(
                "{} {id} went away before it became {ready}",
                R::TYPE
            ))
        })?;
    }
    Err(Error::not_ready(format!(
        "{} {id} is not {ready} a minute after it was written. Cloudflare is still making it; deploy again to wait for it",
        R::TYPE
    )))
}

fn written<R: Plain>(request: &Apply<'_, R>) -> String {
    let address = address::<R>(request.identity, request.props);
    super::api::written_key(R::KIND, &address, request.identity.instance)
}

const READS: u32 = 120;

const MAXIMUM_EXCEEDED: u64 = 1003;

fn pause() -> std::time::Duration {
    std::time::Duration::from_millis(if cfg!(test) { 1 } else { 500 })
}

async fn complete<R: Plain>(api: &Api, at: &Place, record: Value) -> Result<Value> {
    let id = record[R::ID].as_str().unwrap_or_default().to_owned();
    let mut record = match R::ONE_ONLY.iter().all(|field| record.get(*field).is_some()) {
        true => record,
        false => api.get(&spot::<R>(at, &id)).await?,
    };
    if let Some((below, field)) = R::SECRET_FROM
        && record.get(field).is_none()
    {
        record[field] = api.get(&format!("{}/{below}", at.one(&id))).await?;
    }
    Ok(at.placed(record))
}

pub(crate) async fn create<R: Plain>(
    api: &Api,
    account: &str,
    name: &str,
    request: &Apply<'_, R>,
) -> Result<R::Attrs> {
    checked::<R>(name, request.props)?;
    let at = place::<R>(account, &json(request.props))?;
    alone::<R>(api, account, name, request.props).await?;
    let mut body = desired::<R>(name, request.props);
    body.extend(R::secret_body(request.secrets));
    let body = wrapped::<R>(body, true);
    if R::DOCUMENT.is_some() {
        let record = written_back::<R>(api, &at, Method::PUT, "", name, body).await?;
        api.wrote(written(request), record[R::ID].as_str().unwrap_or_default());
        return read(settled::<R>(api, &at, record).await?, &at.account);
    }
    let post = api.request(Method::POST, &at.path).json(&body);
    let record = if R::ONE_PER_ACCOUNT {
        match api.send_or_refused(post, MAXIMUM_EXCEEDED).await? {
            Ok(record) => record,
            Err(errors) => {
                return Err(match records::<R>(api, &at).await?.first() {
                    Some(other) => one_per_account::<R>(other),
                    None => Error::conflict(format!(
                        "Cloudflare refused {name}: {}",
                        Value::from(errors)
                    )),
                });
            }
        }
    } else {
        sent::<R>(api, post, name).await?
    };
    let record = single(record);
    api.wrote(written(request), record[R::ID].as_str().unwrap_or_default());
    read(settled::<R>(api, &at, record).await?, &at.account)
}

pub(crate) async fn update<R: Plain>(
    api: &Api,
    account: &str,
    name: &str,
    request: &Apply<'_, R>,
    found: PublicAttrs<R>,
) -> Result<R::Attrs> {
    checked::<R>(name, request.props)?;
    let at = place::<R>(account, &json(request.props))?;
    let current = json(&found);
    let id = current[R::ID].as_str().unwrap_or_default().to_owned();
    if api
        .written(&written(request))
        .is_some_and(|wrote| wrote == id)
    {
        return read(settled::<R>(api, &at, current).await?, account);
    }
    let current = match R::READY {
        Some(_) => settled::<R>(api, &at, current).await?,
        None if R::SHARED => read_one::<R>(api, &at, &id).await?.ok_or_else(|| {
            Error::not_found(format!("{name} no longer exists. Plan again to create it"))
        })?,
        None => current,
    };
    let mut wanted = desired::<R>(name, request.props);
    if let Some(prior) = &request.prior {
        refuse_dropping_kept::<R>(name, prior.props, request.props)?;
        for field in cleared_props::<R>(prior.props, request.props) {
            wanted.entry(field).or_insert(Value::Null);
        }
    }
    if let Some(why) = R::joined(
        &mut wanted,
        &current,
        request.prior.map(|prior| prior.props),
    ) {
        return Err(Error::conflict(format!("{} {name}: {why}", R::TYPE)));
    }
    let held = compared::<R>(current.as_object().cloned().unwrap_or_default());
    let differs: Vec<String> = (compared::<R>(wanted.clone()).iter())
        .filter(|(field, value)| {
            let none = Value::Null;
            !alike::<R>(field, held.get(*field).unwrap_or(&none), value)
        })
        .map(|(field, _)| field.clone())
        .collect();
    if let Some(field) = differs.iter().find(|field| fixed::<R>(field)) {
        return Err(Error::conflict(format!(
            "{} {name} has {field} {} on Cloudflare, and the program declares {}. Cloudflare cannot change it in place: declare what is there, or remove the object and deploy again",
            R::TYPE,
            shown(&current[field]),
            shown(&wanted[field])
        )));
    }
    let mut sent = R::secret_body(request.secrets);
    let unread: Vec<&str> = (R::WRITE_ONLY.iter().copied())
        .filter(|field| match request.prior {
            Some(_) => request.changes.prop(field),
            None => R::UPDATE != Update::Never,
        })
        .collect();
    sent.retain(|field, _| unread.contains(&field.as_str()));
    let removed = unread.iter().any(|field| !sent.contains_key(*field));
    let differs: Vec<String> = (differs.into_iter())
        .chain(unread.iter().map(|f| f.to_string()))
        .collect();
    if differs.is_empty() {
        return read(complete::<R>(api, &at, current).await?, account);
    }
    if R::UPDATE == Update::Never || removed {
        return Err(Error::conflict(format!(
            "{} {name} cannot be changed in place, and its {} changed. Change something that replaces it as well",
            R::TYPE,
            differs.join(", ")
        )));
    }
    let (method, mut body) = match R::UPDATE {
        Update::Patch => (Method::PATCH, wanted),
        _ => (Method::PUT, wanted),
    };
    let differing = |field: &String| differs.contains(field) || R::UPDATE == Update::Put;
    body.retain(|field, _| differing(field) && !fixed::<R>(field));
    body.extend(sent);
    let record = written_back::<R>(api, &at, method, &id, name, wrapped::<R>(body, false)).await?;
    api.wrote(written(request), &id);
    read(settled::<R>(api, &at, record).await?, account)
}

pub(crate) async fn delete<R: Plain>(
    api: &Api,
    account: &str,
    found: &PublicAttrs<R>,
) -> Result<()> {
    let (at, id) = (place::<R>(account, &json(found))?, id::<R>(found));
    if let Some((field, cleared)) = R::DOCUMENT {
        let cleared: Value = serde_json::from_str(cleared).unwrap_or_default();
        let put = api
            .request(Method::PUT, &at.path)
            .json(&json!({ field: cleared }));
        return api.send::<Value>(put).await.map(drop);
    }
    let name = json(found)["name"].as_str().unwrap_or(&id).to_owned();
    let in_use = |code| R::IN_USE.is_some_and(|(busy, _)| busy == code);
    let words = |errors: &Value| {
        let (code, said) = told(&errors[0]);
        R::refusal(code, said).map(|why| (code, why))
    };
    for tried in 1.. {
        let delete = api.request(Method::DELETE, &at.one(&id));
        let known = |errors: &Value| in_use(told(&errors[0]).0) || words(errors).is_some();
        let errors = match api.send_or_errors(delete, known).await {
            Ok(Ok(_)) => break,
            Ok(Err(errors)) => Ok(Value::Array(errors)),
            Err(refused) => Err(refused),
        };
        match errors {
            Ok(errors) if let Some((code, why)) = words(&errors) => {
                return Err(Error::conflict(format!(
                    "Cloudflare does not delete {} {name}: {why} (code {code})",
                    R::TYPE
                )));
            }
            Ok(_) if tried < READS / 2 => tokio::time::sleep(pause()).await,
            Ok(errors) => {
                let code = told(&errors[0]).0;
                let (_, what) = R::IN_USE.unwrap_or_default();
                return Err(Error::conflict(format!(
                    "{} {id} is still in use after half a minute of deletes (code {code}): {what}",
                    R::TYPE
                )));
            }
            Err(refused) if read_one::<R>(api, &at, &id).await?.is_some() => return Err(refused),
            Err(_) => return Ok(()),
        }
    }
    for _ in 0..READS {
        if read_one::<R>(api, &at, &id).await?.is_none() {
            return Ok(());
        }
        tokio::time::sleep(pause()).await;
    }
    Err(Error::not_ready(format!(
        "{} {id} is still there after Cloudflare accepted its delete. Deploy again in a moment",
        R::TYPE
    )))
}

pub(crate) async fn contents<R: Plain>(
    api: &Api,
    account: &str,
    found: &PublicAttrs<R>,
) -> Result<spelter::Contents> {
    let mut contents = spelter::Contents::default();
    let (at, id) = (place::<R>(account, &json(found))?, id::<R>(found));
    let unseen = |what: &str, why: &str| spelter::Unseen {
        what: what.to_owned(),
        why: why.to_owned(),
    };
    for user in R::USED_BY {
        let path = format!("/accounts/{account}/{}", user.path);
        let forbidden = [(403, 10000)];
        let Some(all) = listed_unless(api, &path, user.id, &forbidden, &[]).await? else {
            let what = format!("each {} that uses it", user.noun);
            (contents.spared).push(unseen(&what, "this identity may not list them"));
            continue;
        };
        let uses = |other: &&Value| {
            (user.at.iter()).any(|at| other.pointer(at).is_some_and(|named| *named == id))
        };
        for other in all.iter().filter(uses) {
            let name = other["name"].as_str().unwrap_or_default();
            contents.waits.push(spelter::Inside {
                kind: Some(user.noun.to_owned()),
                ..spelter::Inside::at(format!("{account}/{}/{name}", user.kind))
            });
        }
    }
    if let Some((what, why)) = R::UNSEEN_USERS {
        contents.spared.push(unseen(what, why));
    }
    if let Some((below, key, noun, kind)) = R::TAKES {
        for item in by_cursor(api, &format!("{}/{below}", at.one(&id))).await? {
            let name = item[key].as_str().unwrap_or_default();
            contents.objects.push(spelter::Inside {
                kind: Some(noun.to_owned()),
                ..spelter::Inside::at(format!("{account}/{kind}/{id}/{name}"))
            });
        }
    }
    let Some((below, noun, kind)) = R::INSIDE else {
        return Ok(contents);
    };
    let below = format!("{}/{below}", at.one(&id));
    for item in listed(api, &below, "id", R::MISSING.as_slice(), &[]).await? {
        let name = item["name"].as_str().unwrap_or_default();
        contents.waits.push(spelter::Inside {
            kind: Some(noun.to_owned()),
            ..spelter::Inside::at(format!("{account}/{kind}/{id}/{name}"))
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
    let forecast = match R::note_on(&|prop| changes.prop(prop)) {
        Some(note) => forecast.note(note),
        None => forecast,
    };
    match read(attrs, account) {
        Ok(attrs) => forecast.attrs(&attrs),
        Err(_) => forecast,
    }
}

pub(crate) async fn alone<R: Plain>(
    api: &Api,
    account: &str,
    name: &str,
    props: &R::Props,
) -> Result<()> {
    if !R::ONE_PER_ACCOUNT {
        return Ok(());
    }
    let all = records::<R>(api, &place::<R>(account, &json(props))?).await?;
    match all.iter().find(|other| other["name"] != name) {
        Some(other) if all.iter().all(|one| one["name"] != name) => {
            Err(one_per_account::<R>(other))
        }
        _ => Ok(()),
    }
}

pub(crate) async fn drifted<R: Plain>(
    api: &Api,
    account: &str,
    request: &Planning<'_, R>,
    name: &str,
) -> Result<Vec<String>> {
    let (prior, Some(props)) = (request.prior, request.props) else {
        return Ok(Vec::new());
    };
    checked::<R>(name, props)?;
    let Some(prior) = prior else {
        return Ok(Vec::new());
    };
    let changes = request.changes;
    if (R::immutable_props().iter()).any(|prop| changes.prop(prop)) {
        return Ok(Vec::new());
    }
    refuse_dropping_kept::<R>(name, prior.props, props)?;
    let at = place::<R>(account, &json(prior.props))?;
    let Some(found) = read_one::<R>(api, &at, &id::<R>(prior.attrs)).await? else {
        return Ok(Vec::new());
    };
    let mut wanted = desired::<R>(name, props);
    if let Some(why) = R::joined(&mut wanted, &found, Some(prior.props)) {
        return Err(Error::conflict(format!("{} {name}: {why}", R::TYPE)));
    }
    let held = compared::<R>(found.as_object().cloned().unwrap_or_default());
    let notes = compared::<R>(wanted)
        .into_iter()
        .filter_map(|(field, value)| {
            let held = held
                .get(&field)
                .filter(|held| !alike::<R>(&field, held, &value) && !changes.prop(&field))?;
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
    checked::<R>(&name, props)?;
    let mut record = Value::Object(desired::<R>(&name, props));
    let fields = json(props);
    for hole in holes::<R>() {
        record[hole] = fields[hole].clone();
    }
    if !holes::<R>().any(|hole| hole == R::ID) {
        record[R::ID] = match R::KEYED {
            true => json!(name),
            false => json!(crate::local::id(&name)),
        };
    }
    if let Some((field, _)) = R::DOCUMENT {
        record["name"] = json!(field);
    }
    R::local(&mut record);
    Ok(serde_json::from_value(record)?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn a_path_takes_its_parents_id_from_the_props() {
        let path = "secrets_store/stores/{store_id}/secrets";
        let filled = super::fill(path, &json!({"store_id": "abc", "name": "KEY"}));
        assert_eq!(filled.as_deref(), Ok("secrets_store/stores/abc/secrets"));
        assert_eq!(
            super::fill(path, &json!({"name": "KEY"})),
            Err("store_id".to_owned())
        );
        assert_eq!(
            super::fill(path, &json!({"store_id": ""})),
            Err("store_id".to_owned())
        );
        assert_eq!(
            super::fill("challenges/widgets", &json!({})).as_deref(),
            Ok("challenges/widgets")
        );
    }

    #[test]
    fn an_id_is_32_hexadecimal_digits_or_a_uuid() {
        assert!(super::uuid("c3a5b7e2-1f0d-4c6b-9a8e-0123456789ab"));
        for not in [
            "c3a5b7e2-1f0d-4c6b-9a8e-0123456789a",
            "c3a5b7e2/1f0d-4c6b-9a8e-0123456789ab",
            "../../challenges/widgets/../../00000",
            "c3a5b7e21f0d4c6b9a8e0123456789abcdef",
        ] {
            assert!(!super::uuid(not), "{not}");
        }
    }

    #[test]
    fn values_compare_exactly_and_a_missing_field_is_none() {
        let alike = super::alike_value;
        assert!(alike(&json!({"a": 1, "c": null}), &json!({"a": 1})));
        assert!(!alike(&json!({"a": 1, "b": {}}), &json!({"a": 1})));
        assert!(!alike(
            &json!({"path": "^/docs "}),
            &json!({"path": "^/docs"})
        ));
        assert!(!alike(&json!({"path": ""}), &json!({})));
        assert!(!alike(&json!([1, 2]), &json!([1])));
        assert!(!alike(&json!(null), &json!("")));
    }
}
