use std::collections::BTreeSet;
use std::future::Future;
use std::marker::PhantomData;

use serde::Serialize;
use spelter_core::{DeleteReason, Effect, Hidden, Identity, Opaque, Partial, Result, Tree};

use crate::resource::{Attrs, Resource};
use crate::value::Output;

/// Public attributes for observation, planning and deletion.
/// [`attrs`](crate::attrs) generates a public type when the attributes hold
/// secret fields; otherwise this is the attribute type itself.
pub type PublicAttrs<R> = <<R as Resource>::Attrs as Attrs>::Public;

/// The last confirmed deploy. Planning sees only public attributes. An update
/// also gets the authenticated private attributes.
pub struct Prior<'a, R: Resource, A = <R as Resource>::Attrs> {
    pub props: &'a R::Props,
    pub attrs: &'a A,
    #[doc = "The last confirmed grants expose public values but keep secrets sealed, even during apply."]
    pub given: Grants<'a, spelter_core::Seal>,
}

impl<R: Resource, A> Clone for Prior<'_, R, A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R: Resource, A> Copy for Prior<'_, R, A> {}

/// Which props differ from the last deploy.
#[derive(Clone, Debug, Default)]
pub struct Changes {
    pub(crate) changed: BTreeSet<String>,
    pub(crate) unknown: BTreeSet<String>,
    pub(crate) given: bool,
    everything: bool,
}

impl Changes {
    pub(crate) fn everything() -> Self {
        Changes {
            everything: true,
            ..Changes::default()
        }
    }

    /// A changed secret counts. Everything differs on a create.
    pub fn prop(&self, name: &str) -> bool {
        self.everything || self.changed.contains(name)
    }

    /// True if the new value is not known yet, so it may differ.
    pub fn unknown(&self, name: &str) -> bool {
        self.unknown.contains(name)
    }

    /// True if what the resource's code is given differs.
    pub fn given(&self) -> bool {
        self.everything || self.given
    }
}

pub struct Observe<'a, R: Resource> {
    pub identity: Identity<'a>,
    pub props: &'a R::Props,
    /// Last reported, if ever. They may be stale and are missing after a crash,
    /// so finding the resource must not depend on them.
    pub attrs: Option<&'a PublicAttrs<R>>,
}

/// What [`Provider::observe`] found: the attributes and the evidence about who
/// holds the object. Report facts only. The engine decides with
/// [`judge`](crate::judge).
#[derive(Clone, Debug)]
pub struct Found<A> {
    pub attrs: A,
    pub evidence: spelter_core::Evidence,
    pub(crate) notes: Vec<String>,
}

impl<A> Found<A> {
    pub fn new(attrs: A, evidence: spelter_core::Evidence) -> Self {
        Found {
            attrs,
            evidence,
            notes: Vec::new(),
        }
    }

    /// Tell the reviewer, in one short sentence, what they must know about an
    /// object the stack only looks up. The plan prints it under the lookup.
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }
}

type Grants<'a, L> = &'a std::collections::BTreeMap<String, spelter_core::Given<L>>;

pub struct Planning<'a, R: Resource> {
    /// Refuse destructive in-place changes while protected.
    pub protected: bool,
    /// The plan takes over an object this generation does not hold. Check now
    /// what taking it meets, as [`Apply::adopting`] will, so a refusal comes
    /// before any write.
    pub adopting: bool,
    /// For a create or a replacement, the instance that does not exist yet.
    pub identity: Identity<'a>,
    #[doc = "The last confirmed deploy, including when deciding whether to replace it, absent when planning a new instance."]
    pub prior: Option<Prior<'a, R, PublicAttrs<R>>>,
    /// `None` while a prop depends on something not deployed yet.
    pub props: Option<&'a R::Props>,
    pub changes: &'a Changes,
    pub(crate) grants: Grants<'a, spelter_core::Veil>,
}

impl<R: Resource> std::fmt::Debug for Planning<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Planning")
            .field("protected", &self.protected)
            .field("adopting", &self.adopting)
            .field("identity", &self.identity)
            .field("changes", self.changes)
            .field("grants", &self.grants)
            .finish_non_exhaustive()
    }
}

impl<'a, R: Resource> Planning<'a, R> {
    #[doc = "The proposed grants expose known public values, while secrets stay sealed and future outputs may be unknown."]
    pub fn given(&self) -> Grants<'a, spelter_core::Veil> {
        self.grants
    }

    /// The default: a known change to an immutable prop replaces the resource,
    /// anything else updates it, and no attribute is known until the deploy.
    pub fn forecast(&self) -> Forecast<R> {
        let replaced = R::immutable_props()
            .iter()
            .any(|name| self.changes.changed.contains(*name));
        if replaced && self.prior.is_some() {
            Forecast::replace()
        } else {
            Forecast::update()
        }
    }
}

