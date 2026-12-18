//! A binding declares the access and configuration a runtime client needs.
//!
//! During declaration the provider reads the grants for each field. At
//! startup, the runtime supplies those fields to the handler. For example,
//! a Lambda given `s3::GetObject<Photos>` can call `get` on that field.
//! A call to `put` fails to compile. Code that constructs a separate SDK
//! client uses the credentials available to that process.
//!
//! A grant's `allow` statements are what the host must enforce. Its
//! human-readable label helps explain the request.

use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use spelter_core::{Data, Error, Hidden, Result, Tree};

use crate::resource::{Handle, Resource};
use crate::scope::Scope;
use crate::value::{Input, Pending};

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
    owner: Option<Arc<()>>,
    pub(crate) capability: String,
    pub(crate) may: Option<String>,
    pub(crate) on: Vec<String>,
    pub(crate) allow: Vec<Pending>,
    pub(crate) wiring: Pending,
}

#[derive(Clone)]
enum Node {
    Invalid(String),
    One(Granted),
    Many(BTreeMap<String, (Node, &'static std::panic::Location<'static>)>),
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
                owner: None,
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
    pub fn may<R: Resource, S>(mut self, verb: &str, resource: &Handle<R, S>) -> Self {
        if let Node::One(granted) = &mut self.node {
            if granted
                .owner
                .as_ref()
                .is_some_and(|o| !Arc::ptr_eq(o, &resource.owner))
            {
                self.node =
                    Node::Invalid("binding targets belong to different stack evaluations".into());
                return self;
            }
            granted.owner = Some(resource.owner.clone());
            granted.may = Some(verb.to_string());
            granted.on.push(resource.key().to_string());
        } else if matches!(&self.node, Node::Many(_)) {
            self.node = Node::Invalid("put may on the individual binding, not its group".into());
        }
        self
    }

