//! Values that flow between resources.
//!
//! A resource's attributes do not exist when the program that declares it
//! runs; they exist once the resource has been deployed. [`Output<T>`] is a
//! typed reference to such a value. Passing one into another resource's
//! props draws a dependency edge, and the engine fills the value in before
//! it calls that resource's provider.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value as Json;
use spelter_core::{Data, Error, Hidden, Ref, Result, SECRET_MARKER, Tree};

/// A function the program keeps. The engine asks for its result once the
/// arguments are known.
pub(crate) type Function = dyn Fn(Vec<Data>) -> BoxFuture<'static, Result<Data>> + Send + Sync;

/// A build or other computation that independently declared resources share.
///
/// Include every input that selects the work in the equality comparison.
/// Equal requests of the same type share a result within one stack evaluation.
/// Later evaluations start fresh, even in the same process. For a closure
/// that you can pass directly to each consumer, use [`Output::compute`].
pub trait Computation: Eq + Send + Sync + 'static {
    /// The public value to use in resource inputs.
    type Output: Serialize;

    /// Run once on demand. Graph inspection alone never calls this.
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

/// Keep type identity as well as a callback. Comparing function addresses
/// would conflate implementations merged by the linker.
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

/// A place in a value that is filled in later.
#[derive(Clone)]
pub(crate) enum Later {
    /// An attribute of a resource.
    Ref(Ref),
    External(spelter_core::External),
    /// The parts, joined as text.
    Concat(Vec<Pending>),
    /// A function of the program applied to arguments.
    Call(Arc<Function>, Vec<Pending>),
    /// A zero-argument request with typed equality.
    Shared(Arc<dyn Shared>),
    /// A secret read under this name when the stack is deployed.
    Named(SecretReader),
    /// A secret the program holds.
    Held(Arc<Hidden>),
    /// A value that could not be built. Declaring it reports why.
    Failed(String),
}

/// A value as a program builds it: JSON with places filled in later.
pub(crate) type Pending = Tree<Later>;

/// True if a secret, or anything made from one, is somewhere in the value.
pub(crate) fn holds_secret(pending: &Pending) -> bool {
    match pending {
        Tree::Map(map) => map.values().any(holds_secret),
        Tree::List(values) => values.iter().any(holds_secret),
        Tree::Leaf(Later::Named(_) | Later::Held(_)) => true,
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

    /// An output whose value is already known.
    pub fn literal(value: T) -> Self
    where
        T: Serialize,
    {
        Output::from_pending(Arc::new(plain(&value)))
    }

    /// Transform the value once it is known.
    ///
    /// The function must give the same result for the same value: spelter
    /// may call it more than once, and state stores what it returned.
    pub fn map<U, F>(&self, function: F) -> Output<U>
    where
        T: DeserializeOwned,
        U: Serialize,
        F: Fn(T) -> U + Send + Sync + 'static,
    {
        self.try_map(move |value| Ok(function(value)))
    }

    /// Transform the value with a function that can fail. A failure fails
    /// the deploy of whatever consumes the result.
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

    /// A value the program works out while the stack is planned, such as
    /// the hash of something it builds. The function runs at most once per
    /// plan and once per deploy, and must give the same result each time.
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

    /// Share a typed request across resources, for example when several
    /// functions need the same executable. See [`Computation`].
    pub fn shared(request: impl Computation<Output = T>) -> Self {
        Self::from_pending(Arc::new(Tree::Leaf(Later::Shared(Arc::new(request)))))
    }

    /// Pair this output with another one.
    pub fn zip<U>(&self, other: &Output<U>) -> Output<(T, U)> {
        Output::from_pending(Arc::new(Tree::List(vec![
            (*self.pending).clone(),
            (*other.pending).clone(),
        ])))
    }

    /// Combine any number of outputs of the same type into one list.
    pub fn all(outputs: impl IntoIterator<Item = Output<T>>) -> Output<Vec<T>> {
        Output::from_pending(Arc::new(Tree::List(
            outputs
                .into_iter()
                .map(|output| (*output.pending).clone())
                .collect(),
        )))
    }

    /// One field of a struct-valued output. `#[spelter::attrs]` uses this to
    /// build the typed handle of a resource.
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

    /// Forget the type and treat the value as JSON.
    pub fn untyped(&self) -> Output<Json> {
        Output::from_pending(self.pending.clone())
    }

    /// The path of the attribute this output stands for, if it is one.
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
/// `interpolate!("{}-logs", bucket.name)` all work where a string is
/// wanted. A provider never sees an `Input`: by the time it runs, every
/// value has been filled in.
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

    /// A value shaped like the struct `T`, built field by field. The names
    /// must be the fields `T` is read from.
    ///
    /// Provider crates use this where a prop or a grant is a struct with
    /// outputs inside it. Each field goes through [`Input::erase`].
    pub fn fields<'a>(fields: impl IntoIterator<Item = (&'a str, Input<Json>)>) -> Self {
        Input::from_pending(Tree::Map(
            fields
                .into_iter()
                .map(|(name, value)| (name.to_string(), value.pending))
                .collect(),
        ))
    }

    /// Insert an output into an existing field of a serialized input. The
    /// path uses field names and decimal array indices. Missing paths fail
    /// during declaration. The provider still sees a typed `T` after resolution.
    ///
    /// Provider adapters can preserve a structured manifest for inspection
    /// while leaving its few computed fields (such as an image digest) open.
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

    /// Forget the type and treat the value as JSON.
    pub fn erase(self) -> Input<Json> {
        Input::from_pending(self.pending)
    }
}

