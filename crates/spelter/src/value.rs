use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value as Json;
use spelter_core::{Data, Error, Hidden, Ref, Result, SECRET_MARKER, Tree};

pub(crate) type Function = dyn Fn(Vec<Data>) -> BoxFuture<'static, Result<Data>> + Send + Sync;

/// A build or other computation that separately declared resources share.
///
/// Include every input that selects the work in equality. Equal requests share
/// a result within one evaluation of the stack. For a closure you can pass to
/// each consumer, use [`Output::compute`].
pub trait Computation: Eq + Send + Sync + 'static {
    /// The public value used in resource inputs.
    type Output: Serialize;

    /// Runs once on demand. Graph inspection never calls it.
    fn run(&self) -> impl Future<Output = Result<Self::Output>> + Send;
}

pub(crate) trait Shared: std::any::Any + Send + Sync {
    fn same(&self, other: &dyn Shared) -> bool;
    fn evaluate(&self) -> BoxFuture<'_, Result<Data>>;
}

impl<C: Computation> Shared for C {
    fn same(&self, other: &dyn Shared) -> bool {
        (other as &dyn std::any::Any).downcast_ref::<C>() == Some(self)
    }

    fn evaluate(&self) -> BoxFuture<'_, Result<Data>> {
        Box::pin(async move { Ok(Tree::from(serde_json::to_value(self.run().await?)?)) })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SecretReader {
    pub name: &'static str,
    pub source: std::any::TypeId,
    pub read: fn() -> Result<Secret<String>>,
    pub help: Option<&'static str>,
}

impl SecretReader {
    pub fn of<S: crate::SecretSource>() -> Self {
        Self {
            name: S::NAME,
            source: std::any::TypeId::of::<S>(),
            read: S::read,
            help: S::HELP,
        }
    }
}

#[derive(Clone)]
pub(crate) enum Later {
    Ref(Ref),
    External(spelter_core::External),
    Concat(Vec<Pending>),
    Call(Arc<Function>, Vec<Pending>),
    Shared(Arc<dyn Shared>),
    Named(SecretReader),
    Computed(String),
    Held(Arc<Hidden>),
    Failed(String),
}

impl PartialEq for Later {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Later::Ref(a), Later::Ref(b)) => a == b,
            (Later::External(a), Later::External(b)) => a == b,
            (Later::Concat(a), Later::Concat(b)) => a == b,
            (Later::Call(f, a), Later::Call(g, b)) => Arc::ptr_eq(f, g) && a == b,
            (Later::Shared(a), Later::Shared(b)) => a.same(&**b),
            (Later::Named(a), Later::Named(b)) => a.source == b.source,
            (Later::Computed(a), Later::Computed(b)) => a == b,
            (Later::Held(a), Later::Held(b)) => a == b,
            _ => false,
        }
    }
}

pub(crate) type Pending = Tree<Later>;

pub(crate) fn holds_secret(pending: &Pending) -> bool {
    match pending {
        Tree::Map(map) => map.values().any(holds_secret),
        Tree::List(values) => values.iter().any(holds_secret),
        Tree::Leaf(Later::Named(_) | Later::Computed(_) | Later::Held(_)) => true,
        Tree::Leaf(Later::Concat(parts)) => parts.iter().any(holds_secret),
        Tree::Leaf(Later::Call(_, arguments)) => arguments.iter().any(holds_secret),
        _ => false,
    }
}

fn plain<T: Serialize + ?Sized>(value: &T) -> Pending {
    match serde_json::to_value(value) {
        Ok(json) => Tree::from(json),
        Err(error) => Tree::Leaf(Later::Failed(format!(
            "a value could not be serialized: {error}"
        ))),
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
    pub(crate) pending: Arc<Pending>,
    marker: PhantomData<fn() -> T>,
}

impl<T> Clone for Output<T> {
    fn clone(&self) -> Self {
        Output::from_pending(self.pending.clone())
    }
}

impl<T> fmt::Debug for Output<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.pending.as_plain() {
            Some(value) => write!(f, "Output({value})"),
            None => f.write_str("Output(<known after deploy>)"),
        }
    }
}

impl<T> Output<T> {
    pub(crate) fn from_pending(pending: Arc<Pending>) -> Self {
        Output {
            pending,
            marker: PhantomData,
        }
    }