/// What applying new props will do, as far as a provider can say beforehand.
///
/// A foreseen attribute lets everything that uses it be planned exactly. An
/// unforeseen one shows as known after deploy, and what uses it plans as "may
/// update".
pub struct Forecast<R: Resource> {
    pub(crate) effect: Effect,
    pub(crate) attrs: Partial,
    pub(crate) notes: Vec<String>,
    pub(crate) takes: spelter_core::Contents,
    resource: PhantomData<fn() -> R>,
}

impl<R: Resource> Forecast<R> {
    fn new(effect: Effect) -> Self {
        Forecast {
            effect,
            attrs: Tree::Leaf(Opaque::Unknown),
            notes: Vec::new(),
            takes: spelter_core::Contents::default(),
            resource: PhantomData,
        }
    }

    pub fn update() -> Self {
        Forecast::new(Effect::Update)
    }

    /// Create a new resource, move dependents over, then delete the old one.
    pub fn replace() -> Self {
        Forecast::new(Effect::Replace {
            delete_first: false,
        })
    }

    /// Delete the old resource before creating the new one, for resources that
    /// cannot exist twice.
    pub fn replace_delete_first() -> Self {
        Forecast::new(Effect::Replace { delete_first: true })
    }

    /// The cloud need not be touched.
    pub fn none() -> Self {
        Forecast::new(Effect::None)
    }

    /// Tell the reviewer, in one short sentence, what the differing props do
    /// not show: "its public URL changes; the old one stops working". The plan
    /// prints it under the change.
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// What the service deletes because of this write, as
    /// [`Provider::contents`] reports it for a deletion, such as the claims a
    /// StatefulSet scale-down deletes. Spelter decides it as a deletion, by the
    /// program's current choice on the resource. It counts for any write to an
    /// existing object, including a resumed create or an adoption, and for one
    /// that makes the service act on another object. The object's own address
    /// means the write deletes the object itself, which is refused. A
    /// replacement takes nothing.
    pub fn takes(mut self, mut contents: spelter_core::Contents) -> Self {
        contents.recheck |= self.takes.recheck;
        self.takes = contents;
        self
    }

    pub fn recheck(mut self) -> Self {
        self.takes.recheck = true;
        self
    }

    pub fn attrs(mut self, attrs: &PublicAttrs<R>) -> Self {
        if let Ok(json) = serde_json::to_value(attrs) {
            self.attrs = Tree::from(json);
        }
        self
    }

    /// One attribute will have this value. Pick it the way a program reads
    /// it from a handle:
    ///
    /// ```ignore
    /// request.forecast().know(|bucket| &bucket.name, &name)
    /// ```
    pub fn know<T: Serialize>(
        mut self,
        pick: impl FnOnce(&<R::Attrs as Attrs>::Outputs) -> &Output<T>,
        value: &T,
    ) -> Self {
        if let Ok(json) = serde_json::to_value(value) {
            self.set(pick, Tree::from(json));
        }
        self
    }

    /// One attribute is not known until the deploy.
    pub fn unknown<T>(
        mut self,
        pick: impl FnOnce(&<R::Attrs as Attrs>::Outputs) -> &Output<T>,
    ) -> Self {
        self.set(pick, Tree::Leaf(Opaque::Unknown));
        self
    }

    fn set<T>(
        &mut self,
        pick: impl FnOnce(&<R::Attrs as Attrs>::Outputs) -> &Output<T>,
        value: Partial,
    ) {
        let outputs = R::Attrs::outputs(&Output::reference(""));
        let Some([name]) = pick(&outputs).path() else {
            return;
        };
        if !matches!(self.attrs, Tree::Map(_)) {
            self.attrs = Tree::map();
        }
        if let Tree::Map(map) = &mut self.attrs {
            map.insert(name.clone(), value);
        }
    }
}

pub struct Apply<'a, R: Resource> {
    /// The user allowed taking over an unowned target. Check that it is
    /// unchanged.
    pub adopting: bool,
    /// A write of it began and was never confirmed, or something that it uses was made
    /// again. So it can look right and still need the write.
    pub unfinished: bool,
    /// Guard destructive in-place changes, including during repair.
    pub protected: bool,
    pub identity: Identity<'a>,
    /// Every value is filled in.
    pub props: &'a R::Props,
    pub secrets: &'a R::Secrets,
    /// For resources that run code: by field, what to allow and what to wire.
    pub given: &'a std::collections::BTreeMap<String, spelter_core::Given<Hidden>>,
    /// For an update.
    pub prior: Option<Prior<'a, R>>,
    /// Last reported or observed for this instance, if any.
    pub attrs: Option<&'a PublicAttrs<R>>,
    /// What the engine found on the object when it decided to write. Check the
    /// object again with [`may_write`](crate::may_write).
    pub expected: Option<&'a spelter_core::Evidence>,
    pub changes: &'a Changes,
}

