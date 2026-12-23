use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

use crate::data::{Data, Hidden};
use crate::document::Inputs;
use crate::error::Result;
use crate::expr::SecretRef;
use crate::naming::{NameOptions, physical_name};
use crate::seal::{Partial, Seal, Sealed, Veil};

/// Public view of one declaration. A provider must not look up credentials or
/// the environment to answer it.
pub struct Inspection<'a> {
    /// Symbolic at declaration. Once resolved, private values are replaced by a
    /// redaction marker.
    pub props: &'a Value,
    /// Canonical physical key, when pinned.
    pub target: Option<&'a str>,
    /// Account, region or cluster, when pinned.
    pub destination: Option<&'a str>,
    /// Some client needs private wiring, such as a Lambda parameter.
    pub private_wiring: bool,
}

/// What a provider adds to the graph and to the approved permissions. Leave
/// `access` unset for unsupported resources. An empty object requests no access
/// beyond the bindings.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Description {
    /// Human-readable name, such as the object kind and namespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Provider-native statements, bindings or exposure. Null counts as
    /// unreported.
    pub access: Option<Value>,
    /// Named content digests. No paths or credentials.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub artifacts: std::collections::BTreeMap<String, String>,
    /// Artifact inputs that still select mutable content. A saved plan requires
    /// them pinned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpinned: Vec<String>,
}

impl Description {
    /// Reports no access beyond the bindings.
    pub fn bindings_only() -> Self {
        Self {
            access: Some(serde_json::json!({})),
            ..Self::default()
        }
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, Debug)]
pub struct Identity<'a> {
    pub stack: &'a str,
    pub stage: &'a str,
    pub id: &'a str,
    /// The same on every call until the resource is replaced.
    pub instance: &'a str,
    /// The ID that generated the physical name, before any renames.
    pub naming_id: Option<&'a str>,
}

impl Identity<'_> {
    /// `{stack}-{id}-{stage}-{suffix}`, the same on every call for one
    /// instance, so a retried create finds what an earlier attempt made.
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
    /// Secrets are fingerprints.
    pub inputs: &'a Inputs<Seal>,
    /// As the provider reported them.
    pub attrs: &'a Value,
}

#[derive(Clone, Copy, Debug)]
pub struct Observe<'a> {
    pub identity: Identity<'a>,
    /// Secrets are fingerprints.
    pub props: &'a Sealed,
    /// Last reported, if ever. They may be stale and are missing after a crash,
    /// so finding the resource must not depend on them.
    pub attrs: Option<&'a Value>,
}

/// What [`Provider::observe`] found. The engine judges it with
/// [`crate::judge`].
#[derive(Clone, Debug)]
pub struct Observed {
    pub attrs: Value,
    pub evidence: crate::Evidence,
    /// What a plan says under a lookup.
    pub notes: Vec<String>,
}

/// History defaults to 100 lines. A live tail without a limit runs until the
/// reader disconnects or every source ends.
#[derive(Clone, Copy, Debug, Default)]
pub struct LogQuery {
    pub since: Option<std::time::SystemTime>,
    pub limit: Option<usize>,
    pub tail: bool,
}

/// The message is the provider's raw output.
#[derive(Clone, Debug)]
pub struct LogLine {
    pub timestamp: std::time::SystemTime,
    /// Stream within the resource, such as a pod and container.
    pub source: Option<String>,
    pub message: String,
}

/// Dropping it must stop the read.
pub type LogStream = std::pin::Pin<Box<dyn futures_core::Stream<Item = Result<LogLine>> + Send>>;

/// One value that differs from the last deploy.
#[derive(Clone, Debug, PartialEq)]
pub struct Difference {
    /// Such as `props.size` or `given.read.allow`.
    pub path: String,
    /// False if the new value is not known yet.
    pub known: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct PlanRequest<'a> {
    /// The declared policy guards destructive in-place updates.
    pub protected: bool,
    /// The plan takes over an object the generation does not hold. Check now
    /// what taking it meets, so a refusal comes before any write.
    pub adopting: bool,
    /// For a create or a replacement, the new instance.
    pub identity: Identity<'a>,
    /// `None` for a create or a replacement.
    pub prior: Option<Prior<'a>>,
    /// Resolved public inputs, with fingerprints for secrets and markers for
    /// unknowns.
    pub inputs: &'a Inputs<Veil>,
    /// What differs from `prior`.
    pub differences: &'a [Difference],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The cloud does not need to be touched.
    None,
    Update,
    /// Create a new object and delete the old one.
    Replace {
        /// Delete the old object first, for objects that cannot exist twice.
        delete_first: bool,
    },
}

