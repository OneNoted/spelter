use std::collections::BTreeSet;
use std::future::Future;
use std::marker::PhantomData;

use serde::Serialize;
use spelter_core::{DeleteReason, Effect, Hidden, Identity, Opaque, Partial, Result, Tree};

use crate::resource::{Attrs, Resource};
use crate::value::Output;

/// Public attributes available to observation, planning and deletion. The
/// attrs macro generates PublicName for a Name containing secret fields.
/// For other resources this is just the original attribute type.
pub type PublicAttrs<R> = <<R as Resource>::Attrs as Attrs>::Public;

/// The last confirmed deploy. Planning sees only public metadata. An update
/// also has the authenticated private attributes from the previous apply.
pub struct Prior<'a, R: Resource, A = <R as Resource>::Attrs> {
    /// The props it was deployed with.
    pub props: &'a R::Props,
    /// The attributes it reported.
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

    /// True if this prop is known to differ from the last deploy. A secret
    /// counts when its value changed. Everything differs on a create.
    pub fn prop(&self, name: &str) -> bool {
        self.everything || self.changed.contains(name)
    }

    /// True if this prop's new value is not known yet, so it may differ.
    pub fn unknown(&self, name: &str) -> bool {
        self.unknown.contains(name)
    }

    /// True if what the resource's code is given differs.
    pub fn given(&self) -> bool {
        self.everything || self.given
    }
}

/// The input of [`Provider::observe`].
pub struct Observe<'a, R: Resource> {
    /// Which instance of which resource.
    pub identity: Identity<'a>,
    pub props: &'a R::Props,
    /// The attributes last reported for it, if any were. They may be out
    /// of date, and they are missing after a crash: finding the resource
    /// must not depend on them.
    pub attrs: Option<&'a PublicAttrs<R>>,
}

/// What [`Provider::observe`] found in the cloud: the object's attributes,
/// and who holds it, as far as the object says.
///
/// Most providers can tell only "mine or not", and say it with
/// [`Found::ours`] or [`Found::foreign`]. One that can tell more names the
/// [`Holder`](spelter_core::Holder): another generation of this stack and
/// stage, or a holder that must not be displaced. The engine decides from
/// its state what that means and words the refusal.
#[derive(Clone, Debug)]
pub struct Found<A> {
    /// The object's attributes as they are now.
    pub attrs: A,
    /// Who holds it.
    pub holder: spelter_core::Holder,
}

impl<A> Found<A> {
    /// An object and what it says about who holds it, for the engine to
    /// judge.
    pub fn new(attrs: A, evidence: spelter_core::Evidence) -> Self {
        Found {
            attrs,
            holder: spelter_core::Holder::Evidence(Box::new(evidence)),
        }
    }

    /// An object the requested generation holds.
    pub fn ours(attrs: A) -> Self {
        Found {
            attrs,
            holder: spelter_core::Holder::Ours,
        }
    }

    /// An object this stack did not create. The engine refuses to take it
    /// over unless adoption was asked for.
    pub fn foreign(attrs: A) -> Self {
        Found {
            attrs,
            holder: spelter_core::Holder::Foreign,
        }
    }
}

type Grants<'a, L> = &'a std::collections::BTreeMap<String, spelter_core::Given<L>>;

/// The input of [`Provider::plan`].
pub struct Planning<'a, R: Resource> {
    /// Let providers refuse destructive in-place changes while protected.
    pub protected: bool,
    /// The plan takes over an existing object that this generation does
    /// not hold. Check now what taking it will meet, as
    /// [`Apply::adopting`] will, so a refusal comes before anything is
    /// written.
    pub adopting: bool,
    /// Which instance of which resource. For a create or a replacement,
    /// the instance that does not exist yet.
    pub identity: Identity<'a>,
    #[doc = "The last confirmed deploy, including when deciding whether to replace it, absent when planning a new instance."]
    pub prior: Option<Prior<'a, R, PublicAttrs<R>>>,
    /// The props it should have. `None` while one of them depends on
    /// something that is not deployed yet.
    pub props: Option<&'a R::Props>,
    /// Which props differ from `prior`.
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

    /// What spelter assumes when a provider says nothing: a known change
    /// to an immutable prop replaces the resource, anything else updates
    /// it, and no attribute is known until the deploy.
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

/// What applying new props will do, as far as a provider can say before
/// doing it.
///
/// The more a provider says here, the more a plan can promise. An
/// attribute that is foreseen lets everything that uses it be planned
/// exactly. One that is not is shown as known after the deploy, and
/// whatever uses it is planned as "may update".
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

    /// The resource is updated in place.
    pub fn update() -> Self {
        Forecast::new(Effect::Update)
    }

    /// A new resource is created, what depends on it moves over, and the
    /// old one is deleted.
    pub fn replace() -> Self {
        Forecast::new(Effect::Replace {
            delete_first: false,
        })
    }

    /// The old resource is deleted before the new one is created, for
    /// resources that cannot exist twice.
    pub fn replace_delete_first() -> Self {
        Forecast::new(Effect::Replace { delete_first: true })
    }

    /// The change does not need the cloud to be touched.
    pub fn none() -> Self {
        Forecast::new(Effect::None)
    }

    /// Every attribute will be as `attrs` says.
    /// Tell whoever reviews the plan something about this change that the
    /// differing props do not show, in one short sentence: "its public URL
    /// changes; the old one stops working". The plan prints it under the
    /// change, where it cannot be missed.
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// What the service deletes because of this write, as
    /// [`Provider::contents`] says it for a deletion: the claims that a
    /// StatefulSet's scale-down deletes. Spelter decides from it as it
    /// does for a deletion, by the program's current word on the resource,
    /// and names it under the change. It counts for any write that lands
    /// on an object already there, a create that resumes one or an
    /// adoption included, and for one that makes the service act on
    /// another object. The object's own address here means the write makes
    /// the service delete the object itself, which is refused. A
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