    pub(crate) fn reference(resource: &str) -> Self {
        Output::from_pending(Arc::new(Tree::Leaf(Later::Ref(Ref {
            resource: resource.to_string(),
            path: Vec::new(),
        }))))
    }

    pub fn literal(value: T) -> Self
    where
        T: Serialize,
    {
        Output::from_pending(Arc::new(plain(&value)))
    }

    /// The function must give the same result for the same value: it may run
    /// more than once, and state stores what it returned.
    pub fn map<U, F>(&self, function: F) -> Output<U>
    where
        T: DeserializeOwned,
        U: Serialize,
        F: Fn(T) -> U + Send + Sync + 'static,
    {
        self.try_map(move |value| Ok(function(value)))
    }

    /// A failure fails the deploy of whatever consumes the result.
    pub fn try_map<U, F>(&self, function: F) -> Output<U>
    where
        T: DeserializeOwned,
        U: Serialize,
        F: Fn(T) -> Result<U> + Send + Sync + 'static,
    {
        let function = Arc::new(function);
        let call: Arc<Function> = Arc::new(move |mut arguments: Vec<Data>| {
            let function = function.clone();
            Box::pin(async move {
                let argument = arguments.pop().unwrap_or(Tree::Null);
                let typed: T = argument.into_typed().map_err(|error| {
                    Error::invalid(format!("an output has an unexpected shape: {error}"))
                })?;
                Ok(Tree::from(serde_json::to_value(function(typed)?)?))
            })
        });
        Output::from_pending(Arc::new(Tree::Leaf(Later::Call(
            call,
            vec![(*self.pending).clone()],
        ))))
    }

    /// A value worked out while planning, such as the hash of a build. Runs at
    /// most once per plan and once per deploy, and must give the same result
    /// each time.
    pub fn compute<F, Fut>(function: F) -> Output<T>
    where
        T: Serialize,
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let call: Arc<Function> = Arc::new(move |_| {
            let future = function();
            Box::pin(async move { Ok(Tree::from(serde_json::to_value(future.await?)?)) })
        });
        Output::from_pending(Arc::new(Tree::Leaf(Later::Call(call, Vec::new()))))
    }

    /// Share a typed request across resources, such as one executable for
    /// several functions. See [`Computation`].
    pub fn shared(request: impl Computation<Output = T>) -> Self {
        Self::from_pending(Arc::new(Tree::Leaf(Later::Shared(Arc::new(request)))))
    }

    pub fn zip<U>(&self, other: &Output<U>) -> Output<(T, U)> {
        Output::from_pending(Arc::new(Tree::List(vec![
            (*self.pending).clone(),
            (*other.pending).clone(),
        ])))
    }

    pub fn all(outputs: impl IntoIterator<Item = Output<T>>) -> Output<Vec<T>> {
        Output::from_pending(Arc::new(Tree::List(
            outputs
                .into_iter()
                .map(|output| (*output.pending).clone())
                .collect(),
        )))
    }

    #[doc(hidden)]
    pub fn field<U>(&self, name: &str) -> Output<U> {
        let pending = match &*self.pending {
            Tree::Leaf(Later::Ref(reference)) => {
                let mut path = reference.path.clone();
                path.push(name.to_string());
                Tree::Leaf(Later::Ref(Ref {
                    resource: reference.resource.clone(),
                    path,
                }))
            }
            Tree::Map(map) => map.get(name).cloned().unwrap_or(Tree::Null),
            other => {
                let name = name.to_string();
                let pick: Arc<Function> = Arc::new(move |mut arguments: Vec<Data>| {
                    let name = name.clone();
                    Box::pin(async move {
                        Ok(match arguments.pop() {
                            Some(Tree::Map(mut map)) => map.remove(&name).unwrap_or(Tree::Null),
                            _ => Tree::Null,
                        })
                    })
                });
                Tree::Leaf(Later::Call(pick, vec![other.clone()]))
            }
        };
        Output::from_pending(Arc::new(pending))
    }

    pub(crate) fn path(&self) -> Option<&[String]> {
        match &*self.pending {
            Tree::Leaf(Later::Ref(reference)) => Some(&reference.path),
            _ => None,
        }
    }
}

