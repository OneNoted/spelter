//! Lazy values that flow between resources.
//!
//! A resource's attributes do not exist when the program that declares it
//! runs; they exist once the resource has been deployed. [`Output<T>`] is a
//! typed reference to such a value. Passing one into another resource's
//! props draws a dependency edge, and the engine resolves it before it calls
//! that resource's provider.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::error::{Error, Result};

/// JSON key marking a captured [`Output`] inside a [`Template`].
pub(crate) const OUTPUT_TAG: &str = "$spelter.output";
/// JSON key wrapping a [`Secret`] value while a deploy is running.
pub(crate) const SECRET_TAG: &str = "$spelter.secret";
/// JSON key of a sealed secret: what state holds instead of the value.
pub(crate) const SEALED_TAG: &str = "$spelter.sealed";

type MapFn = dyn Fn(Value) -> Result<Value> + Send + Sync;

/// One node of the expression an [`Output`] stands for.
pub(crate) enum Node {
    /// A value known when the program runs.
    Literal(Value),
    /// A value that could not be built; evaluating it reports why.
    Failed(String),
    /// All attributes of the resource with this fully qualified name.
    Resource(String),
    /// One field of the parent's value.
    Field(Arc<Node>, String),
    /// The parent's value passed through a function.
    Map(Arc<Node>, Box<MapFn>),
    /// Every child's value, as a JSON array.
    All(Vec<Arc<Node>>),
    /// A serialized structure with outputs inside it.
    Template(Template),
}

/// Looks up the deployed attributes of a resource by fully qualified name.
pub(crate) type Lookup<'a> = &'a dyn Fn(&str) -> Option<Value>;

impl Node {
    /// The value, or `None` while a resource it depends on has no known
    /// attributes yet.
    pub(crate) fn eval(&self, lookup: Lookup<'_>) -> Result<Option<Value>> {
        match self {
            Node::Literal(value) => Ok(Some(value.clone())),
            Node::Failed(message) => Err(Error::msg(message.clone())),
            Node::Resource(fqn) => Ok(lookup(fqn)),
            Node::Field(parent, name) => Ok(parent.eval(lookup)?.map(|value| match value {
                Value::Object(mut map) => map.remove(name).unwrap_or(Value::Null),
                _ => Value::Null,
            })),
            Node::Map(parent, function) => match parent.eval(lookup)? {
                Some(value) => function(value).map(Some),
                None => Ok(None),
            },
            Node::All(children) => {
                let mut values = Vec::with_capacity(children.len());
                for child in children {
                    match child.eval(lookup)? {
                        Some(value) => values.push(value),
                        None => return Ok(None),
                    }
                }
                Ok(Some(Value::Array(values)))
            }
            Node::Template(template) => Ok(match template.resolve(lookup)? {
                Resolved::Complete(value) => Some(value),
                Resolved::Partial(_) => None,
            }),
        }
    }

    /// Collect the fully qualified names of the resources this depends on.
    pub(crate) fn upstream(&self, into: &mut BTreeSet<String>) {
        match self {
            Node::Literal(_) | Node::Failed(_) => {}
            Node::Resource(fqn) => {
                into.insert(fqn.clone());
            }
            Node::Field(parent, _) | Node::Map(parent, _) => parent.upstream(into),
            Node::All(children) => children.iter().for_each(|child| child.upstream(into)),
            Node::Template(template) => {
                template.outputs.iter().for_each(|node| node.upstream(into))
            }
        }
    }
}

/// A typed value that is known only after the resources it depends on have
/// been deployed.
///
/// Outputs come from resource handles (`bucket.name`) and from the operators
/// here. They are cheap to clone.
///
/// ```
/// use spelter::Output;
///
/// let name = Output::literal("uploads".to_string());
/// let arn = name.map(|name| format!("arn:aws:s3:::{name}"));
/// let both: Output<(String, String)> = name.zip(&arn);
/// # let _ = both;
/// ```
pub struct Output<T> {
    pub(crate) node: Arc<Node>,
    marker: PhantomData<fn() -> T>,
}