/// The input of [`Provider::apply`].
pub struct Apply<'a, R: Resource> {
    /// The engine observed an unowned target and the user explicitly
    /// allowed taking it over. Check that the observed object is unchanged.
    pub adopting: bool,
    /// Guard destructive in-place changes, including during repair.
    pub protected: bool,
    /// Which instance of which resource.
    pub identity: Identity<'a>,
    /// The props it should have. Every value is filled in.
    pub props: &'a R::Props,
    /// The props that are secrets.
    pub secrets: &'a R::Secrets,
    /// What the resource's code is given, for resources that run code:
    /// by field, what to allow and what to wire.
    pub given: &'a std::collections::BTreeMap<String, spelter_core::Given<Hidden>>,
    /// The last confirmed deploy, when this is an update.
    pub prior: Option<Prior<'a, R>>,
    /// The attributes last reported or observed for this instance, if any.
    pub attrs: Option<&'a PublicAttrs<R>>,
    /// What the engine found on the object when it decided to write, if it
    /// found one. Check the object again with [`may_write`](crate::may_write).
    pub expected: Option<&'a spelter_core::Evidence>,
    /// Which props differ from `prior`.
    pub changes: &'a Changes,
}

/// The input of [`Provider::delete`].
pub struct Delete<'a, R: Resource> {
    /// Why it is deleted: removed for good, already replaced, or making
    /// way for a successor that is about to be created in its place.
    pub reason: DeleteReason,
    /// Which instance of which resource.
    pub identity: Identity<'a>,
    /// The props it was deployed with.
    pub props: &'a R::Props,
    /// The attributes last reported for it. Missing if its create was
    /// never confirmed: deleting must not depend on them.
    pub attrs: Option<&'a PublicAttrs<R>>,
    /// What the engine found on the object when it decided to delete it.
    /// Check the object again with [`may_write`](crate::may_write).
    pub expected: Option<&'a spelter_core::Evidence>,
}

impl<R: Resource> Apply<'_, R> {
    /// Whether this write may go to the object `fresh` describes, read just
    /// before the write. See [`may_write`](crate::may_write).
    pub fn may_write(&self, fresh: &spelter_core::Evidence) -> bool {
        self.may_write_under(fresh, None)
    }

    /// [`Apply::may_write`], for an object whose parent the provider knows
    /// is, or is not, the one its declaration names.
    pub fn may_write_under(&self, fresh: &spelter_core::Evidence, parent: Option<bool>) -> bool {
        let confirmed = self.attrs.is_some();
        spelter_core::may_write(fresh, self.expected, self.identity, confirmed, parent)
    }
}

impl<R: Resource> Delete<'_, R> {
    /// Whether this deletion may go to the object `fresh` describes, read
    /// just before it. See [`may_write`](crate::may_write).
    pub fn may_write(&self, fresh: &spelter_core::Evidence) -> bool {
        self.may_write_under(fresh, None)
    }

    /// [`Delete::may_write`], for an object whose parent the provider knows
    /// is, or is not, the one its declaration names.
    pub fn may_write_under(&self, fresh: &spelter_core::Evidence, parent: Option<bool>) -> bool {
        let confirmed = self.attrs.is_some();
        spelter_core::may_write(fresh, self.expected, self.identity, confirmed, parent)
    }
}