    /// Something the host must allow its code to do.
    pub fn allow(mut self, allow: impl Into<Input<H::Allow>>) -> Self {
        if let Node::One(granted) = &mut self.node {
            granted.allow.push(allow.into().pending);
        } else if matches!(&self.node, Node::Many(_)) {
            self.node = Node::Invalid("put allow on the individual binding, not its group".into());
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
    ///
    /// A name that starts with `@` is refused: those are kept for what a
    /// host gives its code beside the handler's bindings, such as the grant
    /// of what starts it, which the host places with [`Given::nest`].
    #[track_caller]
    pub fn field<W>(self, name: &str, grant: Grant<H, W>) -> Self {
        self.field_at(name, grant, std::panic::Location::caller())
    }

    /// The derive macro supplies the location of the field identifier.
    #[doc(hidden)]
    pub fn field_at<W>(
        mut self,
        name: &str,
        grant: Grant<H, W>,
        caller: &'static std::panic::Location<'static>,
    ) -> Self {
        if let Node::Many(fields) = &mut self.node {
            if name.is_empty() || name.contains('.') {
                self.node = Node::Invalid(format!(
                    "invalid binding field {name:?}. Use a group for nested fields"
                ));
            } else if name.starts_with(RESERVED) {
                self.node = Node::Invalid(format!(
                    "binding field {name:?} starts with {RESERVED:?}, which is kept for what a host gives its code beside the handler's bindings, such as the grant of the event that starts it. Name the field without it"
                ));
            } else if fields
                .insert(name.to_string(), (grant.node, caller))
                .is_some()
            {
                self.node = Node::Invalid(format!("binding field {name:?} is declared twice"));
            }
        }
        self
    }
}

/// Field names that start with this are a host's: a handler's bindings
/// cannot use them, and a host puts what it adds beside them under one,
/// with [`Given::nest`].
const RESERVED: &str = "@";

/// What a resource's code is given: every capability, by the path of the
/// field that holds it.
#[derive(Clone, Default)]
pub struct Given {
    owner: Option<Arc<()>>,
    pub(crate) by_field: BTreeMap<String, Granted>,
    pub(crate) locations: BTreeMap<String, &'static std::panic::Location<'static>>,
}

fn flatten(node: Node, path: String, into: &mut Given) -> Result<()> {
    match node {
        Node::Invalid(message) => return Err(Error::invalid(message)),
        Node::One(granted) => {
            if let Some(owner) = &granted.owner {
                into.check_owner(owner)?;
            }
            into.by_field.insert(path, granted);
        }
        Node::Many(fields) => {
            for (name, (node, caller)) in fields {
                let path = if path.is_empty() {
                    name
                } else {
                    format!("{path}.{name}")
                };
                into.locations.insert(path.clone(), caller);
                flatten(node, path, into)?;
            }
        }
    }
    Ok(())
}

impl Given {
    #[doc = "Read this capability's known public wiring across proposed and recorded grants, skipping unknowns and secrets."]
    pub fn wiring_for<W: DeserializeOwned, L>(
        capability: &str,
        proposed: &BTreeMap<String, spelter_core::Given<L>>,
        recorded: Option<&BTreeMap<String, spelter_core::Given<spelter_core::Seal>>>,
    ) -> Result<Vec<W>> {
        fn public<L>(
            grants: &BTreeMap<String, spelter_core::Given<L>>,
            capability: &str,
        ) -> impl Iterator<Item = serde_json::Value> {
            grants
                .values()
                .filter(move |grant| grant.capability == capability)
                .filter_map(|grant| grant.wiring.as_plain())
        }
        public(proposed, capability)
            .chain(
                recorded
                    .into_iter()
                    .flat_map(|grants| public(grants, capability)),
            )
            .map(|value| {
                serde_json::from_value(value)
                    .map_err(|_| Error::invalid(format!("invalid wiring for {capability}")))
            })
            .collect()
    }

    pub(crate) fn check_owner(&self, owner: &Arc<()>) -> Result<()> {
        if self.owner.as_ref().is_some_and(|o| !Arc::ptr_eq(o, owner)) {
            return Err(Error::invalid(
                "binding belongs to a different stack evaluation",
            ));
        }
        Ok(())
    }

    /// What the bindings `B` ask of a host of kind `H`. Declares whatever
    /// they name on `cx`.
    pub fn of<H: Host, B: Bindings<H>>(cx: &Scope) -> Result<Given> {
        let mut given = Given {
            owner: Some(cx.owner().clone()),
            ..Default::default()
        };
        flatten(B::grant(cx)?.node, String::new(), &mut given)?;
        Ok(given)
    }

    /// What one grant gives a host of kind `H`, as its only capability.
    ///
    /// A host uses this for a grant it builds from settings rather than
    /// from a type, such as how a Worker's queue is delivered, and places
    /// the result with [`Given::nest`]. Declares whatever it names on `cx`.
    pub fn grant<H: Host, W>(cx: &Scope, grant: Grant<H, W>) -> Result<Given> {
        let mut given = Given {
            owner: Some(cx.owner().clone()),
            ..Default::default()
        };
        flatten(grant.node, String::new(), &mut given)?;
        Ok(given)
    }

    /// True when nothing is given.
    pub fn is_empty(&self) -> bool {
        self.by_field.is_empty()
    }

    /// True when what is given is one capability rather than fields.
    pub fn is_single(&self) -> bool {
        self.by_field.contains_key("")
    }

    /// Everything given, moved under the field `name`.
    ///
    /// A host uses this to place what it adds beside a handler's bindings
    /// under a name that starts with `@`, such as `@event` for the grant of
    /// what starts its code. [`Grant::field`] refuses such names, so no
    /// binding can take the place or be dropped with it at run time.
    pub fn nest(self, name: &str) -> Result<Given> {
        if name.is_empty() || name.contains('.') {
            return Err(Error::invalid(format!("invalid binding field {name:?}")));
        }
        let under = |path: String| {
            if path.is_empty() {
                name.to_string()
            } else {
                format!("{name}.{path}")
            }
        };
        Ok(Given {
            owner: self.owner,
            by_field: self
                .by_field
                .into_iter()
                .map(|(path, granted)| (under(path), granted))
                .collect(),
            locations: self
                .locations
                .into_iter()
                .map(|(path, caller)| (under(path), caller))
                .collect(),
        })
    }

    /// What both give. A host uses this for a capability that comes with
    /// how its code is started rather than with what its handler holds.
    /// Two capabilities at one path, or a single capability beside fields,
    /// are refused.
    pub fn join(mut self, other: Given) -> Result<Given> {
        if let Some(owner) = &other.owner {
            self.check_owner(owner)?;
            self.owner.get_or_insert_with(|| owner.clone());
        }
        for (path, granted) in other.by_field {
            if self.by_field.insert(path.clone(), granted).is_some() {
                return Err(Error::invalid(format!(
                    "binding field {path:?} is declared twice"
                )));
            }
        }
        self.locations.extend(other.locations);
        spelter_core::check_binding_paths(&self.by_field)?;
        Ok(self)
    }
}

/// The public part of a capability that a host can render at declaration time.
/// A provider that needs outputs or secret values must use [`allowed`] at apply.
pub struct StaticGrant<A> {
    pub capability: String,
    pub allow: Vec<A>,
    pub wiring: serde_json::Value,
}

impl Given {
    /// Tie a static binding to the managed resource fulfilling it. Hosts
    /// that resolve symbolic service names use this to retain field-level
    /// edges in the graph and to schedule the resource before its consumer.
    pub fn target<R: Resource, S>(&mut self, field: &str, handle: &Handle<R, S>) -> Result<()> {
        self.check_owner(&handle.owner)?;
        let grant = self
            .by_field
            .get_mut(field)
            .ok_or_else(|| Error::invalid(format!("no binding at field {field:?}")))?;
        if !grant.on.iter().any(|id| id == handle.key()) {
            grant.on.push(handle.key().into());
        }
        Ok(())
    }

    /// Each field's permission statements as far as the program knows them
    /// before anything is deployed, with each value a deploy supplies
    /// written as what it is declared from, never as a value: an attribute
    /// as `{"$ref": [resource, path...]}`, a named secret as
    /// `{"$secret": NAME}`, a secret the program holds as `{"$secret":
    /// {"held": N}}`, where `N` tells one held value from another in this
    /// run, and text joined from parts as `{"$concat": [...]}`. Two
    /// statements alike here are alike whatever the deploy supplies, and
    /// two that differ are declared from different things.
    ///
    /// A host checks here, while the program runs and so before anything
    /// is written, what it would otherwise refuse only while applying, such
    /// as two variables, two secrets or two namespaces under one name.
    pub fn known_allow(&self) -> BTreeMap<String, Vec<serde_json::Value>> {
        use crate::value::{Later, Pending};
        use serde_json::json;
        fn declared(
            pending: &Pending,
            values: &mut Vec<Arc<spelter_core::Hidden>>,
        ) -> serde_json::Value {
            let address = |pointer: *const ()| pointer as usize;
            pending
                .map_leaves(&mut |leaf| {
                    spelter_core::Tree::<()>::from(match leaf {
                        Later::Ref(reference) => {
                            let mut path = vec![json!(reference.resource)];
                            path.extend(reference.path.iter().map(|step| json!(step)));
                            json!({"$ref": path})
                        }
                        Later::External(external) => {
                            json!({"$external": serde_json::to_value(external).unwrap_or_default()})
                        }
                        Later::Concat(parts) => {
                            json!({"$concat": parts.iter().map(|part|declared(part,values)).collect::<Vec<_>>()})
                        }
                        Later::Call(function, arguments) => json!({"$call": {
                            "function": address(Arc::as_ptr(function).cast()),
                            "args": arguments.iter().map(|part|declared(part,values)).collect::<Vec<_>>(),
                        }}),
                        Later::Shared(shared) => {
                            json!({"$shared": address(Arc::as_ptr(shared).cast())})
                        }
                        Later::Named(reader) => json!({"$secret": reader.name}),
                        Later::Held(held) => {
                            let number = values.iter().position(|known|known==held).unwrap_or_else(|| {
                                values.push(held.clone());
                                values.len()-1
                            });
                            json!({"$secret": {"held": number}})
                        }
                        Later::Failed(_) => serde_json::Value::Null,
                    })
                })
                .as_plain()
                .unwrap_or_default()
        }
        let mut values = Vec::new();
        self.by_field
            .iter()
            .map(|(field, grant)| {
                (
                    field.clone(),
                    grant
                        .allow
                        .iter()
                        .map(|part| declared(part, &mut values))
                        .collect(),
                )
            })
            .collect()
    }

    /// The wiring of every capability, by field, where the program knows
    /// it without a deploy. A host whose wiring follows from types alone,
    /// such as a Worker whose bindings are named after what they reach,
    /// rebuilds it inside the running code from the same declarations
    /// instead of carrying it in the deployment. A wiring that depends on
    /// a deployed resource or a secret fails closed.
    pub fn plain_wiring(&self) -> Result<Wired> {
        self.by_field
            .iter()
            .map(|(field, grant)| {
                let value = grant.wiring.as_plain().ok_or_else(|| {
                    Error::invalid(format!(
                        "the wiring of {field:?} is not known without a deploy"
                    ))
                })?;
                Ok((field.clone(), Data::from(value)))
            })
            .collect()
    }

    /// The fields whose grant or wiring holds a secret, or anything made
    /// from one, in order.
    pub fn secret_fields(&self) -> Vec<&str> {
        self.by_field
            .iter()
            .filter(|(_, grant)| {
                crate::value::holds_secret(&grant.wiring)
                    || grant.allow.iter().any(crate::value::holds_secret)
            })
            .map(|(field, _)| field.as_str())
            .collect()
    }

    /// Lower bindings into a declarative API such as a Kubernetes pod spec.
    /// No callbacks run. References, named secrets and held values fail closed.
    pub fn static_grants<H: Host>(&self) -> Result<BTreeMap<String, StaticGrant<H::Allow>>> {
        self.by_field
            .iter()
            .map(|(field, grant)| {
                let unresolved = || {
                    Error::invalid(format!(
                        "binding {field:?} needs public, static wiring for this host"
                    ))
                };
                let allow = grant
                    .allow
                    .iter()
                    .map(|value| {
                        Ok(serde_json::from_value(
                            value.as_plain().ok_or_else(unresolved)?,
                        )?)
                    })
                    .collect::<Result<_>>()?;
                Ok((
                    field.clone(),
                    StaticGrant {
                        capability: grant.capability.clone(),
                        allow,
                        wiring: grant.wiring.as_plain().ok_or_else(unresolved)?,
                    },
                ))
            })
            .collect()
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
    const DEFAULT_CONTRACT: BindingContract = BindingContract::Label("");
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
    const DEFAULT_CONTRACT: BindingContract = BindingContract::Opaque;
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
    spelter_core::check_binding_paths(&wiring)?;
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
                Part::One(_) => {
                    return Err(Error::invalid(format!("binding collision at {path:?}")));
                }
            }
        }
    }
    let part = match whole {
        Some(data) => Some(PartHandle(Part::One(data))),
        None if root.is_empty() => None,
        None => Some(PartHandle(Part::Many(root))),
    };
    B::CONTRACT.check(part.as_ref().map(|p| &p.0), "")?;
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
    spelter_core::check_binding_paths(given)?;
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
        } else if !matches!(entry.allow, Tree::Null) {
            return Err(Error::invalid(format!(
                "the permissions of binding {field:?} must be a list"
            )));
        }
        wiring.insert(field.clone(), entry.wiring.clone());
    }
    Ok((allow, wiring))
}