impl<T> Clone for Output<T> {
    fn clone(&self) -> Self {
        Output::from_node(self.node.clone())
    }
}

impl<T> fmt::Debug for Output<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.node {
            Node::Literal(value) => write!(f, "Output({})", redact(value)),
            _ => f.write_str("Output(<unresolved>)"),
        }
    }
}

impl<T> Output<T> {
    pub(crate) fn from_node(node: Arc<Node>) -> Self {
        Output {
            node,
            marker: PhantomData,
        }
    }

    /// An output whose value is already known.
    pub fn literal(value: T) -> Self
    where
        T: Serialize,
    {
        Output::from_node(Arc::new(match serde_json::to_value(&value) {
            Ok(json) => Node::Literal(json),
            Err(error) => Node::Failed(format!("could not serialize a literal output: {error}")),
        }))
    }

    /// Transform the value once it is known.
    pub fn map<U, F>(&self, function: F) -> Output<U>
    where
        T: DeserializeOwned,
        U: Serialize,
        F: Fn(T) -> U + Send + Sync + 'static,
    {
        self.try_map(move |value| Ok(function(value)))
    }

    /// Transform the value with a function that can fail. A failure fails the
    /// deploy of whatever consumes the result.
    pub fn try_map<U, F>(&self, function: F) -> Output<U>
    where
        T: DeserializeOwned,
        U: Serialize,
        F: Fn(T) -> Result<U> + Send + Sync + 'static,
    {
        let apply = move |json: Value| -> Result<Value> {
            let typed: T = serde_json::from_value(json)
                .map_err(|error| Error::msg(format!("output has an unexpected shape: {error}")))?;
            Ok(serde_json::to_value(function(typed)?)?)
        };
        Output::from_node(Arc::new(Node::Map(self.node.clone(), Box::new(apply))))
    }

    /// Pair this output with another one.
    pub fn zip<U>(&self, other: &Output<U>) -> Output<(T, U)> {
        Output::from_node(Arc::new(Node::All(vec![
            self.node.clone(),
            other.node.clone(),
        ])))
    }

    /// Combine any number of outputs of the same type into one list.
    pub fn all(outputs: impl IntoIterator<Item = Output<T>>) -> Output<Vec<T>> {
        Output::from_node(Arc::new(Node::All(
            outputs.into_iter().map(|output| output.node).collect(),
        )))
    }

    /// One field of a struct-valued output. `#[spelter::attrs]` uses this to
    /// build the typed handle of a resource.
    #[doc(hidden)]
    pub fn field<U>(&self, name: &str) -> Output<U> {
        Output::from_node(Arc::new(Node::Field(self.node.clone(), name.to_string())))
    }

    /// Forget the type and treat the value as JSON.
    pub fn untyped(&self) -> Output<Value> {
        Output::from_node(self.node.clone())
    }

    /// The fully qualified names of the resources this output depends on.
    pub fn upstream(&self) -> Vec<String> {
        let mut names = BTreeSet::new();
        self.node.upstream(&mut names);
        names.into_iter().collect()
    }
}

impl Output<Value> {
    /// Lift any serializable structure with outputs inside it into a single
    /// output that resolves once all of them have.
    pub fn from_serialize<T: Serialize + ?Sized>(value: &T) -> Output<Value> {
        Output::from_node(Arc::new(match Template::capture(value) {
            Ok(template) => Node::Template(template),
            Err(error) => Node::Failed(error.to_string()),
        }))
    }
}

impl Output<String> {
    /// Build a string from a template and outputs. Each `{}` in the template
    /// is replaced by the next argument. See [`interpolate!`](crate::interpolate).
    pub fn interpolate(template: &str, arguments: Vec<Output<String>>) -> Output<String> {
        let pieces: Vec<String> = template.split("{}").map(str::to_string).collect();
        let expected = pieces.len() - 1;
        let found = arguments.len();
        if expected != found {
            return Output::from_node(Arc::new(Node::Failed(format!(
                "interpolate!({template:?}) has {expected} placeholder(s) but {found} argument(s)"
            ))));
        }
        Output::<String>::all(arguments).map(move |values| {
            let mut text = String::new();
            for (index, piece) in pieces.iter().enumerate() {
                text.push_str(piece);
                if let Some(value) = values.get(index) {
                    text.push_str(value);
                }
            }
            text
        })
    }
}

