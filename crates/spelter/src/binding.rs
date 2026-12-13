//! Bindings connect a resource to the function that uses it.
//!
//! What a function may touch is a type. Each field is one capability on one
//! resource:
//!
//! ```ignore
//! #[derive(Bindings)]
//! struct Api {
//!     read: s3::GetObject<Notes>,
//!     write: s3::PutObject<Notes>,
//! }
//!
//! async fn serve(api: &Api, request: Request) -> Result<Response<Body>, lambda::Error> {
//!     let note = api.read.get("shopping").await?;
//!     // ...
//! }
//! ```
//!
//! That struct is used twice. While the stack is planned, spelter asks each
//! field what it needs: the bucket to declare, what the function must be
//! allowed, and what to pass to the running code. Inside the deployed
//! function it builds the struct, with a real client per field, and hands
//! it to the handler.
//!
//! Three things follow from the types alone:
//!
//! - A client only has the operations its field was granted.
//!   `api.read.put(...)` does not compile.
//! - Planning a host records the grant without constructing a client.
//!   A caller connecting separately to a deployment uses its own credentials.
//! - A grant no code uses is an unused field, and the compiler says so.

use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;

use serde::Serialize;
use serde::de::DeserializeOwned;
use spelter_core::{Data, Error, Hidden, Result, Tree};

use crate::resource::{Handle, Resource};
use crate::scope::Scope;
use crate::value::{Input, Pending};

/// Accept one event and return the destination's receipt. A caller can
/// choose an implementation through its bindings or supply one in a test.
/// Only acknowledge the source after the destination accepts the event.
pub trait EventSink<T>: Sync {
    type Receipt;
    fn emit(&self, event: T) -> impl Future<Output = Result<Self::Receipt>> + Send;
}

/// A kind of resource that runs code: a Lambda function, a Worker, a
/// container.
pub trait Host: 'static {
    /// What a capability may ask this kind of host to allow. For a Lambda
    /// function, an IAM statement.
    type Allow: Serialize + DeserializeOwned;

    /// What the platform hands the running code, such as its credentials.
    type Env: 'static;
}

/// One capability as a program declared it.
#[derive(Clone)]
pub(crate) struct Granted {
    pub(crate) capability: String,
    pub(crate) may: Option<String>,
    pub(crate) on: Vec<String>,
    pub(crate) allow: Vec<Pending>,
    pub(crate) wiring: Pending,
}

#[derive(Clone)]
enum Node {
    One(Granted),
    Many(BTreeMap<String, Node>),
}

/// What a binding asks for while the stack is planned: what the host must
/// allow, and the wiring to pass to the running code.
///
/// `W` is the type of that wiring. [`Bindings::connect`] is handed the
/// same type inside the deployed host.
pub struct Grant<H: Host, W> {
    node: Node,
    marker: PhantomData<fn() -> (H, W)>,
}

impl<H: Host, W> Grant<H, W> {
    /// A grant of the capability called `capability`, for example
    /// `AWS.S3.GetObject`, that passes `wiring` to the running code.
    pub fn new(capability: &str, wiring: impl Into<Input<W>>) -> Self {
        Grant {
            node: Node::One(Granted {
                capability: capability.to_string(),
                may: None,
                on: Vec::new(),
                allow: Vec::new(),
                wiring: wiring.into().pending,
            }),
            marker: PhantomData,
        }
    }

    /// Say in words what the capability lets the code do to a resource. A
    /// plan then reads "Api may read Notes". The host is deployed after
    /// the resource.
    pub fn may<R: Resource>(mut self, verb: &str, resource: &Handle<R>) -> Self {
        if let Node::One(granted) = &mut self.node {
            granted.may = Some(verb.to_string());
            granted.on.push(resource.id().to_string());
        }
        self
    }

    /// Something the host must allow its code to do.
    pub fn allow(mut self, allow: impl Into<Input<H::Allow>>) -> Self {
        if let Node::One(granted) = &mut self.node {
            granted.allow.push(allow.into().pending);
        }
        self
    }
}

impl<H: Host> Grant<H, Group> {
    /// A grant made of other grants, by field.
    pub fn group() -> Self {
        Grant {
            node: Node::Many(BTreeMap::new()),
            marker: PhantomData,
        }
    }

    /// Add the grant of one field.
    pub fn field<W>(mut self, name: &str, grant: Grant<H, W>) -> Self {
        if let Node::Many(fields) = &mut self.node {
            fields.insert(name.to_string(), grant.node);
        }
        self
    }
}

/// What a resource's code is given: every capability, by the path of the
/// field that holds it.
#[derive(Clone, Default)]
pub struct Given {
    pub(crate) by_field: BTreeMap<String, Granted>,
}

