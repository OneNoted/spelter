//! What the engine asks of a provider, and of the program.
//!
//! These are contracts, kept apart from the engine that calls them: a
//! program built to run as a function knows them and does not carry the
//! engine.
//!
//! Everything here is data in and data out, so a provider or a program in
//! another language can answer the same questions over a wire.

use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

use crate::data::{Data, Hidden};
use crate::document::Inputs;
use crate::error::Result;
use crate::expr::SecretRef;
use crate::naming::{NameOptions, physical_name};
use crate::seal::{Partial, Seal, Sealed, Veil};

/// Public projection of one declaration. The graph contains symbolic expressions.
/// At review and dispatch, the target and inputs have been resolved. A provider
/// must never look up credentials or the environment to answer this query.
pub struct Inspection<'a> {
    /// Symbolic properties during declaration. Resolved inputs have private
    /// values replaced by a redaction marker before inspection.
    pub props: &'a Value,
    /// Canonical physical key, when pinned.
    pub target: Option<&'a str>,
    /// Account, region or cluster, when pinned.
    pub destination: Option<&'a str>,
    /// At least one client needs private wiring (e.g. a Lambda parameter).
    pub private_wiring: bool,
}

/// A provider's contribution to the graph and to the approved permission set.
/// Leave access unspecified for unsupported resources. An explicit empty object
/// means the provider requests no additional runtime access for this kind.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Description {
    /// Human-readable name, such as the object kind and namespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Provider-native statements, bindings or exposure, alongside the
    /// framework's explicit grants. Null is treated as unreported.
    pub access: Option<Value>,
    /// Named content digests. Paths and credentials do not belong here.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub artifacts: std::collections::BTreeMap<String, String>,
    /// Artifact inputs that still select mutable content. Ordinary planning
    /// permits these, but a saved approval requires a pinned artifact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpinned: Vec<String>,
}

impl Description {
    /// Explicitly report no provider-specific access beyond the bindings.
    pub fn bindings_only() -> Self {
        Self {
            access: Some(serde_json::json!({})),
            ..Self::default()
        }
    }
}

/// A future an object-safe trait can return.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Which instance of which resource a request is about.
#[derive(Clone, Copy, Debug)]
pub struct Identity<'a> {
    /// The name of the stack.
    pub stack: &'a str,
    /// The stage.
    pub stage: &'a str,
    /// The resource's ID.
    pub id: &'a str,
    /// Identifies the instance. It is the same on every call until the
    /// resource is replaced, and the replacement gets a new one.
    pub instance: &'a str,
    /// ID that generated this object's physical name before any logical moves.
    pub naming_id: Option<&'a str>,
}

impl Identity<'_> {
    /// A name for the cloud object: `{stack}-{id}-{stage}-{suffix}`. It is
    /// the same on every call for one instance, so a retried create finds
    /// what an earlier attempt made.
    pub fn physical_name(&self) -> String {
        self.physical_name_with(&NameOptions::default())
    }

    /// [`Identity::physical_name`] shaped for a service's naming rules.
    pub fn physical_name_with(&self, options: &NameOptions) -> String {
        physical_name(
            self.stack,
            self.stage,
            self.naming_id.unwrap_or(self.id),
            self.instance,
            options,
        )
    }
}

/// The last confirmed deploy of a resource.
#[derive(Clone, Copy, Debug)]
pub struct Prior<'a> {
    /// The inputs it was deployed with. Secrets are fingerprints.
    pub inputs: &'a Inputs<Seal>,
    /// The attributes the provider reported.
    pub attrs: &'a Value,
}

/// Find a resource in the cloud.
#[derive(Clone, Copy, Debug)]
pub struct Observe<'a> {
    /// Which resource.
    pub identity: Identity<'a>,
    /// Its props, with secrets as fingerprints.
    pub props: &'a Sealed,
    /// The attributes last reported for it, if any were. They may be out
    /// of date, and they are missing after a crash. Finding the resource
    /// must not depend on them.
    pub attrs: Option<&'a Value>,
}