thread_local! {
    static CAPTURE: RefCell<Option<Vec<Arc<Node>>>> = const { RefCell::new(None) };
}

impl<T> Serialize for Output<T> {
    /// Inside the engine an output serializes as a placeholder that the
    /// engine later replaces with the value. Serialized anywhere else it is
    /// a placeholder with no value.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let index = CAPTURE.with(|capture| {
            capture.borrow_mut().as_mut().map(|nodes| {
                nodes.push(self.node.clone());
                nodes.len() - 1
            })
        });
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(OUTPUT_TAG, &index)?;
        map.end()
    }
}

impl<'de, T> Deserialize<'de> for Output<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Output::from_node(Arc::new(Node::Literal(value))))
    }
}

/// A serialized structure in which every [`Output`] is a numbered
/// placeholder, plus the outputs those numbers stand for.
pub(crate) struct Template {
    pub(crate) json: Value,
    pub(crate) outputs: Vec<Arc<Node>>,
}

/// What resolving a [`Template`] produced.
pub(crate) enum Resolved {
    /// Every output had a value.
    Complete(Value),
    /// Some outputs are not known yet; their placeholders remain.
    Partial(Value),
}

impl Template {
    /// Serialize `value`, recording every output inside it.
    pub(crate) fn capture<T: Serialize + ?Sized>(value: &T) -> Result<Template> {
        let previous = CAPTURE.with(|capture| capture.borrow_mut().replace(Vec::new()));
        let json = serde_json::to_value(value);
        let outputs = CAPTURE.with(|capture| {
            let mut slot = capture.borrow_mut();
            let captured = slot.take().unwrap_or_default();
            *slot = previous;
            captured
        });
        Ok(Template {
            json: json?,
            outputs,
        })
    }

    /// The fully qualified names of the resources the outputs depend on.
    pub(crate) fn upstream(&self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for node in &self.outputs {
            node.upstream(&mut names);
        }
        names
    }

    /// Replace every placeholder whose output has a value.
    pub(crate) fn resolve(&self, lookup: Lookup<'_>) -> Result<Resolved> {
        let mut values = Vec::with_capacity(self.outputs.len());
        for node in &self.outputs {
            values.push(node.eval(lookup)?);
        }
        let mut complete = true;
        let json = substitute(&self.json, &values, &mut complete);
        Ok(if complete {
            Resolved::Complete(json)
        } else {
            Resolved::Partial(json)
        })
    }
}

fn placeholder_index(value: &Value) -> Option<Option<usize>> {
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    let index = map.get(OUTPUT_TAG)?;
    Some(index.as_u64().map(|index| index as usize))
}

fn substitute(json: &Value, values: &[Option<Value>], complete: &mut bool) -> Value {
    if let Some(index) = placeholder_index(json) {
        return match index.and_then(|index| values.get(index).cloned().flatten()) {
            Some(value) => value,
            None => {
                *complete = false;
                json.clone()
            }
        };
    }
    match json {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute(item, values, complete))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), substitute(value, values, complete)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A copy of `json` that is safe to print: secrets are hidden and