fn flatten(node: Node, path: String, into: &mut BTreeMap<String, Granted>) {
    match node {
        Node::One(granted) => {
            into.insert(path, granted);
        }
        Node::Many(fields) => {
            for (name, node) in fields {
                let path = if path.is_empty() {
                    name
                } else {
                    format!("{path}.{name}")
                };
                flatten(node, path, into);
            }
        }
    }
}

impl Given {
    /// What the bindings `B` ask of a host of kind `H`. Declares whatever
    /// they name on `cx`.
    pub fn of<H: Host, B: Bindings<H>>(cx: &Scope) -> Result<Given> {
        let mut by_field = BTreeMap::new();
        flatten(B::grant(cx)?.node, String::new(), &mut by_field);
        Ok(Given { by_field })
    }
}

/// The wiring of a struct of bindings: the wiring of each field, by name.
pub struct Group {
    fields: BTreeMap<String, Part>,
    path: String,
}

enum Part {
    One(Data),
    Many(BTreeMap<String, Part>),
}

impl Group {
    /// The wiring of one field, taken out of the group.
    pub fn take<W: Wiring>(&mut self, name: &str) -> Result<W> {
        let path = if self.path.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", self.path)
        };
        W::from_part(self.fields.remove(name).map(PartHandle), path)
    }
}

mod sealed {
    pub trait Sealed {}
}

/// A type of wiring: any value that can be written and read back, or a
/// [`Group`] of them.
pub trait Wiring: Sized + sealed::Sealed {
    #[doc(hidden)]
    fn from_part(part: Option<PartHandle>, path: String) -> Result<Self>;
}

#[doc(hidden)]
pub struct PartHandle(Part);

fn nothing_wired(path: &str) -> Error {
    Error::invalid(format!(
        "nothing was wired for `{path}`; was this code deployed by the program that is running?"
    ))
}

impl<T: Serialize + DeserializeOwned> sealed::Sealed for T {}

impl<T: Serialize + DeserializeOwned> Wiring for T {
    fn from_part(part: Option<PartHandle>, path: String) -> Result<Self> {
        match part {
            Some(PartHandle(Part::One(data))) => data.into_typed().map_err(|error| {
                Error::invalid(format!(
                    "the wiring of `{path}` has an unexpected shape: {error}"
                ))
            }),
            _ => Err(nothing_wired(&path)),
        }
    }
}

impl<T: DeserializeOwned> sealed::Sealed for crate::Secret<T> {}

impl<T: DeserializeOwned> Wiring for crate::Secret<T> {
    fn from_part(part: Option<PartHandle>, path: String) -> Result<Self> {
        match part {
            Some(PartHandle(Part::One(data))) => data.into_typed().map_err(|error| {
                Error::invalid(format!(
                    "the wiring of `{path}` has an unexpected shape: {error}"
                ))
            }),
            _ => Err(nothing_wired(&path)),
        }
    }
}

impl sealed::Sealed for Group {}

impl Wiring for Group {
    fn from_part(part: Option<PartHandle>, path: String) -> Result<Self> {
        match part {
            Some(PartHandle(Part::Many(fields))) => Ok(Group { fields, path }),
            // A struct with no bindings beneath it has nothing wired.
            None => Ok(Group {
                fields: BTreeMap::new(),
                path,
            }),
            Some(PartHandle(Part::One(_))) => Err(Error::invalid(format!(
                "`{path}` was wired as one capability, and the running code expects several"
            ))),
        }
    }
}

/// Build the bindings `B` inside a running host, from the wiring the
/// deploy passed it: by field path, what each capability wired.
pub async fn connect<H: Host, B: Bindings<H>>(wiring: Wired, env: &H::Env) -> Result<B> {
    let mut root: BTreeMap<String, Part> = BTreeMap::new();
    let mut whole = None;
    for (path, data) in wiring {
        if path.is_empty() {
            whole = Some(data);
            continue;
        }
        let mut fields = &mut root;
        let mut names = path.split('.').peekable();
        while let Some(name) = names.next() {
            if names.peek().is_none() {
                fields.insert(name.to_string(), Part::One(data));
                break;
            }
            let entry = fields
                .entry(name.to_string())
                .or_insert_with(|| Part::Many(BTreeMap::new()));
            match entry {
                Part::Many(next) => fields = next,
                Part::One(_) => break,
            }
        }
    }
    let part = match whole {
        Some(data) => Some(PartHandle(Part::One(data))),
        None if root.is_empty() => None,
        None => Some(PartHandle(Part::Many(root))),
    };
    B::connect(B::Wiring::from_part(part, String::new())?, env).await
}