pub struct Delete<'a, R: Resource> {
    pub reason: DeleteReason,
    pub identity: Identity<'a>,
    /// As deployed.
    pub props: &'a R::Props,
    /// Missing if the create was never confirmed, so deleting must not depend
    /// on them.
    pub attrs: Option<&'a PublicAttrs<R>>,
    /// What the engine found on the object when it decided to delete it. Check
    /// the object again with [`may_write`](crate::may_write).
    pub expected: Option<&'a spelter_core::Evidence>,
    /// Every object of its circle that the same run deletes, this one too. They
    /// refer to each other until they are gone. Empty outside a circle.
    pub circle: &'a [Identity<'a>],
}

impl<R: Resource> Apply<'_, R> {
    /// Whether this write may go to the object `fresh` describes, read just
    /// before the write. See [`may_write`](crate::may_write).
    pub fn may_write(&self, fresh: &spelter_core::Evidence) -> bool {
        self.may_write_under(fresh, None)
    }

    /// [`Apply::may_write`], when the provider knows whether the object's
    /// parent is the declared one.
    pub fn may_write_under(&self, fresh: &spelter_core::Evidence, parent: Option<bool>) -> bool {
        spelter_core::may_write(
            fresh,
            self.expected,
            self.identity,
            self.confirmed(),
            parent,
        )
    }

    /// Whether this updates a deploy state confirmed. An adoption carries the
    /// attributes of the object it takes, so they do not tell.
    pub fn confirmed(&self) -> bool {
        self.prior.is_some()
    }
}

impl<R: Resource> Delete<'_, R> {
    /// Whether this deletion may go to the object `fresh` describes, read just
    /// before it. See [`may_write`](crate::may_write).
    pub fn may_write(&self, fresh: &spelter_core::Evidence) -> bool {
        self.may_write_under(fresh, None)
    }

    /// [`Delete::may_write`], when the provider knows whether the object's
    /// parent is the declared one.
    pub fn may_write_under(&self, fresh: &spelter_core::Evidence, parent: Option<bool>) -> bool {
        let confirmed = self.attrs.is_some();
        spelter_core::may_write(fresh, self.expected, self.identity, confirmed, parent)
    }
}