/// The bytes of a struct's field list, for the section a WebAssembly
/// build of `#[derive(Bindings)]` records.
#[doc(hidden)]
pub const fn __contract_bytes<const N: usize>(text: &str) -> [u8; N] {
    let bytes = text.as_bytes();
    let mut out = [0u8; N];
    let mut i = 0;
    while i < N {
        out[i] = bytes[i];
        i += 1;
    }
    out
}

/// The public, static shape of a binding, available in both deploy and
/// runtime builds. Hosts can compare the compiled artifact to the planner
/// without starting the application or invoking `grant` in the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum BindingContract {
    /// A named group. Each entry identifies a field, its Rust spelling
    /// and the compiled contract of its type.
    Fields(
        &'static str,
        &'static [(&'static str, &'static str, BindingContract)],
    ),
    /// A custom group that performs its own shape checks.
    Opaque,
    /// Public metadata for a single capability.
    Label(&'static str),
    Number(u64),
    Group(&'static [BindingContract]),
}

impl BindingContract {
    // Check the whole tree before a connector can open its first client.
    fn check(&self, part: Option<&Part>, path: &str) -> Result<()> {
        let join = |field: &str| {
            if path.is_empty() {
                field.to_string()
            } else {
                format!("{path}.{field}")
            }
        };
        match (self, part) {
            (Self::Opaque, _) => Ok(()),
            (Self::Fields(_, _), Some(Part::One(_))) => Err(Error::invalid(format!(
                "expected a group of bindings at `{path}`"
            ))),
            (Self::Fields(_, fields), part) => {
                let supplied = match part {
                    Some(Part::Many(items)) => Some(items),
                    _ => None,
                };
                if let Some(extra) = supplied
                    .into_iter()
                    .flat_map(|m| m.keys())
                    .find(|key| !fields.iter().any(|(name, _, _)| name == key))
                {
                    return Err(Error::invalid(format!(
                        "unexpected binding at `{}`",
                        join(extra)
                    )));
                }
                for (name, _, child) in *fields {
                    child.check(supplied.and_then(|m| m.get(*name)), &join(name))?;
                }
                Ok(())
            }
            (_, Some(Part::One(_))) => Ok(()),
            _ => Err(nothing_wired(path)),
        }
    }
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
/// Put the grant and client constructor in the same implementation. This
/// host supplies a map of settings to each process. Its provider must
/// enforce the requested reads when preparing that map.
///
/// ```
/// use spelter::{Bindings, Grant, Host, Result, Scope, bail};
/// use std::collections::BTreeMap;
///
/// struct Site;
/// impl Host for Site {
///     type Allow = String;
///     type Env = BTreeMap<String, String>;
/// }
///
/// struct Title(String);
///
/// impl Bindings<Site> for Title {
///     type Wiring = String;
///
///     fn grant(_: &Scope) -> Result<Grant<Site, String>> {
///         Ok(Grant::new("Settings.Read", "title").allow("read:title"))
///     }
///
///     async fn connect(key: String, settings: &BTreeMap<String, String>) -> Result<Self> {
///         let Some(value) = settings.get(&key) else {
///             bail!("missing setting {key}");
///         };
///         Ok(Title(value.clone()))
///     }
/// }
///
/// #[derive(Bindings)]
/// struct Page {
///     title: Title,
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not something a `{H}` can be given",
    label = "not a binding a `{H}` can hold",
    note = "every field must be a binding for this kind of function",
    note = "for a struct of bindings, add `#[derive(Bindings)]`",
    note = "a function must be given a handler before it can be declared"
)]
pub trait Bindings<H: Host>: Sized + 'static {
    /// Public description of the wiring expected by this compiled type.
    /// Derive records each field and its nested contract. Custom clients
    /// should identify any settings that affect the interpretation of their
    /// wiring. Never include secret material.
    const CONTRACT: BindingContract = Self::Wiring::DEFAULT_CONTRACT;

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