/// unresolved outputs read as `<computed>`.
pub fn redact(json: &Value) -> Value {
    if let Some(map) = json.as_object() {
        if map.len() == 1 && (map.contains_key(SECRET_TAG) || map.contains_key(SEALED_TAG)) {
            return Value::String("<secret>".to_string());
        }
        if placeholder_index(json).is_some() {
            return Value::String("<computed>".to_string());
        }
    }
    match json {
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), redact(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A resource prop: either a plain value or an [`Output`] of one.
///
/// Props take `impl Into<Input<T>>`, so both `"uploads"` and `bucket.name`
/// work. A provider always sees resolved inputs and reads them by
/// dereferencing.
#[derive(Clone)]
pub enum Input<T> {
    /// A value known when the program runs.
    Value(T),
    /// A value known once other resources have been deployed.
    Output(Output<T>),
}

impl<T> Input<T> {
    /// The value, unless it is still an unresolved output.
    pub fn value(&self) -> Option<&T> {
        match self {
            Input::Value(value) => Some(value),
            Input::Output(_) => None,
        }
    }

    /// The value by ownership, unless it is still an unresolved output.
    pub fn into_value(self) -> Option<T> {
        match self {
            Input::Value(value) => Some(value),
            Input::Output(_) => None,
        }
    }

    /// The input as an output, whichever form it has.
    pub fn to_output(&self) -> Output<T>
    where
        T: Serialize + Clone,
    {
        match self {
            Input::Value(value) => Output::literal(value.clone()),
            Input::Output(output) => output.clone(),
        }
    }
}

impl<T> Deref for Input<T> {
    type Target = T;

    /// The resolved value.
    ///
    /// # Panics
    ///
    /// Panics if the input is an unresolved output. Providers never see one;
    /// code that builds props should use [`Input::value`] instead.
    fn deref(&self) -> &T {
        match self {
            Input::Value(value) => value,
            Input::Output(_) => panic!(
                "spelter: an Input was read before it was resolved; only providers see resolved inputs, use Input::value() elsewhere"
            ),
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for Input<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Input::Value(value) => value.fmt(f),
            Input::Output(output) => output.fmt(f),
        }
    }
}

impl<T: Default> Default for Input<T> {
    fn default() -> Self {
        Input::Value(T::default())
    }
}

impl<T: Serialize> Serialize for Input<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Input::Value(value) => value.serialize(serializer),
            Input::Output(output) => output.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Input<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Input::Value)
    }
}

impl<T> From<T> for Input<T> {
    fn from(value: T) -> Self {
        Input::Value(value)
    }
}

impl<T> From<Output<T>> for Input<T> {
    fn from(output: Output<T>) -> Self {
        Input::Output(output)
    }
}

impl<T> From<&Output<T>> for Input<T> {
    fn from(output: &Output<T>) -> Self {
        Input::Output(output.clone())
    }
}

impl From<&str> for Input<String> {
    fn from(value: &str) -> Self {
        Input::Value(value.to_string())
    }
}

impl From<&String> for Input<String> {
    fn from(value: &String) -> Self {
        Input::Value(value.clone())
    }
}

/// A value that must not be printed, logged or stored.
///
/// spelter never writes a secret's value to state. A plan, a diff and
/// `{:?}` show `<secret>`. State keeps a salted fingerprint, which is
/// enough to tell that a secret changed and not enough to read it. So the
/// secret a provider sees in the *old* props of a resource is sealed: it
/// can be compared with `==` but not read.
///
/// The only way to the value is [`Secret::expose`], which makes every use
/// easy to find.
///
/// ```
/// use spelter::Secret;
///
/// let token = Secret::new("hunter2".to_string());
/// assert_eq!(format!("{token:?}"), "Secret(<redacted>)");
/// assert_eq!(token.expose(), "hunter2");
/// ```
#[derive(Clone)]
pub struct Secret<T = String>(SecretValue<T>);

#[derive(Clone)]
enum SecretValue<T> {
    Plain(T),
    /// `v1:<salt>:<fingerprint>`, as read from state.
    Sealed(String),
}

impl<T> Secret<T> {
    /// Wrap a sensitive value.
    pub fn new(value: T) -> Self {
        Secret(SecretValue::Plain(value))
    }

    /// The wrapped value. Do not print it.
    ///
    /// # Panics
    ///
    /// Panics if the secret is sealed. Only the old props a provider is
    /// handed hold sealed secrets; use [`Secret::try_expose`] there.
    pub fn expose(&self) -> &T {
        self.try_expose().expect(
            "spelter: this secret was read from state, which never holds secret values; it can be compared but not exposed",
        )
    }

    /// The wrapped value, or `None` if the secret is sealed.
    pub fn try_expose(&self) -> Option<&T> {
        match &self.0 {
            SecretValue::Plain(value) => Some(value),
            SecretValue::Sealed(_) => None,
        }
    }