/// The lifecycle of one kind of resource.
///
/// Every method must be safe to call again after a failure or a lost answer. A
/// method that fails with [`Error::not_ready`](spelter_core::Error::not_ready)
/// is retried after a pause.
pub trait Provider<R: Resource>: Send + Sync + 'static {
    /// Deterministic and free of side effects. Must handle symbolic references.
    fn describe(&self, _request: &spelter_core::Inspection<'_>) -> spelter_core::Description {
        spelter_core::Description::default()
    }

    /// Use [`Observation::Always`](crate::Observation::Always) to reconcile
    /// unchanged inputs. State-only generators have nothing to observe.
    fn observation(&self) -> crate::Observation {
        crate::Observation::OnChange
    }

    /// Whether Spelter may recreate a confirmed object that went missing.
    /// Return false for generated credentials or data that needs restore or
    /// rotation.
    fn recreate_missing(&self) -> bool {
        R::Attrs::PRIVATE.is_empty()
    }

    /// Public, stable identity of the account and region or cluster this client
    /// reaches. Never a credential, profile name or mutable context label.
    /// `None` if the physical key already identifies it.
    fn destination(&self) -> impl Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }

    /// Every visible object, following all pages. Empty without a listing API.
    fn list(&self) -> impl Future<Output = Result<Vec<PublicAttrs<R>>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// `None` if this resource has no logs. Build the stream from the recorded
    /// target and do no I/O until it is polled. Emit plain application messages
    /// without request headers or credentials.
    fn logs(
        &self,
        _target: Observe<'_, R>,
        _query: crate::LogQuery,
    ) -> Result<Option<crate::LogStream>> {
        Ok(None)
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

    /// Attributes known before any of the object's bindings. Opt in only if
    /// peers can be configured from them before creation and the provider
    /// always returns them unchanged.
    fn stable_identity(&self, _identity: Identity<'_>) -> Option<Forecast<R>> {
        None
    }

    /// The address observe, apply and delete use. The engine compares keys
    /// across attempts so a rollback never deletes the object it just restored.
    ///
    /// The default suits objects named by instance ID. If props choose a name
    /// or path, return that address, normalized as the other methods do. It is
    /// shown in plans.
    fn physical_key(&self, identity: Identity<'_>, _props: &R::Props) -> Result<String> {
        Ok(identity.instance.to_owned())
    }

    /// Whether the cloud ties a resource of the type `by` that uses one of these to
    /// the object that is there when the `by` is written, and not to its name.
    ///
    /// It then refuses the `by` before there is one, so for two that name each other
    /// [`stand_in`](Provider::stand_in) runs first. And the `by` stays with the old
    /// object when somebody deletes that and it is made again under its name, so it
    /// is then written again, with a line in the plan.
    fn ties(&self, _by: &str) -> bool {
        false
    }

    /// Put something empty in the place of an object that others name before it is
    /// written: it carries the marks of its owner, does nothing and is reached by
    /// nobody. Do nothing when the object is there, and refuse one that somebody else
    /// has: the others would use that one. The plan says that the object goes up empty
    /// first.
    fn stand_in(
        &self,
        _identity: Identity<'_>,
        _props: &R::Props,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// What no two resources of a program may both hold, even with adoption.
    /// The default is the address. Override it where an update changes a name
    /// that stays unique, so the address leaves it out.
    fn claim(&self, identity: Identity<'_>, props: &R::Props) -> Result<String> {
        self.physical_key(identity, props)
    }

    /// What deleting this object destroys of its own, in words that finish
    /// "this also deletes ...": "its log history". Answer from the props alone.
    /// The plan shows it wherever it deletes or replaces the object.
    ///
    /// Nothing is refused for it. Retain a kind that holds data by default. A
    /// loss the plan must refuse without consent goes in
    /// [`contents`](Provider::contents), as the `loses` of the object holding
    /// the data, which may be the object itself.
    fn holds(&self, _props: &R::Props) -> Option<String> {
        None
    }

    /// Whether each object at `addresses` is still there, in order: objects
    /// [`contents`](Provider::contents) reported going with a deletion that,
    /// asked again, no longer takes them. One being deleted counts as gone. The
    /// default answers present for each, which refuses the deletion.
    fn exists(
        &self,
        _destination: Option<&str>,
        addresses: &[String],
    ) -> impl Future<Output = Result<Vec<bool>>> + Send {
        let there = vec![true; addresses.len()];
        async move { Ok(there) }
    }

    /// What else the service deletes with the object: other objects that go
    /// with it, each at the address its own
    /// [`physical_key`](Provider::physical_key) gives, what could not be looked
    /// into, and what the deletion waits for.
    ///
    /// Read the service if needed, never write, never refuse. Spelter asks
    /// while planning, for every deletion of a plan at once, and again just
    /// before each deletion. The default is nothing.
    fn contents(
        &self,
        _request: Delete<'_, R>,
    ) -> impl Future<Output = Result<spelter_core::Contents>> + Send {
        async { Ok(spelter_core::Contents::default()) }
    }

    /// What somebody added to the object or changed on it by hand that no deploy
    /// puts right, such as a policy attached to a role in a console. Spelter
    /// names it in every plan and drift check and never removes it. `ours` holds
    /// the address of every object of the stage that state records.
    ///
    /// A plan asks it for each object already there, so read little. Answer
    /// nothing for an object that is missing or someone else's.
    fn by_hand(
        &self,
        _request: Observe<'_, R>,
        _ours: &std::collections::BTreeSet<String>,
    ) -> impl Future<Output = Result<Vec<spelter_core::ByHand>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// Find the object from its identity and props. The engine checks ownership
    /// with it before creating or replacing, on retries and before cleaning up
    /// an unconfirmed attempt.
    fn observe(
        &self,
        request: Observe<'_, R>,
    ) -> impl Future<Output = Result<Option<Found<PublicAttrs<R>>>>> + Send;

    /// Make the cloud match the props, whatever is there, and return the
    /// attributes. Called for creates, updates and adoptions.
    ///
    /// On an update (`prior.is_some()`), refuse if the object vanished, so a
    /// refresh can plan a create. Use version or UID preconditions where the
    /// service has them. Always recheck ownership and change only what differs.
    fn apply(&self, request: Apply<'_, R>) -> impl Future<Output = Result<R::Attrs>> + Send;

    /// One line for whoever deployed, once the object is written, such as what
    /// a new address needs a moment for. `before` are the attributes it had, if it
    /// was there, and `now` those it has. A deploy shows the line at its end, below
    /// the outputs.
    fn tell(&self, _before: Option<&PublicAttrs<R>>, _now: &PublicAttrs<R>) -> Option<String> {
        None
    }

    /// An object already gone is a success.
    fn delete(&self, request: Delete<'_, R>) -> impl Future<Output = Result<()>> + Send;

    /// The default is [`Planning::forecast`].
    fn plan(&self, request: Planning<'_, R>) -> impl Future<Output = Result<Forecast<R>>> + Send {
        let forecast = request.forecast();
        async move { Ok(forecast) }
    }
}