impl<T> Input<Vec<T>> {
    /// A list, each item plain or an output.
    pub fn list<I: Into<Input<T>>>(items: impl IntoIterator<Item = I>) -> Self {
        Input::from_pending(Tree::List(
            items.into_iter().map(|item| item.into().pending).collect(),
        ))
    }
}

impl<T> Input<BTreeMap<String, T>> {
    /// A map, each value plain or an output.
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

// A custom serializer can put the rejected value in its diagnostic.
// Always cross into the engine with a marked value or a public error.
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
    /// The secret the type `S` names. Its value is read when the stack is
    /// deployed, never when it is declared.
    pub fn named<S: crate::SecretSource>() -> Self {
        Input::from_pending(Tree::Leaf(Later::Named(SecretReader::of::<S>())))
    }
}

/// A value that must stay out of logs and public state.
///
/// Plans and debug output redact it. Supplied inputs and stack outputs
/// retain only a salted fingerprint. Generated private attributes require
/// [`Stack::state_key`](crate::Stack::state_key) for encrypted storage.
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
    /// Wrap a sensitive value.
    pub fn new(value: T) -> Self {
        Secret(value)
    }

    /// The wrapped value. Do not print it.
    pub fn expose(&self) -> &T {
        &self.0
    }

    /// The wrapped value, by ownership. Do not print it.
    pub fn into_exposed(self) -> T {
        self.0
    }

    /// Derive another secret from this one. The result is still a secret.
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
    /// A secret is read from a place that holds one. Handed plain data, it
    /// wraps it.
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
                // Serde diagnostics can contain the rejected value verbatim.
                // Keep the surrounding public field path, never the cause.
                T::deserialize(deserializer)
                    .map(Secret)
                    .map_err(|_| serde::de::Error::custom("secret has an unexpected type"))
            }
        }

        deserializer.deserialize_newtype_struct(SECRET_MARKER, Wrapped(PhantomData))
    }
}

/// Something [`outputs!`](crate::outputs) and [`interpolate!`](crate::interpolate)
/// accept: a plain value, an output, a resource handle or a secret.
pub trait Value {
    /// What text built from this value is: `String`, or `Secret<String>`
    /// for a secret. What is made from a secret is a secret.
    #[doc(hidden)]
    type Text: Text;

    #[doc(hidden)]
    fn to_input(&self) -> Input<Json>;
}

/// The two kinds of text [`interpolate!`](crate::interpolate) builds.
#[doc(hidden)]
pub trait Text {
    /// Text built from this and something of kind `Other`.
    type And<Other: Text>: Text;
}

impl Text for String {
    type And<Other: Text> = Other;
}

impl Text for Secret<String> {
    type And<Other: Text> = Secret<String>;
}

/// Whether a value of this type is a secret, as [`Value::Text`] says.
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

/// What [`interpolate!`](crate::interpolate) builds, argument by argument.
/// `T` is the kind of text so far.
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

/// The named values a stack program returns, printed after a deploy.
///
/// Build one with [`outputs!`](crate::outputs).
#[derive(Default)]
pub struct Outputs(pub(crate) Vec<(String, Pending)>);

impl Outputs {
    /// An empty set of outputs.
    pub fn new() -> Self {
        Outputs(Vec::new())
    }

    /// Add a named value: an output, a resource handle, a secret, or
    /// anything serializable.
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