    /// True if this secret came from state and holds no value.
    pub fn is_sealed(&self) -> bool {
        matches!(self.0, SecretValue::Sealed(_))
    }

    /// Derive another secret from this one. The result is still a secret.
    ///
    /// # Panics
    ///
    /// Panics if the secret is sealed.
    pub fn map<U>(self, function: impl FnOnce(T) -> U) -> Secret<U> {
        match self.0 {
            SecretValue::Plain(value) => Secret::new(function(value)),
            SecretValue::Sealed(_) => panic!(
                "spelter: this secret was read from state, which never holds secret values; it cannot be mapped"
            ),
        }
    }
}

impl Secret<String> {
    /// Read a secret when the program deploys: from the process
    /// environment, else from `.env` in the working directory.
    pub fn env(name: &str) -> Result<Self> {
        crate::secret::lookup(name)
    }
}

impl<T: Serialize> PartialEq for Secret<T> {
    /// True if both hold the same value. A sealed secret compares by its
    /// fingerprint, so `news.token == olds.token` works in a provider.
    fn eq(&self, other: &Self) -> bool {
        let json = |value: &T| serde_json::to_value(value).ok();
        match (&self.0, &other.0) {
            (SecretValue::Plain(a), SecretValue::Plain(b)) => json(a) == json(b),
            (SecretValue::Sealed(a), SecretValue::Sealed(b)) => a == b,
            (SecretValue::Plain(plain), SecretValue::Sealed(sealed))
            | (SecretValue::Sealed(sealed), SecretValue::Plain(plain)) => {
                json(plain).is_some_and(|value| sealed_matches(sealed, &value))
            }
        }
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl<T: Serialize> Serialize for Secret<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        match &self.0 {
            SecretValue::Plain(value) => map.serialize_entry(SECRET_TAG, value)?,
            SecretValue::Sealed(sealed) => map.serialize_entry(SEALED_TAG, sealed)?,
        }
        map.end()
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Secret<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        enum Tagged<T> {
            #[serde(rename = "$spelter.secret")]
            Plain(T),
            #[serde(rename = "$spelter.sealed")]
            Sealed(String),
        }
        Ok(Secret(match Tagged::<T>::deserialize(deserializer)? {
            Tagged::Plain(value) => SecretValue::Plain(value),
            Tagged::Sealed(sealed) => SecretValue::Sealed(sealed),
        }))
    }
}

/// How many PBKDF2 rounds a fingerprint costs. It makes guessing a
/// low-entropy secret from leaked state this many times slower, and each
/// secret costs a few milliseconds per plan.
const SEAL_ROUNDS: u32 = 10_000;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn fingerprint(salt: &str, value: &Value) -> String {
    let mut hash = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(
        value.to_string().as_bytes(),
        salt.as_bytes(),
        SEAL_ROUNDS,
        &mut hash,
    );
    hex(&hash)
}

fn sealed_parts(sealed: &str) -> Option<(&str, &str)> {
    let rest = sealed.strip_prefix("v1:")?;
    rest.split_once(':')
}

/// True if `sealed` is the fingerprint of `value`.
fn sealed_matches(sealed: &str, value: &Value) -> bool {
    sealed_parts(sealed).is_some_and(|(salt, hash)| fingerprint(salt, value) == hash)
}

fn only_entry<'a>(json: &'a Value, tag: &str) -> Option<&'a Value> {
    let map = json.as_object()?;
    if map.len() == 1 { map.get(tag) } else { None }
}