/// What [`Provider::observe`] found.
#[derive(Clone, Debug)]
pub struct Observed {
    /// The resource's attributes as they are now.
    pub attrs: Value,
    /// Who holds it, as far as the object itself says.
    pub holder: Holder,
}

impl Observed {
    /// An object the requested generation holds.
    pub fn ours(attrs: Value) -> Self {
        Self {
            attrs,
            holder: Holder::Ours,
        }
    }

    /// An object nobody Spelter knows of holds.
    pub fn foreign(attrs: Value) -> Self {
        Self {
            attrs,
            holder: Holder::Foreign,
        }
    }

    /// Whether the requested generation holds it.
    pub fn is_ours(&self) -> bool {
        self.holder == Holder::Ours
    }
}

/// Who holds an object that a provider found, as far as the object says.
///
/// A provider reports what it can read from the object. The engine, which
/// has the state rows, decides the rest: whether another generation belongs
/// to another resource of the stage, or to none, so that this stack let the
/// object go. A provider that can only tell "mine or not" answers
/// [`Holder::Ours`] or [`Holder::Foreign`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holder {
    /// The generation the request named.
    Ours,
    /// Another generation of this stack and stage, by its instance, with
    /// evidence the provider trusts that Spelter wrote it: a mark that a
    /// person can copy onto another object is not enough.
    Generation(String),
    /// Nobody Spelter knows of: made by hand, by another tool, or carrying
    /// marks the provider cannot verify. Adoption takes it over.
    Foreign,
    /// Someone who must not be displaced, with adoption or without, such
    /// as another stack's live object. The words finish "it is held by
    /// ...": "stack shop, stage prod".
    Claimed(String),
}

/// A request for recent application logs or an ongoing stream. History
/// defaults to 100 lines. A live tail without an explicit limit runs until
/// the reader disconnects or all sources finish.
#[derive(Clone, Copy, Debug, Default)]
pub struct LogQuery {
    pub since: Option<std::time::SystemTime>,
    pub limit: Option<usize>,
    pub tail: bool,
}

/// One application message. The message is the provider's raw log output.
#[derive(Clone, Debug)]
pub struct LogLine {
    pub timestamp: std::time::SystemTime,
    /// Optional stream identity within the resource, such as a pod and container.
    pub source: Option<String>,
    pub message: String,
}

/// A provider's lazy log source. Dropping it must stop the read.
pub type LogStream = std::pin::Pin<Box<dyn futures_core::Stream<Item = Result<LogLine>> + Send>>;

/// One value that differs from the last deploy.
#[derive(Clone, Debug, PartialEq)]
pub struct Difference {
    /// Where the value is: `props.size`, `given.read.allow`.
    pub path: String,
    /// False if the new value is not known yet, so it may or may not differ.
    pub known: bool,
}

/// Ask what applying new inputs would do.
#[derive(Clone, Copy, Debug)]
pub struct PlanRequest<'a> {
    /// Whether the declared policy guards destructive in-place updates.
    pub protected: bool,
    /// The plan takes over an existing object that the request's
    /// generation does not hold. A provider checks now what taking it will
    /// meet, so that a refusal comes before anything is written.
    pub adopting: bool,
    /// Which resource. For a create or a replacement, the new instance.
    pub identity: Identity<'a>,
    /// The last confirmed deploy. `None` when the resource is being
    /// created or replaced.
    pub prior: Option<Prior<'a>>,
    /// Resolved public inputs, fingerprints for secrets and unknown markers.
    pub inputs: &'a Inputs<Veil>,
    /// What differs from `prior`.
    pub differences: &'a [Difference],
}

/// What new inputs do to a deployed resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The cloud does not need to be touched.
    None,
    /// Update the resource in place.
    Update,
    /// Create a new resource and delete the old one.
    Replace {
        /// Delete the old resource before creating the new one, for
        /// resources that cannot exist twice.
        delete_first: bool,
    },
}