/// A value for a prop: plain, or built from outputs and secrets.
///
/// Props take `impl Into<Input<T>>`, so `"uploads"`, `bucket.name` and
/// `interpolate!("{}-logs", bucket.name)` all work where a string is wanted.
/// Providers only see filled-in values.
pub struct Input<T> {
    pub(crate) pending: Pending,
    marker: PhantomData<fn() -> T>,
}

impl<T> Clone for Input<T> {
    fn clone(&self) -> Self {
        Input::from_pending(self.pending.clone())
    }
}

impl<T> fmt::Debug for Input<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.pending.as_plain() {
            Some(value) => write!(f, "{value}"),
            None => f.write_str("<known after deploy>"),
        }
    }
}

impl<T> Input<T> {
    pub(crate) fn from_pending(pending: Pending) -> Self {
        Input {
            pending,
            marker: PhantomData,
        }
    }

    /// A value shaped like the struct `T`, built field by field, for props or
    /// grants with outputs inside. The names must be `T`'s fields. Each field
    /// goes through [`Input::erase`].
    pub fn fields<'a>(fields: impl IntoIterator<Item = (&'a str, Input<Json>)>) -> Self {
        Input::from_pending(Tree::Map(
            fields
                .into_iter()
                .map(|(name, value)| (name.to_string(), value.pending))
                .collect(),
        ))
    }

    /// Put an output into an existing field. `path` uses field names and
    /// decimal array indices. A missing path fails at declaration.
    ///
    /// Use it to keep a structured manifest inspectable with a few computed
    /// fields, such as an image digest.
    pub fn with_output<U>(mut self, path: &[&str], value: &Output<U>) -> Result<Self> {
        if path.is_empty() {
            return Err(Error::invalid("expected a field path within the input"));
        }
        let mut slot = &mut self.pending;
        for &key in path {
            slot = match slot {
                Tree::Map(fields) => fields.get_mut(key),
                Tree::List(values) => key.parse::<usize>().ok().and_then(|i| values.get_mut(i)),
                _ => None,
            }
            .ok_or_else(|| Error::invalid(format!("missing input field at {}", path.join("."))))?;
        }
        if slot.as_plain().is_none() {
            return Err(Error::invalid(format!(
                "cannot replace an existing dependency at {}",
                path.join(".")
            )));
        }
        *slot = (*value.pending).clone();
        Ok(self)
    }

    /// Treat the value as JSON.
    pub fn erase(self) -> Input<Json> {
        Input::from_pending(self.pending)
    }
}

impl<T> Input<Vec<T>> {
    /// Each item plain or an output.
    pub fn list<I: Into<Input<T>>>(items: impl IntoIterator<Item = I>) -> Self {
        Input::from_pending(Tree::List(
            items.into_iter().map(|item| item.into().pending).collect(),
        ))
    }
}

impl<T> Input<BTreeMap<String, T>> {
    /// Each value plain or an output.
    pub fn map<K: Into<String>, V: Into<Input<T>>>(
        entries: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Input::from_pending(Tree::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value.into().pending))
                .collect(),
        ))
    }
}

impl<T: Serialize> From<T> for Input<T> {
    fn from(value: T) -> Self {
        Input::from_pending(plain(&value))
    }
}

impl<T> From<Output<T>> for Input<T> {
    fn from(output: Output<T>) -> Self {
        Input::from_pending((*output.pending).clone())
    }
}

impl<T> From<&Output<T>> for Input<T> {
    fn from(output: &Output<T>) -> Self {
        Input::from_pending((*output.pending).clone())
    }
}

impl From<&str> for Input<String> {
    fn from(value: &str) -> Self {
        Input::from_pending(Tree::from(value))
    }
}

impl From<&String> for Input<String> {
    fn from(value: &String) -> Self {
        Input::from_pending(Tree::from(value.as_str()))
    }
}

impl<T: Serialize> TryFrom<Secret<T>> for Hidden {
    type Error = Error;

    fn try_from(secret: Secret<T>) -> Result<Self> {
        serde_json::to_value(secret.into_exposed())
            .map(Hidden::new)
            .map_err(|_| Error::invalid("a secret could not be serialized"))
    }
}

impl<T: Serialize> From<Secret<T>> for Input<Secret<T>> {
    fn from(secret: Secret<T>) -> Self {
        Input::from_pending(match Hidden::try_from(secret) {
            Ok(value) => Tree::Leaf(Later::Held(Arc::new(value))),
            Err(error) => Tree::Leaf(Later::Failed(error.to_string())),
        })
    }
}