/// A copy of `json` with every secret value replaced by a salted
/// fingerprint: the form in which state holds secrets.
///
/// A secret that is unchanged from `prior`, the sealed copy of the last
/// deploy, gets the same fingerprint again, so sealed copies compare equal
/// exactly when the values they came from are equal.
pub(crate) fn seal(json: &Value, prior: Option<&Value>) -> Result<Value> {
    if let Some(value) = only_entry(json, SECRET_TAG) {
        let previous = prior
            .and_then(|prior| only_entry(prior, SEALED_TAG))
            .and_then(Value::as_str);
        if let Some(previous) = previous
            && sealed_matches(previous, value)
        {
            return Ok(serde_json::json!({ SEALED_TAG: previous }));
        }
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt)
            .map_err(|error| Error::msg(format!("could not read random bytes: {error}")))?;
        let salt = hex(&salt);
        let sealed = format!("v1:{salt}:{}", fingerprint(&salt, value));
        return Ok(serde_json::json!({ SEALED_TAG: sealed }));
    }
    Ok(match json {
        Value::Array(items) => {
            let prior = prior.and_then(Value::as_array);
            let mut sealed = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                sealed.push(seal(item, prior.and_then(|prior| prior.get(index)))?);
            }
            Value::Array(sealed)
        }
        Value::Object(map) => {
            let prior = prior.and_then(Value::as_object);
            let mut sealed = serde_json::Map::with_capacity(map.len());
            for (key, value) in map {
                sealed.insert(
                    key.clone(),
                    seal(value, prior.and_then(|prior| prior.get(key)))?,
                );
            }
            Value::Object(sealed)
        }
        other => other.clone(),
    })
}

/// True if `json` holds a secret value anywhere.
pub(crate) fn holds_secret(json: &Value) -> bool {
    if only_entry(json, SECRET_TAG).is_some() {
        return true;
    }
    match json {
        Value::Array(items) => items.iter().any(holds_secret),
        Value::Object(map) => map.values().any(holds_secret),
        _ => false,
    }
}

/// Converts a value into the `Output<String>` that [`interpolate!`](crate::interpolate)
/// splices into its template.
pub trait ToOutputString {
    /// The value as a string output.
    fn to_output_string(&self) -> Output<String>;
}

impl<T: fmt::Display> ToOutputString for T {
    fn to_output_string(&self) -> Output<String> {
        Output::literal(self.to_string())
    }
}

impl<T: DeserializeOwned + fmt::Display> ToOutputString for Output<T> {
    fn to_output_string(&self) -> Output<String> {
        self.map(|value| value.to_string())
    }
}

impl<T: DeserializeOwned + Serialize + Clone + fmt::Display> ToOutputString for Input<T> {
    fn to_output_string(&self) -> Output<String> {
        self.to_output().map(|value| value.to_string())
    }
}

/// Build an `Output<String>` from a template and values, where each `{}` is
/// replaced by the next argument. Arguments may be outputs or plain values.
///
/// ```
/// use spelter::{interpolate, Output};
///
/// let bucket = Output::literal("uploads".to_string());
/// let arn = interpolate!("arn:aws:s3:::{}/*", bucket);
/// # let _ = arn;
/// ```
#[macro_export]
macro_rules! interpolate {
    ($template:literal $(, $argument:expr)* $(,)?) => {
        $crate::Output::<::std::string::String>::interpolate(
            $template,
            ::std::vec![$($crate::ToOutputString::to_output_string(&$argument)),*],
        )
    };
}

/// The named values a stack program returns, printed after a deploy.
///
/// Build one with [`outputs!`](crate::outputs).
#[derive(Default)]
pub struct Outputs(Vec<(String, Output<Value>)>);

impl Outputs {
    /// An empty set of outputs.
    pub fn new() -> Self {
        Outputs(Vec::new())
    }

    /// Add a named value: an output, a resource handle, or anything
    /// serializable.
    pub fn with<T: Serialize + ?Sized>(mut self, name: &str, value: &T) -> Self {
        self.0
            .push((name.to_string(), Output::from_serialize(value)));
        self
    }
}

impl Serialize for Outputs {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in &self.0 {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

/// Name the values a stack program returns.
///
/// ```
/// use spelter::{outputs, Output};
///
/// let url = Output::literal("https://example.com".to_string());
/// let outputs = outputs! { url: url, region: "eu-north-1" };
/// # let _ = outputs;
/// ```
#[macro_export]
macro_rules! outputs {
    ($($name:ident : $value:expr),* $(,)?) => {
        $crate::Outputs::new()$(.with(::core::stringify!($name), &$value))*
    };
}