/// A rule a host puts on what its code may be given, beyond being a
/// binding: for a Cloudflare `Website`, that a release can carry it. The
/// host names the rule with a type, `Rule`, and implements `Keeps<Rule>`
/// for each binding that keeps it; `#[derive(Bindings)]` implements it for
/// a struct whose every field does. A bound `B: Keeps<Rule>` then refuses,
/// at compile time, a struct with a field that breaks the rule, and the
/// compiler names that field.
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not keep the rule `{Rule}`",
    label = "a field that breaks the rule `{Rule}`",
    note = "a struct of bindings keeps a rule when each of its fields does; the rule's documentation says what keeps it"
)]
pub trait Keeps<Rule>: 'static {}

/// That every field of a struct that derives [`Bindings`] is a binding, as
/// the derive writes it. Not for use by hand; a compiler message names it
/// only in the chain that leads to the field that is not one.
///
/// The derive puts what each field must be in this trait's implementation,
/// and the struct's `Bindings` asks only for this. When a field's type does
/// not resolve, such as one behind a feature that is off, the compiler
/// reports that once, here, and the struct's `Bindings` stays whole: its
/// signatures need nothing worked out from the broken field, so no second
/// error points elsewhere.
#[doc(hidden)]
pub trait BindingFields<H: Host>: Sized + 'static {
    const __CONTRACT: BindingContract;
    fn __grant(cx: &Scope) -> Result<Grant<H, Group>>;
    fn __connect<'a>(
        wiring: Group,
        env: &'a H::Env,
    ) -> futures::future::LocalBoxFuture<'a, Result<Self>>;
}