impl<S: crate::SecretSource> From<S> for Input<Secret<String>> {
    fn from(_: S) -> Self {
        Input::named::<S>()
    }
}

impl Input<Secret<String>> {
    /// Read at deploy time, never at declaration.
    pub fn named<S: crate::SecretSource>() -> Self {
        Input::from_pending(Tree::Leaf(Later::Named(SecretReader::of::<S>())))
    }
}

impl Input<Secret<String>> {
    /// A secret under a prefix that a provider [computes](crate::secret::Computed).
    #[doc(hidden)]
    pub fn computed(name: impl Into<String>) -> Self {
        Input::from_pending(Tree::Leaf(Later::Computed(name.into())))
    }
}

/// A value that must stay out of logs and public state.
///
/// A `Secret` cannot be formatted and cannot be serialized, so it does not
/// end up in a log line or a JSON document by accident. The only way to
/// the value is [`Secret::expose`], which makes every use easy to find.
///
/// ```
/// use spelter::Secret;
///
/// let token = Secret::new("hunter2".to_string());
/// assert_eq!(format!("{token:?}"), "Secret(<redacted>)");
/// assert_eq!(token.expose(), "hunter2");
/// ```
#[derive(Clone)]
pub struct Secret<T = String>(T);

impl<T> Secret<T> {
    pub fn new(value: T) -> Self {
        Secret(value)
    }

    /// Do not print it.
    pub fn expose(&self) -> &T {
        &self.0
    }

    /// Do not print it.
    pub fn into_exposed(self) -> T {
        self.0
    }

    /// The result is still a secret.
    pub fn map<U>(self, function: impl FnOnce(T) -> U) -> Secret<U> {
        Secret(function(self.0))
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Secret<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Wrapped<T>(PhantomData<T>);

        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for Wrapped<T> {
            type Value = Secret<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a secret")
            }

            fn visit_newtype_struct<D: serde::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Secret<T>, D::Error> {
                T::deserialize(deserializer)
                    .map(Secret)
                    .map_err(|_| serde::de::Error::custom("secret has an unexpected type"))
            }
        }

        deserializer.deserialize_newtype_struct(SECRET_MARKER, Wrapped(PhantomData))
    }
}

/// What [`outputs!`](crate::outputs) and [`interpolate!`](crate::interpolate)
/// accept: a plain value, an output, a resource handle or a secret.
pub trait Value {
    #[doc(hidden)]
    type Text: Text;

    #[doc(hidden)]
    fn to_input(&self) -> Input<Json>;
}

#[doc(hidden)]
pub trait Text {
    type And<Other: Text>: Text;
}

impl Text for String {
    type And<Other: Text> = Other;
}

impl Text for Secret<String> {
    type And<Other: Text> = Secret<String>;
}

#[doc(hidden)]
pub trait Kind {
    type Text: Text;
}

impl<T: Serialize + ?Sized> Kind for T {
    type Text = String;
}

impl<T> Kind for Secret<T> {
    type Text = Secret<String>;
}

impl<T: Serialize + ?Sized> Value for T {
    type Text = String;

    fn to_input(&self) -> Input<Json> {
        Input::from_pending(plain(self))
    }
}

impl<T: Kind> Value for Output<T> {
    type Text = T::Text;

    fn to_input(&self) -> Input<Json> {
        Input::from_pending((*self.pending).clone())
    }
}

impl<T: Kind> Value for Input<T> {
    type Text = T::Text;

    fn to_input(&self) -> Input<Json> {
        Input::from_pending(self.pending.clone())
    }
}

impl<T: Serialize + Clone> Value for Secret<T> {
    type Text = Secret<String>;

    fn to_input(&self) -> Input<Json> {
        Input::<Secret<T>>::from(self.clone()).erase()
    }
}

/// Build an `Output<String>` from a template and values, where each `{}` is
/// replaced by the next argument. Arguments may be outputs or plain values.
///
/// Text built from a secret is a secret: with a secret among the
/// arguments, the result is an `Output<Secret<String>>`, which only a
/// prop or binding that holds a secret accepts.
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
        $crate::__Interpolate::new($template)
            $(.arg(&$argument))*
            .finish()
    };
}