#[derive(Clone, Debug)]
pub struct Planned {
    /// Ignored when there is no prior deploy.
    pub effect: Effect,
    /// As far as certain. Unknown parts show as known after deploy, and what
    /// depends on them plans as "may change".
    pub attrs: Partial,
    /// Short sentences a reviewer must know that the props do not show, such as
    /// "its public URL changes; the old one stops working". Ignored when the
    /// change does nothing.
    pub notes: Vec<String>,
    /// What the service deletes because of this write, reported as
    /// [`Provider::contents`] reports a deletion, such as the claims a
    /// StatefulSet scale-down deletes. It counts for every write to an object
    /// already there (an update, an adoption, a resumed create) and for a write
    /// that makes the service act on another object. An object at the
    /// resource's own address means the write deletes the object itself, which
    /// is refused. Ignored for a replacement.
    pub takes: Contents,
}

impl Planned {
    /// With no notes and nothing taken.
    pub fn new(effect: Effect, attrs: Partial) -> Self {
        Planned {
            effect,
            attrs,
            notes: Vec::new(),
            takes: Contents::default(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Apply<'a> {
    /// The fingerprints the engine compared, including keyed secret inputs.
    pub sealed: &'a Inputs<Seal>,
    /// The user allowed taking over an unowned target. Check that it is
    /// unchanged.
    pub adopting: bool,
    /// A write of it began and was never confirmed, or something that it uses was made
    /// again. So it can look right and still need the write.
    pub unfinished: bool,
    /// Guard destructive in-place changes.
    pub protected: bool,
    /// Generated attributes restored for an in-place update.
    pub previous: Option<&'a Data>,
    pub identity: Identity<'a>,
    /// Nothing is unknown here.
    pub inputs: &'a Inputs<Hidden>,
    /// For an update.
    pub prior: Option<Prior<'a>>,
    /// Last reported or observed for this instance, if any.
    pub attrs: Option<&'a Value>,
    /// What the engine found on the object when it decided to write. See
    /// [`crate::may_write`].
    pub expected: Option<&'a crate::Evidence>,
}

/// Why the engine deletes a generation.
///
/// Use it where removing the old object and putting its successor in place are
/// separate calls, for example to keep the old one serving until the new one is
/// ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteReason {
    /// Gone from the program, or its stage destroyed. Nothing takes its place.
    Removed,
    /// A newer generation already exists elsewhere.
    Replaced,
    /// A newer generation will be created in this one's place, and the two
    /// cannot coexist.
    MakingWay,
}

#[derive(Clone, Copy, Debug)]
pub struct Delete<'a> {
    pub reason: DeleteReason,
    pub identity: Identity<'a>,
    /// Secrets are fingerprints.
    pub props: &'a Sealed,
    /// Missing if the create was never confirmed, so deleting must not depend
    /// on them.
    pub attrs: Option<&'a Value>,
    /// What the engine found on the object when it decided to delete it.
    /// See [`crate::may_write`].
    pub expected: Option<&'a crate::Evidence>,
    /// Every object of its circle that the same run deletes, this one too. They
    /// refer to each other until they are gone. Empty outside a circle.
    pub circle: &'a [Identity<'a>],
}

/// What the service deletes along with a generation besides the object itself,
/// as [`Provider::contents`] reports it. A report, never a verdict: the engine
/// decides what a plan may delete.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Contents {
    #[serde(skip)]
    pub recheck: bool,
    /// Every other object the service deletes with it that someone could miss,
    /// each once, such as the contents of a namespace. Leave out what the
    /// service made for the object, such as a deployment's pods. List the
    /// object itself with what it [`loses`](Inside::loses) to have its own loss
    /// decided, such as a volume whose reclaim policy deletes its storage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<Inside>,
    /// What the provider could not look into. Whatever is there goes too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unseen: Vec<Unseen>,
    /// What the provider could not look into and leaves in place: it deletes
    /// the object and `objects` so that nothing unseen follows. Needs no
    /// consent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spared: Vec<Unseen>,
    /// Objects the deletion waits for, such as a volume a claim still uses. A
    /// plan that does not delete them is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<Inside>,
    /// Controllers that act on the object as it goes, each as a noun:
    /// "finalizer example.org/drop". The plan names each and says that what it
    /// does is not shown. Controllers on an object that goes with this one
    /// belong in its [`Inside::acts`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acts: Vec<String>,
}