/// The lifecycle of one kind of resource.
///
/// Every method must be safe to call again after it failed or its answer
/// was lost: the engine does so when a deploy is interrupted. A method
/// that fails with [`Error::not_ready`](spelter_core::Error::not_ready) is
/// tried again after a pause.
pub trait Provider<R: Resource>: Send + Sync + 'static {
    /// Report the access this provider requests and any immutable artifacts.
    /// Must be deterministic, side-effect free and handle symbolic references.
    fn describe(&self, _request: &spelter_core::Inspection<'_>) -> spelter_core::Description {
        spelter_core::Description::default()
    }

    /// Use [`Observation::Always`](crate::Observation::Always) to reconcile
    /// unchanged inputs. State-only generators have no service to observe.
    fn observation(&self) -> crate::Observation {
        crate::Observation::OnChange
    }

    /// May Spelter recreate a previously confirmed but now missing object?
    /// Return false for generated credentials or data that requires restore
    /// or rotation. This is separate from resuming an unconfirmed create.
    fn recreate_missing(&self) -> bool {
        R::Attrs::PRIVATE.is_empty()
    }

    /// Public, stable identity of the account and region or cluster reached
    /// by this client. Never include a credential, profile name or mutable
    /// context label. Return None if the physical key already identifies it.
    fn destination(&self) -> impl Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }

    /// Return all visible objects, following all pages. No enumeration
    /// API means an empty result.
    fn list(&self) -> impl Future<Output = Result<Vec<PublicAttrs<R>>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// Return a lazy log stream, or `None` if this resource has no logs.
    /// Construct the stream from the recorded target. Perform no I/O until
    /// it is polled, after Spelter has checked ownership and destination.
    /// Emit plain application messages without request headers or credentials.
    fn logs(
        &self,
        _target: Observe<'_, R>,
        _query: crate::LogQuery,
    ) -> Result<Option<crate::LogStream>> {
        Ok(None)
    }

    /// Increment to reapply a resource once after a provider change.
    fn version(&self) -> u32 {
        0
    }

    /// Stable attributes available before any of the object's bindings.
    /// Opt in only if peers can be configured from these values before
    /// creation and the provider always returns them unchanged.
    fn stable_identity(&self, _identity: Identity<'_>) -> Option<Forecast<R>> {
        None
    }

    /// The stable address used by observe, apply and delete. The engine
    /// compares keys across attempts at the same logical resource so a
    /// rollback never deletes the object it just restored.
    ///
    /// The default suits objects identified by the instance ID. If props
    /// select a physical name or path, return that address here, using
    /// the same normalization as the other provider methods.
    /// The key is visible in plans and must be safe to display.
    fn physical_key(&self, identity: Identity<'_>, _props: &R::Props) -> Result<String> {
        Ok(identity.instance.to_owned())
    }

    /// What deleting this object destroys of its own, in a few words that
    /// finish the sentence "this also deletes ...": "its log history".
    /// `None` for an object that holds nothing of its own. Answer from the
    /// props alone. A plan shows it wherever it deletes or replaces the
    /// object, so a reviewer cannot miss that data goes.
    ///
    /// It is said, never decided: nothing is refused for it. Retain a kind
    /// that holds data by default, so that the program's removal policy
    /// protects it. A loss that the plan must refuse without the program's
    /// word goes in [`contents`](Provider::contents), as the `loses` of
    /// the object that holds the data, which may be the object itself.
    fn holds(&self, _props: &R::Props) -> Option<String> {
        None
    }

    /// Whether each object at `addresses` is still there, in order: objects
    /// that [`contents`](Provider::contents) reported going with one of
    /// this provider's deletions, which a deletion asked again no longer
    /// takes. That may only mean they are gone already; one being deleted
    /// already is gone. The default answers that each is there, which
    /// refuses the deletion.
    fn exists(
        &self,
        _destination: Option<&str>,
        addresses: &[String],
    ) -> impl Future<Output = Result<Vec<bool>>> + Send {
        let there = vec![true; addresses.len()];
        async move { Ok(there) }
    }

    /// What else the service deletes along with the object, deleted for
    /// the request's reason: the other objects that go with it, such as
    /// what is in a namespace, each by the address its own
    /// [`physical_key`](Provider::physical_key) gives, what could not be
    /// looked into, and what the deletion waits for. The reason is
    /// information only, for a provider that deletes differently by it.
    /// Read the service if that is where the answer is, and never write.
    /// Report, never refuse: Spelter decides from the answer what a plan
    /// may delete. It asks while planning, for every object a plan deletes
    /// at once and for one whose removal it changes, and again just before
    /// it deletes one. The default is nothing.
    fn contents(
        &self,
        _request: Delete<'_, R>,
    ) -> impl Future<Output = Result<spelter_core::Contents>> + Send {
        async { Ok(spelter_core::Contents::default()) }
    }

    /// Find a resource from its identity and props. The engine checks
    /// ownership before creating or replacing an object, on retries and
    /// before cleaning up an unconfirmed attempt. Attributes are optional.
    fn observe(
        &self,
        request: Observe<'_, R>,
    ) -> impl Future<Output = Result<Option<Found<PublicAttrs<R>>>>> + Send;

    /// Make the cloud match the props, whatever is there now, and return
    /// the attributes. Called for creates, updates and adoptions alike.
    ///
    /// On an update (`prior.is_some()`), refuse if the object vanished.
    /// A refresh can then plan a separate create. Use version or UID
    /// preconditions where the service supports them. Always recheck
    /// ownership and change only what differs.
    fn apply(&self, request: Apply<'_, R>) -> impl Future<Output = Result<R::Attrs>> + Send;

    /// Delete the resource, found from its identity and props. One that is
    /// already gone is a success.
    fn delete(&self, request: Delete<'_, R>) -> impl Future<Output = Result<()>> + Send;

    /// Say what applying new props will do, without doing it. The default
    /// is [`Planning::forecast`].
    fn plan(&self, request: Planning<'_, R>) -> impl Future<Output = Result<Forecast<R>>> + Send {
        let forecast = request.forecast();
        async move { Ok(forecast) }
    }
}