#[doc(hidden)]
pub struct __Interpolate<T> {
    template: &'static str,
    arguments: Vec<Input<Json>>,
    text: PhantomData<fn() -> T>,
}

impl __Interpolate<String> {
    pub fn new(template: &'static str) -> Self {
        __Interpolate {
            template,
            arguments: Vec::new(),
            text: PhantomData,
        }
    }
}

impl<T: Text> __Interpolate<T> {
    pub fn arg<V: Value + ?Sized>(mut self, argument: &V) -> __Interpolate<T::And<V::Text>> {
        self.arguments.push(argument.to_input());
        __Interpolate {
            template: self.template,
            arguments: self.arguments,
            text: PhantomData,
        }
    }

    pub fn finish(self) -> Output<T> {
        let template = self.template;
        let pieces: Vec<&str> = template.split("{}").collect();
        let expected = pieces.len() - 1;
        let found = self.arguments.len();
        if expected != found {
            return Output::from_pending(Arc::new(Tree::Leaf(Later::Failed(format!(
                "interpolate!({template:?}) has {expected} placeholder(s) but {found} argument(s)"
            )))));
        }
        let mut parts: Vec<Pending> = Vec::with_capacity(pieces.len() + found);
        let mut arguments = self.arguments.into_iter();
        for (index, piece) in pieces.iter().enumerate() {
            if !piece.is_empty() {
                parts.push(Tree::from(*piece));
            }
            if index < expected
                && let Some(argument) = arguments.next()
            {
                parts.push(argument.pending);
            }
        }
        Output::from_pending(Arc::new(Tree::Leaf(Later::Concat(parts))))
    }
}

/// What a stack program returns, printed after a deploy. Build it with
/// [`outputs!`](crate::outputs).
#[derive(Default)]
pub struct Outputs(pub(crate) Vec<(String, Pending)>);

impl Outputs {
    pub fn new() -> Self {
        Outputs(Vec::new())
    }

    /// An output, a resource handle, a secret, or anything serializable.
    pub fn with<V: Value + ?Sized>(mut self, name: &str, value: &V) -> Self {
        self.0.push((name.to_string(), value.to_input().pending));
        self
    }
}

impl From<()> for Outputs {
    fn from((): ()) -> Self {
        Outputs::new()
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_secret_wraps_what_it_is_read_from() {
        let from_plain: Secret<String> = serde_json::from_value(json!("hunter2")).unwrap();
        assert_eq!(from_plain.expose(), "hunter2");
        let hidden: Data = Tree::Leaf(spelter_core::Hidden::new(json!("hunter2")));
        let from_hidden: Secret<String> = hidden.into_typed().unwrap();
        assert_eq!(from_hidden.expose(), "hunter2");
    }

    #[test]
    fn failed_secret_conversions_never_include_serde_diagnostics() {
        struct Broken;
        impl Serialize for Broken {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("synthetic-serialization-canary"))
            }
        }
        let input = Input::<Secret<Broken>>::from(Secret::new(Broken));
        let Tree::Leaf(Later::Failed(message)) = input.pending else {
            panic!("accepted invalid secret material");
        };
        assert_eq!(message, "a secret could not be serialized");

        let bad = "synthetic-deserialization-canary";
        let error = serde_json::from_value::<Secret<u32>>(json!(bad)).unwrap_err();
        assert!(!format!("{error} {error:?}").contains(bad));
    }

    #[test]
    fn nested_wiring_requires_a_plain_existing_slot() -> Result<()> {
        let image: Output<String> = Output::<Json>::reference("Build").field("image");
        let blank = || Input::<Json>::from(json!({"containers":[{"image":"", "name":"api"}]}));
        for invalid in [
            &[][..],
            &["missing"],
            &["containers", "1"],
            &["containers", "no"],
        ] {
            assert!(blank().with_output(invalid, &image).is_err());
        }
        let path = &["containers", "0", "image"];
        let wired = || blank().with_output(path, &image);
        assert!(wired()?.with_output(path, &image).is_err());
        assert!(wired()?.with_output(&["containers"], &image).is_err());
        Ok(())
    }

    #[test]
    fn a_field_of_a_reference_is_a_longer_reference() {
        let root: Output<Json> = Output::reference("Notes");
        let name: Output<String> = root.field("name");
        assert_eq!(name.path(), Some(["name".to_string()].as_slice()));
    }
}