impl Contents {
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
    /// Exactly as its own provider's `physical_key` gives it.
    pub address: String,
    /// As its own provider's `destination` gives it. `None` for the destination
    /// of the deleted object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    /// The data lost when it goes, in words that finish "and ...": "the data in
    /// it". A loss is refused unless a deletion or update that takes the object
    /// carries the program's consent. Put it only on the object that holds the
    /// data: the volume, not the claim bound to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loses: Option<String>,
    /// It goes only when each of these goes too, by address at its own
    /// destination, as with several owners. Empty for an object that goes
    /// regardless, such as namespace contents. One of these whose own deletion
    /// does not report this object lets it go, so the engine deletes that one
    /// first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<String>,
    /// As a person reads it, such as `core/Secret`. A plan counts many of one
    /// kind instead of naming each.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Who else holds it, in words that finish "it is held by ...": "stack
    /// shop, stage prod". A plan never deletes what another stack holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// Controllers that act on it as it goes, as in [`Contents::acts`]. Unless
    /// the plan deletes this object itself, they need the program's consent on
    /// a deletion that takes it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acts: Vec<String>,
}

impl Inside {
    /// At the destination of what it goes with, holding nothing of its own and
    /// going regardless.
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

/// Something a provider could not look into. `what` must read the same on every
/// read, so that a saved plan and the check before deletion compare it. `why`
/// may change.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Unseen {
    /// A noun: "the Secrets in namespace shop".
    pub what: String,
    /// A few words: "this identity may not list them".
    pub why: String,
}

impl Unseen {
    /// What the controller `act` does when the object at `address` goes, in the
    /// words a plan uses for an [`Inside::acts`].
    pub fn acting(act: &str, address: &str) -> Self {
        Unseen {
            what: format!("what the controller of {act} does when {address} goes"),
            why: "a controller acts on the object as it goes, and no plan can see what that does"
                .into(),
        }
    }
}

/// What somebody added to an object, or changed on it, outside Spelter, and
/// Spelter leaves as it is. A plan and a drift check name it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByHand {
    Found {
        /// A sentence: "The policy admin is attached to role shop-api."
        what: String,
        /// The command that undoes it.
        undo: String,
        /// The service does not delete the object while it is there, so a plan
        /// that deletes the object is refused.
        blocks: bool,
    },
    /// The provider could not look.
    Unseen(Unseen),
}