/// What [`Provider::plan`] answers.
#[derive(Clone, Debug)]
pub struct Planned {
    /// What the new inputs do. Ignored when there is no prior deploy.
    pub effect: Effect,
    /// What the attributes will be afterwards, as far as that is certain.
    /// Whatever is left unknown is shown as known after the deploy, and
    /// whatever depends on it is planned as "may change".
    pub attrs: Partial,
    /// What a reviewer must know about this change that the differing
    /// props do not show, each a short sentence: "its public URL changes;
    /// the old one stops working". The plan prints each under the change.
    /// Ignored when the change turns out to do nothing.
    pub notes: Vec<String>,
    /// What the service deletes because of this write, as
    /// [`Provider::contents`] reports it for a deletion: the claims a
    /// StatefulSet's scale-down deletes, and their volumes, or the runs a
    /// shorter history keeps no more. It counts for every write that lands
    /// on an object already there: an update, an adoption, and a create
    /// that resumes one an interrupted deploy made, and for a write that
    /// makes the service act on another object, such as an autoscaler's
    /// bound on what it scales. The engine decides from it as it does for
    /// a deletion, with the program's current word on the resource. An
    /// object at the resource's own address means the write makes the
    /// service delete the object itself, which the plan keeps, and is
    /// refused. Ignored for a replacement.
    pub takes: Contents,
}

impl Planned {
    /// A forecast with nothing to note and nothing taken.
    pub fn new(effect: Effect, attrs: Partial) -> Self {
        Planned {
            effect,
            attrs,
            notes: Vec::new(),
            takes: Contents::default(),
        }
    }
}

/// Make a resource match its inputs.
#[derive(Clone, Copy, Debug)]
pub struct Apply<'a> {
    /// Fingerprints the engine compared, including keyed secret inputs.
    pub sealed: &'a Inputs<Seal>,
    /// The engine observed an unowned target and the user explicitly
    /// allowed taking it over. Check that the observed object is unchanged.
    pub adopting: bool,
    /// Allow the provider to guard destructive in-place changes.
    pub protected: bool,
    /// Previously generated attributes restored during an in-place update.
    pub previous: Option<&'a Data>,
    /// Which resource.
    pub identity: Identity<'a>,
    /// What it should have. Nothing is unknown here.
    pub inputs: &'a Inputs<Hidden>,
    /// The last confirmed deploy, when this is an update.
    pub prior: Option<Prior<'a>>,
    /// The attributes last reported or observed for this instance, if any.
    pub attrs: Option<&'a Value>,
}

/// Why the engine deletes one generation of a resource.
///
/// A provider needs this where taking the old object away and putting the
/// new one in its place are not the same call, for example to keep the old
/// one serving until its successor is ready. It must not guess it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteReason {
    /// The resource is gone from the program, or its stage is destroyed.
    /// Nothing takes its place.
    Removed,
    /// A newer generation of the same resource already exists elsewhere.
    Replaced,
    /// A newer generation is about to be created in this one's place. It
    /// could not exist beside this one, so this one goes first.
    MakingWay,
}

/// Delete a resource.
#[derive(Clone, Copy, Debug)]
pub struct Delete<'a> {
    /// Why it is deleted.
    pub reason: DeleteReason,
    /// Which resource.
    pub identity: Identity<'a>,
    /// The props it was deployed with, with secrets as fingerprints.
    pub props: &'a Sealed,
    /// The attributes last reported for it. Missing if the create was
    /// never confirmed, so deleting must not depend on them.
    pub attrs: Option<&'a Value>,
}

/// What the service deletes along with a generation, besides the object
/// itself, as its provider found it: [`Provider::contents`] answers it.
///
/// A report, never a verdict: the engine decides from it, and from what
/// the plan keeps, whether a plan may delete the generation and what the
/// plan says under it.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Contents {
    #[serde(skip)]
    pub recheck: bool,
    /// Every other object that the service deletes along with it and that
    /// someone could miss, such as what is in a namespace, each once.
    /// Leave out what the service made for the object by itself and nobody
    /// would miss, such as the pods of a deployment. The object itself may
    /// be here too, with what it [`loses`](Inside::loses), so that its own
    /// loss is decided like any other: a volume whose reclaim policy
    /// deletes its storage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<Inside>,
    /// What the provider could not look into. Whatever is there goes too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unseen: Vec<Unseen>,
    /// What the provider could not look into and leaves where it is: it
    /// deletes the object, and each of `objects`, so that nothing it could
    /// not see follows. The plan says so, and nothing here needs the
    /// program's word.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spared: Vec<Unseen>,
    /// Objects the deletion waits for: the service deletes the object only
    /// once each of these is gone, such as a volume that a claim still
    /// uses. A plan that does not delete one of them would wait for ever,
    /// and is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<Inside>,
    /// Controllers that act on the object itself as it goes, which the
    /// provider can name and not look into, each as a noun: "finalizer
    /// example.org/drop". The plan says each under the deletion, and that
    /// what it does is not shown; it needs no word, since the program
    /// declares the object and removes it. What acts on an object that
    /// goes along with this one is in that object's [`Inside::acts`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acts: Vec<String>,
}