/// Construct an application client from one or more typed bindings. The
/// settings are consumed only when the process starts. The declaration and
/// permission graph remain those of the original fields.
///
/// Use `type Database = Connected<Login>;` to expose only a live client to
/// handlers. See the Postgres and Redis clients in the Links application.
pub trait Connector: Sized + 'static {
    type Client: 'static;
    fn open(self) -> impl Future<Output = Result<Self::Client>>;
}

/// A client connected at runtime. Planning only inspects the fields of
/// `B`. No client constructor runs in the deployer.
pub struct Connected<B: Connector>(B::Client);

impl<B: Connector> Connected<B> {
    /// Take ownership, for example when the client needs a mutable connection.
    pub fn into_inner(self) -> B::Client {
        self.0
    }
}

impl<B: Connector> std::ops::Deref for Connected<B> {
    type Target = B::Client;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<B: Connector> std::ops::DerefMut for Connected<B> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<H: Host, B: Bindings<H> + Connector> Bindings<H> for Connected<B> {
    const CONTRACT: BindingContract = B::CONTRACT;
    type Wiring = B::Wiring;

    fn grant(cx: &Scope) -> Result<Grant<H, Self::Wiring>> {
        B::grant(cx)
    }

    async fn connect(wiring: Self::Wiring, env: &H::Env) -> Result<Self> {
        let settings = B::connect(wiring, env).await?;
        settings.open().await.map(Self)
    }
}

impl<H: Host> Bindings<H> for () {
    const CONTRACT: BindingContract = BindingContract::Fields("()", &[]);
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
            const CONTRACT: BindingContract = BindingContract::Fields("tuple", &[$((stringify!($index), "", $name::CONTRACT)),+]);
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