/// When a provider checks a confirmed object for changes.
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
/// Every method must be safe to call again after a failure or a lost answer.
/// The engine retries a call that fails with
/// [`ErrorKind::NotReady`](crate::ErrorKind::NotReady).
pub trait Provider: Send + Sync + 'static {
    /// Deterministic and free of side effects. Must handle symbolic references.
    fn describe(&self, _request: &Inspection<'_>) -> Description {
        Description::default()
    }

    fn observation(&self) -> Observation {
        Observation::OnChange
    }

    /// Whether Spelter may recreate a confirmed object that went missing.
    /// Return false for generated credentials or data that needs restore or
    /// rotation.
    fn recreate_missing(&self) -> bool {
        !self.generates_secrets()
    }

    /// Public identity of the real destination, independent of aliases.
    fn destination(&self) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async { Ok(None) })
    }

    /// Every visible object in the provider's scope. Empty without a native
    /// listing API.
    fn list(&self) -> BoxFuture<'_, Result<Vec<Value>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// `None` for unsupported resources. Opening the stream must do nothing
    /// until the first poll.
    fn logs(&self, _target: Observe<'_>, _query: LogQuery) -> Result<Option<LogStream>> {
        Ok(None)
    }

    /// Whether this type returns private attributes, which need encrypted
    /// state. True even for optional secrets and those first known at apply.
    fn generates_secrets(&self) -> bool {
        false
    }
    /// Increment to reapply each resource once after a provider change.
    fn version(&self) -> u32 {
        0
    }

    /// What this version writes when it updates an object that version `from`
    /// recorded, for the plan to say. Without it the plan says only that the
    /// update brings the object to this version.
    fn upgrade(&self, _from: u32) -> Option<String> {
        None
    }

    /// Attributes that can be reserved without side effects. They must stay
    /// equal while a binding cycle is reconciled.
    fn stable_identity(&self, _identity: Identity<'_>) -> Option<Value> {
        None
    }

    /// The physical object these inputs address. Two generations with equal
    /// keys cannot coexist. Override it where users choose names. It is public
    /// in plans, so include no credentials or fingerprints.
    fn physical_key(&self, identity: Identity<'_>, _props: &Sealed) -> Result<String> {
        Ok(identity.instance.to_owned())
    }

    /// Whether the cloud ties a `by` that uses one of these to the object that is
    /// there when the `by` is written, and not to its name. It then refuses the `by`
    /// before there is one, so [`Provider::stand_in`] puts something there. And when
    /// one is made again, the `by` is written again.
    fn ties(&self, _by: &str) -> bool {
        false
    }

    /// Put something empty in the place of an object that others name before it is
    /// written. Never touch one that is there, and refuse it when somebody else has it.
    fn stand_in<'a>(
        &'a self,
        _identity: Identity<'a>,
        _props: &'a Sealed,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// What no two resources of a program may both hold. Override it where an
    /// update changes a name that stays unique, so [`Provider::physical_key`]
    /// leaves it out.
    fn claim(&self, identity: Identity<'_>, props: &Sealed) -> Result<String> {
        self.physical_key(identity, props)
    }

    /// What deleting this generation destroys of its own, in words that finish
    /// "this also deletes ...": "every message in it not yet delivered". Answer
    /// from the props alone.
    ///
    /// The plan prints it and refuses nothing for it. A loss the plan must
    /// refuse without consent goes in [`Contents::objects`] as the
    /// [`Inside::loses`] of the object that holds the data.
    fn holds(&self, _identity: Identity<'_>, _props: &Sealed) -> Result<Option<String>> {
        Ok(None)
    }

    /// Whether each object at `addresses`, at this destination, is still there,
    /// in order. One being deleted counts as gone. The default answers present
    /// for each, which refuses the deletion.
    fn exists<'a>(
        &'a self,
        _destination: Option<&'a str>,
        addresses: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<bool>>> {
        Box::pin(async move { Ok(vec![true; addresses.len()]) })
    }

    /// What else the service deletes with this generation: objects that go with
    /// it, what could not be looked into, and what the deletion waits for.
    ///
    /// Asked while planning and again just before deletion, for every deletion
    /// of a plan at once. Read, never write, never refuse. A read that failed
    /// for a while is an error, not something unseen.
    fn contents<'a>(&'a self, _request: Delete<'a>) -> BoxFuture<'a, Result<Contents>> {
        Box::pin(async { Ok(Contents::default()) })
    }

    /// What somebody added to this generation's object or changed on it by hand
    /// that no deploy puts right. `ours` holds the address of every object of
    /// the stage that state records. A plan asks it for each object already
    /// there, so read little, and answer nothing for an object that is missing
    /// or someone else's.
    fn by_hand<'a>(
        &'a self,
        _request: Observe<'a>,
        _ours: &'a std::collections::BTreeSet<String>,
    ) -> BoxFuture<'a, Result<Vec<ByHand>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Find the object from its identity and props.
    fn observe<'a>(&'a self, request: Observe<'a>) -> BoxFuture<'a, Result<Option<Observed>>>;

    fn plan<'a>(&'a self, request: PlanRequest<'a>) -> BoxFuture<'a, Result<Planned>>;

    /// Make the cloud match the inputs, whatever is there, and report the
    /// attributes.
    fn apply<'a>(&'a self, request: Apply<'a>) -> BoxFuture<'a, Result<Data>>;

    /// One line for whoever deployed, once the object is written: `before` are the
    /// attributes it had, if it was there, and `now` those it has.
    fn tell(&self, _before: Option<&Value>, _now: &Value) -> Option<String> {
        None
    }

    /// An object already gone is a success, as is failing with
    /// [`ErrorKind::NotFound`](crate::ErrorKind::NotFound).
    fn delete<'a>(&'a self, request: Delete<'a>) -> BoxFuture<'a, Result<()>>;
}

/// What the engine asks the program while it works.
pub trait Program: Send + Sync {
    /// Whether an action's last output is still usable, for example after its
    /// build directory was removed.
    fn action_valid(&self, _id: &str, _result: &Value) -> Result<bool> {
        Ok(true)
    }

    /// Runs an action during apply, with fully resolved input.
    fn action<'a>(&'a self, id: &'a str, _input: Data) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            Err(crate::Error::invalid(format!(
                "the program has no action {id}"
            )))
        })
    }

    /// Must give the same result for the same arguments: state stores the
    /// result, never the function.
    fn call<'a>(&'a self, closure: u32, args: Vec<Data>) -> BoxFuture<'a, Result<Data>>;

    /// Public guidance for a named secret. Never include the reader's error,
    /// which can contain private material.
    fn secret_help(&self, _name: &str) -> Option<String> {
        None
    }

    /// The engine discards reader errors and reports the name and public
    /// guidance instead.
    fn secret<'a>(&'a self, secret: &'a SecretRef) -> BoxFuture<'a, Result<Hidden>>;
}