impl Contents {
    /// Nothing goes, nothing could not be looked into, nothing is waited
    /// for and nothing acts.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
            && self.unseen.is_empty()
            && self.spared.is_empty()
            && self.waits.is_empty()
            && self.acts.is_empty()
    }
}

/// An object deleted along with another.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Inside {
    /// Its physical address, exactly as its own provider's `physical_key`
    /// gives it. The engine matches it with what the stack declares and
    /// keeps.
    pub address: String,
    /// The destination of that address, as its own provider's
    /// `destination` gives it, when it is not the destination of the
    /// object deleted. `None` for the same destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    /// The data that is lost when it goes, in a few words that finish
    /// "and ...": "the data in it". This is where a loss is decided: an
    /// object that says one is refused unless a deletion or an update that
    /// takes it carries the program's word. Put the loss on the object
    /// that holds the data, and only there: a volume whose reclaim policy
    /// deletes it says it, and the claim bound to it, which holds nothing
    /// of its own, does not. Keep it narrow, or the word is said by habit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loses: Option<String>,
    /// It goes only if each of these goes too, by address at its own
    /// destination: an object with several owners goes when the last one
    /// goes. The engine decides from the plan whether they all go. Empty
    /// for an object that goes whatever else stays, such as what is in a
    /// namespace. One of these whose own deletion does not report this
    /// object lets it go rather than take it, so the engine deletes that
    /// one first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<String>,
    /// What kind of object it is, as a person reads it: `core/Secret`. A
    /// plan counts many of one kind rather than name each in its text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Who else holds it, as far as the object says, in words that finish
    /// "it is held by ...": "stack shop, stage prod". A plan never deletes
    /// what another stack holds, with the program's word or without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// Controllers that act on it as it goes, as [`Contents::acts`] names
    /// them. When the plan deletes the object itself, its own deletion
    /// says them. Otherwise they could not be looked into, and need the
    /// program's word on a deletion that takes the object.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acts: Vec<String>,
}

impl Inside {
    /// An object at `address`, at the destination of what it goes with,
    /// that holds nothing of its own and goes whatever else stays.
    pub fn at(address: impl Into<String>) -> Self {
        Inside {
            address: address.into(),
            destination: None,
            loses: None,
            with: Vec::new(),
            kind: None,
            held: None,
            acts: Vec::new(),
        }
    }
}

/// Something a provider could not look into while finding what goes with
/// a deletion.
///
/// `what` is its identity: the same words on every read for the same
/// thing, never an error message, so that a saved plan and the check just
/// before a deletion compare it. `why` may change from read to read.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Unseen {
    /// What could not be looked into, as a noun: "the Secrets in namespace
    /// shop", "the API group metrics.example/v1".
    pub what: String,
    /// Why, in a few words: "this identity may not list them", "its API
    /// service is not available".
    pub why: String,
}

impl Unseen {
    /// What the controller named `act` does when the object at `address`
    /// goes, which could not be looked into: the words a plan says for an
    /// [`Inside::acts`], and that a provider says for one it does not name.
    pub fn acting(act: &str, address: &str) -> Self {
        Unseen {
            what: format!("what the controller of {act} does when {address} goes"),
            why: "a controller acts on the object as it goes, and no plan can see what that does"
                .into(),
        }
    }
}