/// What each capability wired, by the path of the field that holds it.
pub type Wired = BTreeMap<String, Data>;

/// Split what a host's provider was handed into what to allow and what to
/// wire.
///
/// The provider of a resource that runs code calls this on
/// `request.given`. Turning the first into permissions and delivering the
/// second to the running code is the provider's whole part in bindings.
pub fn allowed<H: Host>(
    given: &BTreeMap<String, spelter_core::Given<Hidden>>,
) -> Result<(Vec<H::Allow>, Wired)> {
    let mut allow = Vec::new();
    let mut wiring = BTreeMap::new();
    for (field, entry) in given {
        if let Tree::List(items) = &entry.allow {
            for item in items {
                allow.push(item.clone().into_typed().map_err(|error| {
                    Error::invalid(format!(
                        "what `{field}` asks to allow has an unexpected shape: {error}"
                    ))
                })?);
            }
        }
        wiring.insert(field.clone(), entry.wiring.clone());
    }
    Ok((allow, wiring))
}

/// What a function is given: one capability, or a struct or tuple of them.
///
/// `H` is the kind of host that can hold it. A binding for Lambda
/// functions cannot be given to a Worker; that is a compile error.
///
/// Derive it for a struct whose fields are bindings with
/// `#[derive(Bindings)]`. Implement it to write a capability of your own.
///
/// # Writing a capability
///
/// A capability is ordinary code: one `impl` that holds both halves.
///
/// ```ignore
/// impl<B: Declare<Resource = Bucket> + Default + 'static> Bindings<lambda::Function> for GetObject<B> {
///     /// What the client needs at run time: the bucket's name.
///     type Wiring = String;
///
///     /// While the stack is planned: what to allow, and what to pass on.
///     fn grant(cx: &Scope) -> Result<Grant<lambda::Function, String>> {
///         let bucket = cx.resolve::<B>();
///         Ok(Grant::new("AWS.S3.GetObject", &bucket.name)
///             .may("read", &bucket)
///             .allow(Statement::allow(["s3:GetObject"], [interpolate!("{}/*", bucket.arn)])))
///     }
///
///     /// Inside the function: the same value comes back.
///     async fn connect(bucket: String, env: &lambda::Env) -> Result<Self> {
///         Ok(GetObject::new(env.s3(), bucket))
///     }
/// }
/// ```
///
/// The wiring has one type on both sides, and spelter carries it from the
/// deploy to the running code under the name of the field that holds the
/// capability. There is no environment variable to name twice.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not something a `{H}` can be given",
    label = "not a binding a `{H}` can hold",
    note = "every field must be a binding for this kind of function",
    note = "for a struct of bindings, add `#[derive(Bindings)]`",
    note = "a function must be given a handler before it can be declared"
)]
pub trait Bindings<H: Host>: Sized + 'static {
    /// What is passed from the deploy to the running code. For a struct of
    /// bindings this is [`Group`].
    type Wiring: Wiring;

    /// While the stack is planned: declare what this needs on `cx`, and
    /// say what the host must allow and what to pass to the running code.
    fn grant(cx: &Scope) -> Result<Grant<H, Self::Wiring>>;

    /// Inside the deployed host: build the value from the wiring `grant`
    /// passed and from what the platform handed the code.
    fn connect(wiring: Self::Wiring, env: &H::Env) -> impl Future<Output = Result<Self>>;
}

impl<H: Host> Bindings<H> for () {
    type Wiring = Group;

    fn grant(_: &Scope) -> Result<Grant<H, Group>> {
        Ok(Grant::group())
    }

    async fn connect(_: Group, _: &H::Env) -> Result<Self> {
        Ok(())
    }
}

macro_rules! tuple_bindings {
    ($(($name:ident, $index:tt)),+) => {
        impl<H: Host, $($name: Bindings<H>),+> Bindings<H> for ($($name,)+) {
            type Wiring = Group;

            fn grant(cx: &Scope) -> Result<Grant<H, Group>> {
                Ok(Grant::group()$(.field(stringify!($index), $name::grant(cx)?))+)
            }

            async fn connect(mut wiring: Group, env: &H::Env) -> Result<Self> {
                Ok(($($name::connect(wiring.take(stringify!($index))?, env).await?,)+))
            }
        }
    };
}

tuple_bindings!((A, 0));
tuple_bindings!((A, 0), (B, 1));
tuple_bindings!((A, 0), (B, 1), (C, 2));
tuple_bindings!((A, 0), (B, 1), (C, 2), (D, 3));
tuple_bindings!((A, 0), (B, 1), (C, 2), (D, 3), (E, 4));
tuple_bindings!((A, 0), (B, 1), (C, 2), (D, 3), (E, 4), (F, 5));