/// A schema upgrade sees only the recorded properties. Identity, ownership,
/// credentials and private attributes are outside the migration API.
pub struct Upgrade<'a> {
    pub from: u32,
    pub props: &'a mut Sealed,
    pub links: &'a mut [crate::InputLink],
}

impl Upgrade<'_> {
    /// Move a top-level property, preserving fingerprints and dependency links.
    /// Missing fields are ignored. Refuse to overwrite an existing value.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let crate::Tree::Map(props) = self.props else {
            return Err(crate::Error::invalid("expected resource properties"));
        };
        if !props.contains_key(from) || from == to {
            return Ok(());
        }
        if props.contains_key(to) {
            return Err(crate::Error::conflict(format!(
                "cannot migrate {from:?} over existing property {to:?}"
            )));
        }
        let field = props.remove(from).unwrap();
        props.insert(to.into(), field);
        let path = |name: &str| format!("/props/{}", name.replace('~', "~0").replace('/', "~1"));
        let prefix = path(from);
        for link in &mut *self.links {
            if let Some(tail) = link.pointer.strip_prefix(&prefix)
                && (tail.is_empty() || tail.starts_with('/'))
            {
                link.pointer = format!("{}{tail}", path(to));
            }
        }
        Ok(())
    }
}

/// When a provider checks for changes to a confirmed object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Observation {
    /// Observe before changes, on drift checks and during a forced review.
    #[default]
    OnChange,
    /// Also observe ordinary plans with unchanged inputs.
    Always,
    /// The state record is the whole resource. There is no remote object.
    StateOnly,
}

/// Manages one kind of resource.
///
/// Every method must be safe to call again after it failed or its answer
/// was lost. The engine retries a call that fails with
/// [`ErrorKind::NotReady`](crate::ErrorKind::NotReady).
pub trait Provider: Send + Sync + 'static {
    /// Report the access this provider requests and any immutable artifacts.
    /// Must be deterministic, side-effect free and handle symbolic references.
    fn describe(&self, _request: &Inspection<'_>) -> Description {
        Description::default()
    }

    /// Choose how to observe the public metadata of a confirmed object.
    fn observation(&self) -> Observation {
        Observation::OnChange
    }

    /// May Spelter recreate a previously confirmed but now missing object?
    /// Return false for generated credentials or data that requires restore
    /// or rotation. This is separate from resuming an unconfirmed create.
    fn recreate_missing(&self) -> bool {
        !self.generates_secrets()
    }

    /// Public identity of the actual provider destination, independent of aliases.
    fn destination(&self) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async { Ok(None) })
    }

    /// Enumerate all visible objects in the provider's ambient scope.
    /// Providers without a native listing API return an empty list.
    fn list(&self) -> BoxFuture<'_, Result<Vec<Value>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Return a lazy stream for this target, or None for unsupported resources.
    /// Opening a stream must have no effects until the first poll.
    fn logs(&self, _target: Observe<'_>, _query: LogQuery) -> Result<Option<LogStream>> {
        Ok(None)
    }

    /// Whether this type returns private attributes requiring encrypted state.
    /// Must be true even for optional secrets and those first known at apply.
    /// The engine cannot infer private data from an unknown forecast.
    fn generates_secrets(&self) -> bool {
        false
    }
    /// Previously used type names that this provider can still reconcile.
    fn aliases(&self) -> &'static [&'static str] {
        &[]
    }
    /// Increment to reapply a resource once after a provider change.
    fn version(&self) -> u32 {
        0
    }

    /// Transform an older record without performing provider effects.
    fn upgrade(&self, _record: Upgrade<'_>) -> Result<()> {
        Ok(())
    }

    /// Attributes that can be reserved without any side effects. These
    /// must remain equal when a binding cycle is reconciled.
    fn stable_identity(&self, _identity: Identity<'_>) -> Option<Value> {
        None
    }

    /// Which physical object would these inputs address? Two generations
    /// of the same logical resource with equal keys cannot coexist.
    /// Override this for providers whose names can be chosen by the user.
    /// This address is public in plans. Do not include credentials or secret fingerprints.
    fn physical_key(&self, identity: Identity<'_>, _props: &Sealed) -> Result<String> {
        Ok(identity.instance.to_owned())
    }

    /// What deleting this generation destroys of its own, in a few words
    /// that finish "this also deletes ...": "every message in it not yet
    /// delivered". `None` for an object that holds nothing of its own.
    /// Answer from the props alone.
    ///
    /// This is said, never decided: the plan prints it under the deletion
    /// and refuses nothing for it, since the program removes the object.
    /// What protects an object's own data is its removal policy: retain a
    /// kind that holds data by default. A loss the plan must refuse
    /// without the program's word goes in [`Contents::objects`], as the
    /// [`Inside::loses`] of the object that holds the data, the object
    /// itself included.
    fn holds(&self, _identity: Identity<'_>, _props: &Sealed) -> Result<Option<String>> {
        Ok(None)
    }

    /// Whether each object at `addresses`, at this provider's destination,
    /// is still there, in order: objects this provider reported going
    /// with one of its deletions. A plan showed them going, and a deletion
    /// asked again no longer takes them; that may only mean they are gone
    /// already. One being deleted already is gone. The default answers
    /// that each is there, so that the deletion is refused.
    fn exists<'a>(
        &'a self,
        _destination: Option<&'a str>,
        addresses: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<bool>>> {
        Box::pin(async move { Ok(vec![true; addresses.len()]) })
    }

    /// What else the service deletes along with this generation, deleted
    /// for the reason the request gives: the other objects that go with
    /// it, what the provider could not look into, and what the deletion
    /// waits for. The reason is information only: a provider that deletes
    /// differently by it, such as one that hands a workload over to its
    /// replacement, says what that deletion takes.
    ///
    /// The engine asks while planning, for a generation the plan deletes
    /// and for one whose removal the plan changes, and again just before
    /// it deletes one. It asks for every deletion of a plan at once, so a
    /// provider can serve several from one read. Read the service; never
    /// write. Report, never refuse: the engine decides what a plan may
    /// delete. A read that failed for a while, rather than one the service
    /// refuses, is an error, not something unseen.
    fn contents<'a>(&'a self, _request: Delete<'a>) -> BoxFuture<'a, Result<Contents>> {
        Box::pin(async { Ok(Contents::default()) })
    }

    /// Look for the resource in the cloud, from its identity and props.
    fn observe<'a>(&'a self, request: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>>;

    /// Say what applying new inputs would do, without doing it.
    fn plan<'a>(&'a self, request: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>>;

    /// Make the cloud match the inputs, whatever is there now, and report
    /// the attributes.
    fn apply<'a>(&'a self, request: Apply<'a>) -> BoxFuture<'a, Result<Data>>;

    /// Delete the resource. One that is already gone is a success, and so
    /// is failing with [`ErrorKind::NotFound`](crate::ErrorKind::NotFound).
    fn delete<'a>(&'a self, request: Delete<'a>) -> BoxFuture<'a, Result<()>>;
}

/// What the engine asks the program while it works.
///
/// A program in Rust answers with function calls. A program in another
/// language answers over a wire.
pub trait Program: Send + Sync {
    /// Check whether an action's last output is still usable, for example
    /// after a build directory was removed.
    fn action_valid(&self, _id: &str, _result: &Value) -> Result<bool> {
        Ok(true)
    }

    /// Execute an action during apply. The input is fully resolved.
    fn action<'a>(&'a self, id: &'a str, _input: Data) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            Err(crate::Error::invalid(format!(
                "the program has no action {id}"
            )))
        })
    }

    /// Apply one of the program's functions. The same arguments must give
    /// the same result: state stores the result, never the function.
    fn call<'a>(&'a self, closure: u32, args: Vec<Data>) -> BoxFuture<'a, Result<Data>>;

    /// Public remediation for a named input. Never pass the error from
    /// the secret reader through here. It can contain private material.
    fn secret_help(&self, _name: &str) -> Option<String> {
        None
    }

    /// The value of a secret the document names. The engine discards
    /// reader errors and reports the name and public guidance instead.
    fn secret<'a>(&'a self, secret: &'a SecretRef) -> BoxFuture<'a, Result<Hidden>>;
}
