//! Where the engine remembers what it deployed, and the lifecycle of a
//! resource as a state machine.
//!
//! State is kept per stack and stage, one [`Row`] per resource. The engine
//! never changes the cloud without first saving the row that says what it
//! is about to do, so a deploy that dies at any point leaves a record the
//! next one can finish from.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::WrappedKey;
use crate::document::{Inputs, OnRemoval};
use crate::error::{Error, Result, ResultExt};
use crate::provider::BoxFuture;
use crate::seal::{Seal, Sealed};

/// What was in progress when a row was last saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    /// The current generation is being created.
    Create,
    /// The current generation is being created to replace the retired ones.
    Replace,
    /// The current generation is being updated. Its recorded inputs and
    /// attributes are those of the last confirmed deploy.
    Update,
    /// The resource is being deleted.
    Delete,
}

/// Where a resource is in its lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// It exists and matches its recorded inputs.
    Live,
    /// A step started and was never confirmed.
    Pending(Step),
}

fn unversioned(version: &u32) -> bool {
    *version == 0
}

/// The proposed identity and inputs of a create or replacement. Only
/// confirmation can attach encrypted outputs and observed permissions.
#[derive(Clone, Debug)]
pub struct Attempt {
    pub version: u32,
    pub instance: String,
    pub naming_id: Option<String>,
    pub provider: crate::ProviderConfig,
    pub destination: Option<String>,
    pub secret_inputs: BTreeSet<crate::SecretUse>,
    pub inputs: Inputs<Seal>,
    pub attrs: Option<Value>,
    pub upstream: Vec<String>,
}

impl Attempt {
    fn start(self) -> Generation {
        Generation {
            encrypted_attrs: None,
            access: None,
            version: self.version,
            instance: self.instance,
            naming_id: self.naming_id,
            provider: self.provider,
            destination: self.destination,
            secret_inputs: self.secret_inputs,
            permission_text: BTreeMap::new(),
            inputs: self.inputs,
            attrs: self.attrs,
            upstream: self.upstream,
        }
    }
}

/// One instance of a resource in the cloud.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Generation {
    /// Authenticated ciphertext for a provider's generated secret attributes.
    /// The public attributes beside it remain redacted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_attrs: Option<Vec<u8>>,
    /// Provider version last applied to this object.
    #[serde(default, skip_serializing_if = "unversioned")]
    version: u32,
    /// Identifies the instance. A replacement gets a new one.
    instance: String,
    /// Original logical ID, when an in-place rename preserved the physical name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    naming_id: Option<String>,
    /// Select the provider that created this generation for cleanup.
    #[serde(flatten)]
    provider: crate::ProviderConfig,
    /// Pin the resolved account/region or cluster for future operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
    /// Additional runtime permissions reported by the provider at the
    /// last confirmed write. Absent for older or unreported generations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access: Option<Value>,
    /// Public names and destinations of the last confirmed secret inputs.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    secret_inputs: BTreeSet<crate::SecretUse>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    permission_text: BTreeMap<String, String>,
    /// The inputs of the last confirmed deploy, or of the create in
    /// progress. Secrets are fingerprints.
    inputs: Inputs<Seal>,
    /// The attributes the provider last reported, if it ever did.
    attrs: Option<Value>,
    /// The resources this generation depends on. While an update is in
    /// progress this also names what the update will depend on.
    #[serde(default)]
    upstream: Vec<String>,
}

impl Generation {
    pub fn encrypted_attrs(&self) -> Option<&[u8]> {
        self.encrypted_attrs.as_deref()
    }
    pub fn version(&self) -> u32 {
        self.version
    }
    pub fn instance(&self) -> &str {
        &self.instance
    }
    pub fn naming_id(&self) -> Option<&str> {
        self.naming_id.as_deref()
    }
    pub fn provider(&self) -> &crate::ProviderConfig {
        &self.provider
    }
    pub fn destination(&self) -> Option<&str> {
        self.destination.as_deref()
    }
    pub fn access(&self) -> Option<&Value> {
        self.access.as_ref()
    }
    pub fn secret_inputs(&self) -> &BTreeSet<crate::SecretUse> {
        &self.secret_inputs
    }
    pub fn permission_text(&self) -> &BTreeMap<String, String> {
        &self.permission_text
    }
    pub fn inputs(&self) -> &Inputs<Seal> {
        &self.inputs
    }
    pub fn attrs(&self) -> Option<&Value> {
        self.attrs.as_ref()
    }
    pub fn upstream(&self) -> &[String] {
        &self.upstream
    }

    /// Preserve the original provider and physical identity for cleanup.
    pub fn retire(self, delete_first: bool) -> Retired {
        Retired {
            version: self.version,
            instance: self.instance,
            naming_id: self.naming_id,
            provider: self.provider,
            destination: self.destination,
            props: self.inputs.props,
            attrs: self.attrs,
            upstream: self.upstream,
            delete_first,
        }
    }
}

/// A generation that has been replaced and still has to be deleted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Retired {
    /// Provider schema last used for the retired properties.
    #[serde(default, skip_serializing_if = "unversioned")]
    version: u32,
    /// The instance.
    instance: String,
    /// Original logical ID, when an in-place rename preserved the physical name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    naming_id: Option<String>,
    /// Select the provider that created this generation for cleanup.
    #[serde(flatten)]
    provider: crate::ProviderConfig,
    /// Pin the resolved account/region or cluster for future operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
    /// The props it was deployed with.
    props: Sealed,
    /// The attributes the provider last reported for it, if it ever did.
    attrs: Option<Value>,
    /// The resources it depended on.
    #[serde(default)]
    upstream: Vec<String>,
    /// It cannot exist beside its replacement, so it is deleted before the
    /// replacement is created.
    #[serde(default)]
    delete_first: bool,
}

impl Retired {
    pub fn version(&self) -> u32 {
        self.version
    }
    pub fn instance(&self) -> &str {
        &self.instance
    }
    pub fn naming_id(&self) -> Option<&str> {
        self.naming_id.as_deref()
    }
    pub fn provider(&self) -> &crate::ProviderConfig {
        &self.provider
    }
    pub fn destination(&self) -> Option<&str> {
        self.destination.as_deref()
    }
    pub fn props(&self) -> &Sealed {
        &self.props
    }
    pub fn attrs(&self) -> Option<&Value> {
        self.attrs.as_ref()
    }
    pub fn upstream(&self) -> &[String] {
        &self.upstream
    }
    pub fn delete_first(&self) -> bool {
        self.delete_first
    }
}

/// What the engine knows about one resource. Only [`step`] constructs or
/// changes a row. Deserialization reads trusted snapshots (including old
/// schemas). Check their identities and structure at import or indexing,
/// since a snapshot cannot attest to the transitions that produced it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    /// Commitment to the reviewed deployment and this exact checkpoint.
    /// A different deployment or a manual edit invalidates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approval: Option<String>,
    /// A linked default provider can recover this type without a declaration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    default_provider: bool,
    /// Where direct and computed resource outputs entered the deployed inputs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    links: Vec<InputLink>,
    /// The resource's ID.
    id: String,
    /// Its type, for example `AWS.S3.Bucket`.
    #[serde(rename = "type")]
    kind: String,
    /// The package that provides the type, when the program said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    /// Where it is in its lifecycle.
    status: Status,
    /// What becomes of its object when it leaves the stack, as the last
    /// deploy recorded it. Written as `retain` and `destroy`.
    #[serde(flatten, with = "removal")]
    on_removal: OnRemoval,
    /// A protected resource cannot be replaced or removed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    protect: bool,
    /// The instance the stack uses.
    current: Generation,
    /// Replaced instances that still have to be deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired: Vec<Retired>,
}

impl Row {
    /// Transform only the cryptographic representation. Preserve identities,
    /// dependencies, lifecycle and the public attributes next to a ciphertext.
    pub fn reprotect(
        &mut self,
        mut inputs: impl FnMut(&str, &Inputs<Seal>) -> Result<Inputs<Seal>>,
        attrs: impl FnOnce(&Generation) -> Result<Vec<u8>>,
    ) -> Result<()> {
        self.current.inputs = inputs(&self.current.instance, &self.current.inputs)?;
        for old in &mut self.retired {
            // Retirement drops bindings, but props keep their original path.
            old.props = inputs(
                &old.instance,
                &Inputs {
                    props: old.props.clone(),
                    given: BTreeMap::new(),
                },
            )?
            .props;
        }
        if self.current.encrypted_attrs.is_some() {
            self.current.encrypted_attrs = Some(attrs(&self.current)?);
        }
        Ok(())
    }

    pub fn approval(&self) -> Option<&str> {
        self.approval.as_deref()
    }
    pub fn default_provider(&self) -> bool {
        self.default_provider
    }
    pub fn links(&self) -> &[InputLink] {
        &self.links
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn kind(&self) -> &str {
        &self.kind
    }
    pub fn origin(&self) -> Option<&str> {
        self.origin.as_deref()
    }
    pub fn status(&self) -> Status {
        self.status
    }
    /// Whether its object is kept in the cloud when it leaves the stack.
    pub fn retain(&self) -> bool {
        self.on_removal.retains()
    }
    /// What becomes of its object when it leaves the stack.
    pub fn on_removal(&self) -> OnRemoval {
        self.on_removal
    }
    pub fn protect(&self) -> bool {
        self.protect
    }
    pub fn current(&self) -> &Generation {
        &self.current
    }
    pub fn retired(&self) -> &[Retired] {
        &self.retired
    }
}

/// A row's [`OnRemoval`] in its written form: `retain`, always written,
/// as rows have had it from the start, and `destroy` when the program said
/// so on the resource.
mod removal {
    use super::OnRemoval;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Flags {
        #[serde(default)]
        retain: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        destroy: bool,
    }

    pub(super) fn serialize<S: Serializer>(
        on_removal: &OnRemoval,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Flags {
            retain: *on_removal == OnRemoval::Retain,
            destroy: *on_removal == OnRemoval::Destroy,
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<OnRemoval, D::Error> {
        match Flags::deserialize(deserializer)? {
            Flags {
                retain: true,
                destroy: true,
            } => Err(serde::de::Error::custom(
                "a row cannot both retain and destroy its object",
            )),
            Flags { retain: true, .. } => Ok(OnRemoval::Retain),
            Flags { destroy: true, .. } => Ok(OnRemoval::Destroy),
            _ => Ok(OnRemoval::Delete),
        }
    }
}

/// One resource attribute that supplied a deployed input. No closures or
/// secret values are retained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputLink {
    /// JSON pointer into the serialized inputs.
    pub pointer: String,
    /// Where the value came from.
    pub source: crate::Ref,
    /// Recomputing this input requires the program.
    pub computed: bool,
}

impl Row {
    fn checkpoint_problem(&self) -> Option<&'static str> {
        let observed = self.current.attrs.is_some();
        let recorded = self.current.encrypted_attrs.is_some() || self.current.access.is_some();
        let mut first = self.retired.iter().filter(|old| old.delete_first);
        let pending_delete = first.next();
        if pending_delete.is_some_and(|old| old.attrs.is_none()) {
            return Some(
                "the generation marked for deletion before replacement has no recorded attributes",
            );
        }
        if first.next().is_some() {
            return Some("more than one generation is marked for deletion before replacement");
        }
        match self.status {
            Status::Pending(Step::Delete) if self.protect || self.retain() => {
                Some("deletion has started even though the resource is protected or retained")
            }
            Status::Pending(Step::Delete) if !recorded => None,
            Status::Pending(Step::Create | Step::Replace) => {
                recorded.then_some("a create or replacement already has a confirmation record")
            }
            _ if !observed => Some("the confirmed generation has no recorded attributes"),
            _ if pending_delete.is_some() => Some(
                "a generation due for deletion before replacement still remains after confirmation",
            ),
            _ => None,
        }
    }

    pub fn references(&self) -> impl Iterator<Item = &str> {
        self.current
            .upstream
            .iter()
            .chain(self.retired.iter().flat_map(|old| &old.upstream))
            .chain(self.links.iter().map(|link| &link.source.resource))
            .map(String::as_str)
    }

    fn confirmed_reference(&self, id: &str) -> bool {
        (self.current.attrs.is_some() && self.current.upstream.iter().any(|name| name == id))
            || self.links.iter().any(|link| link.source.resource == id)
            || self
                .retired
                .iter()
                .any(|old| old.attrs.is_some() && old.upstream.iter().any(|name| name == id))
    }

    fn in_cycle_with(&self, other: &Row, rows: &BTreeMap<String, Row>) -> bool {
        let mut seen = BTreeSet::new();
        let mut pending = vec![self];
        while let Some(row) = pending.pop() {
            if row.id == other.id {
                return true;
            }
            if seen.insert(&row.id) {
                pending.extend(row.current.upstream.iter().filter_map(|id| rows.get(id)));
            }
        }
        false
    }

    /// The provenance of the last confirmed inputs.
    pub fn recorded(&self) -> Recorded {
        Recorded {
            links: self.links.clone(),
            secret_inputs: self.current.secret_inputs.clone(),
            permission_text: self.current.permission_text.clone(),
            destination: self.current.destination.clone(),
            default_provider: self.default_provider,
        }
    }

    /// Index a store's rows without silently discarding duplicate identities.
    pub fn index(rows: Vec<Self>) -> Result<BTreeMap<String, Self>> {
        let mut indexed = BTreeMap::new();
        for row in rows {
            if let Some(previous) = indexed.insert(row.id.clone(), row) {
                return Err(Error::conflict(format!(
                    "multiple state rows for resource {:?} in the same stage. Restore a complete stage backup",
                    previous.id
                )));
            }
        }
        StateArchive::check_rows(&indexed)?;
        Ok(indexed)
    }

    /// Switch the current generation and its cleanup list in a single write.
    /// A rollback can bring back a retired object. A superseded attempt may
    /// already have created its object even if the answer never arrived.
    fn start_attempt(
        &self,
        status: Status,
        generation: Attempt,
        on_removal: OnRemoval,
        delete_first: bool,
    ) -> Row {
        let mut next = self.clone();
        next.status = status;
        next.on_removal = on_removal;
        next.retired
            .retain(|old| old.instance != generation.instance);
        let previous = std::mem::replace(&mut next.current, generation.start());
        if previous.instance != next.current.instance {
            next.retired.push(previous.retire(delete_first));
        }
        next
    }
}

/// Provenance recorded together with a confirmed set of inputs.
#[derive(Clone, Debug, Default)]
pub struct Recorded {
    pub links: Vec<InputLink>,
    pub secret_inputs: BTreeSet<crate::SecretUse>,
    pub permission_text: BTreeMap<String, String>,
    pub destination: Option<String>,
    pub default_provider: bool,
}

/// A change to a row. The engine saves the result before it does what the
/// change stands for.
#[derive(Clone, Debug)]
pub enum Transition {
    /// Move the logical address while preserving physical identities.
    Rename { id: String },
    /// Migrate the current provider schema and reconcile the upgraded object.
    Upgrade {
        kind: String,
        version: u32,
        props: Sealed,
        links: Vec<InputLink>,
    },
    /// Migrate only the properties needed to clean up an old generation.
    UpgradeRetired {
        instance: String,
        version: u32,
        props: Sealed,
    },
    /// Rewrite dependency edges simultaneously after a set of renames.
    Redirect { ids: Arc<BTreeMap<String, String>> },
    /// Bind an approval to an exact checkpoint, or strip it for hashing.
    Checkpoint { approval: Option<String> },
    /// Start creating a resource that has no row.
    Create {
        default_provider: bool,
        /// Its ID.
        id: String,
        /// Its type.
        kind: String,
        /// The package that provides the type.
        origin: Option<String>,
        /// What becomes of its object when it leaves the stack.
        on_removal: OnRemoval,
        /// Whether the resource is protected against deletion and replacement.
        protect: bool,
        /// The generation being created.
        generation: Attempt,
    },
    /// Restart an interrupted attempt, possibly targeting a different object.
    Resume {
        /// The attempt to make current, including its physical identity.
        generation: Attempt,
        /// What becomes of its object when it leaves the stack.
        on_removal: OnRemoval,
        /// Protection requested by the retry.
        protect: bool,
    },
    /// A refresh established absence. Recreate the same logical generation
    /// without inheriting the lost object's UID, attributes or cleanup work.
    Recreate {
        /// The attempt at the same physical address.
        generation: Attempt,
        /// What becomes of its object when it leaves the stack.
        on_removal: OnRemoval,
        /// Protection requested for the recreated object.
        protect: bool,
    },
    /// Start updating the current generation.
    Update {
        /// What the new inputs depend on.
        upstream: Vec<String>,
        /// Protection requested by the update.
        protect: bool,
    },
    /// Retire the current generation and start creating its replacement.
    Replace {
        /// The generation being created.
        generation: Attempt,
        /// Delete the retired generation before creating this one.
        delete_first: bool,
        /// What becomes of its object when it leaves the stack.
        on_removal: OnRemoval,
    },
    /// The step in progress finished.
    Confirm {
        recorded: Recorded,
        access: Option<Value>,
        /// The inputs that were applied.
        inputs: Inputs<Seal>,
        /// Authenticated private attributes, if present.
        encrypted_attrs: Option<Vec<u8>>,
        /// What the provider reported, with secrets redacted.
        attrs: Value,
        /// What the inputs depend on.
        upstream: Vec<String>,
        /// What becomes of its object when it leaves the stack.
        on_removal: OnRemoval,
        /// Whether the resource is protected against deletion and replacement.
        protect: bool,
    },
    /// Nothing in the cloud changes; record what the program now says.
    Record {
        recorded: Recorded,
        /// The inputs, equal to the recorded ones.
        inputs: Inputs<Seal>,
        /// What they depend on.
        upstream: Vec<String>,
        /// What becomes of its object when it leaves the stack.
        on_removal: OnRemoval,
        /// Whether the resource is protected against deletion and replacement.
        protect: bool,
    },
    /// A retired generation is gone from the cloud, or is being left there.
    Drop {
        /// Its instance.
        instance: String,
    },
    /// Start deleting the resource.
    Delete,
    /// The resource is gone from the cloud, or is being left there.
    Forget,
}

fn illegal(row: Option<&Row>, transition: &Transition) -> Error {
    let name = match transition {
        Transition::Rename { .. } => "rename",
        Transition::Upgrade { .. } => "upgrade",
        Transition::UpgradeRetired { .. } => "upgrade retired",
        Transition::Redirect { .. } => "redirect",
        Transition::Checkpoint { .. } => "checkpoint",
        Transition::Create { .. } => "create",
        Transition::Resume { .. } => "resume",
        Transition::Recreate { .. } => "recreate",
        Transition::Update { .. } => "update",
        Transition::Replace { .. } => "replace",
        Transition::Confirm { .. } => "confirm",
        Transition::Record { .. } => "record",
        Transition::Drop { .. } => "drop",
        Transition::Delete => "delete",
        Transition::Forget => "forget",
    };
    match row {
        Some(row) => Error::msg(format!(
            "spelter bug: `{name}` is not a step {} can take from {:?}",
            row.id, row.status
        )),
        None => Error::msg(format!(
            "spelter bug: `{name}` needs a resource that is in state"
        )),
    }
}

/// The row after `transition`, or `None` if the transition removes it.
/// Fails for a transition the lifecycle does not allow.
#[allow(unexpected_cfgs)]
pub fn step(row: Option<&Row>, transition: Transition) -> Result<Option<Row>> {
    // Integration tests link a non-test build of this crate. Only the proof
    // suite opts that build into capture. No hook or env lookup in deploys.
    #[cfg(spelter_proof)]
    {
        mod capture {
            include!("../proof/capture.rs");
        }
        let result = transition_row(row, transition.clone());
        capture::observe(row, &transition, &result);
        result
    }
    #[cfg(not(spelter_proof))]
    transition_row(row, transition)
}

fn transition_row(row: Option<&Row>, transition: Transition) -> Result<Option<Row>> {
    use Status::{Live, Pending};
    let row = match (row, transition) {
        (Some(row), Transition::Checkpoint { approval }) => {
            return Ok(Some(Row {
                approval,
                ..row.clone()
            }));
        }
        (Some(row), Transition::Rename { id })
            if id != row.id && crate::invalid_id(&id).is_none() =>
        {
            let mut next = row.clone();
            next.id = id;
            next.current.naming_id.get_or_insert_with(|| row.id.clone());
            for old in &mut next.retired {
                old.naming_id.get_or_insert_with(|| row.id.clone());
            }
            if row.status == Live {
                next.status = Pending(Step::Update);
            }
            next
        }
        (
            Some(row),
            Transition::Upgrade {
                kind,
                version,
                props,
                links,
            },
        ) if !kind.is_empty()
            && version >= row.current.version
            && (kind != row.kind || version > row.current.version) =>
        {
            let mut next = row.clone();
            next.kind = kind;
            next.current.version = version;
            next.current.inputs.props = props;
            next.links = links;
            if row.status == Live {
                next.status = Pending(Step::Update);
            }
            next
        }
        (
            Some(row),
            Transition::UpgradeRetired {
                instance,
                version,
                props,
            },
        ) => {
            let mut next = row.clone();
            let old = next
                .retired
                .iter_mut()
                .find(|old| old.instance == instance && old.version < version)
                .ok_or_else(|| Error::invalid("invalid retired generation upgrade"))?;
            old.props = props;
            old.version = version;
            next
        }
        (Some(row), Transition::Redirect { ids }) => {
            let mut next = row.clone();
            for link in &mut next.links {
                if let Some(id) = ids.get(&link.source.resource) {
                    link.source.resource.clone_from(id);
                }
            }
            let edges = std::iter::once(&mut next.current.upstream)
                .chain(next.retired.iter_mut().map(|old| &mut old.upstream));
            for upstream in edges {
                *upstream = upstream
                    .iter()
                    .map(|id| ids.get(id).unwrap_or(id).clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
            }
            if &next == row {
                return Ok(Some(next));
            }
            next
        }
        (
            None,
            Transition::Create {
                default_provider,
                id,
                kind,
                origin,
                on_removal,
                protect,
                generation,
            },
        ) => Row {
            id,
            kind,
            origin,
            status: Pending(Step::Create),
            on_removal,
            protect,
            current: generation.start(),
            links: Vec::new(),
            default_provider,
            approval: None,
            retired: Vec::new(),
        },
        (
            Some(row),
            Transition::Resume {
                generation,
                on_removal,
                protect,
            },
        ) if (!row.protect || row.current.instance == generation.instance)
            && matches!(
                row.status,
                Pending(Step::Create | Step::Replace | Step::Delete)
            ) =>
        {
            let status = match row.status {
                Pending(Step::Replace) => Pending(Step::Replace),
                _ => Pending(Step::Create),
            };
            let mut next = row.start_attempt(status, generation, on_removal, false);
            next.protect |= protect;
            next
        }
        (
            Some(row),
            Transition::Recreate {
                generation,
                on_removal,
                protect,
            },
        ) if matches!(row.status, Live | Pending(Step::Update))
            && generation.instance == row.current.instance
            && generation.provider == row.current.provider
            && generation.naming_id == row.current.naming_id
            && generation.attrs.is_none() =>
        {
            let mut next = row.start_attempt(Pending(Step::Create), generation, on_removal, false);
            next.protect |= protect;
            next
        }
        (Some(row), Transition::Update { upstream, protect })
            if matches!(row.status, Live | Pending(Step::Update)) =>
        {
            let mut next = row.clone();
            next.status = Pending(Step::Update);
            // Either the previous or the requested policy protects a
            // pending write. Only confirmation can lift that protection.
            next.protect |= protect;
            for id in upstream {
                if !next.current.upstream.contains(&id) {
                    next.current.upstream.push(id);
                }
            }
            next
        }
        (
            Some(row),
            Transition::Replace {
                generation,
                delete_first,
                on_removal,
            },
        ) if !row.protect && matches!(row.status, Live | Pending(Step::Update)) => {
            row.start_attempt(Pending(Step::Replace), generation, on_removal, delete_first)
        }
        (
            Some(row),
            Transition::Confirm {
                recorded,
                access,
                inputs,
                encrypted_attrs,
                attrs,
                upstream,
                on_removal,
                protect,
            },
        ) if matches!(
            row.status,
            Pending(Step::Create | Step::Replace | Step::Update)
        ) =>
        {
            Row {
                status: Live,
                links: recorded.links,
                default_provider: recorded.default_provider,
                on_removal,
                protect,
                current: Generation {
                    instance: row.current.instance.clone(),
                    naming_id: row.current.naming_id.clone(),
                    provider: row.current.provider.clone(),
                    destination: recorded.destination,
                    version: row.current.version,
                    access,
                    secret_inputs: recorded.secret_inputs,
                    permission_text: recorded.permission_text,
                    inputs,
                    attrs: Some(attrs),
                    encrypted_attrs,
                    upstream,
                },
                ..row.clone()
            }
        }
        (
            Some(row),
            Transition::Record {
                recorded,
                inputs,
                upstream,
                on_removal,
                protect,
            },
        ) if row.status == Live => Row {
            links: recorded.links,
            default_provider: recorded.default_provider,
            on_removal,
            protect,
            current: Generation {
                destination: recorded.destination,
                secret_inputs: recorded.secret_inputs,
                permission_text: recorded.permission_text,
                inputs,
                upstream,
                ..row.current.clone()
            },
            ..row.clone()
        },
        (Some(row), Transition::Drop { instance })
            if row.retired.iter().any(|old| old.instance == instance) =>
        {
            let mut next = row.clone();
            next.retired.retain(|old| old.instance != instance);
            next
        }
        (Some(row), Transition::Delete) if !row.protect => Row {
            status: Pending(Step::Delete),
            ..row.clone()
        },
        (Some(row), Transition::Forget) if !row.protect && row.retired.is_empty() => {
            return Ok(None);
        }
        (row, transition) => return Err(illegal(row, &transition)),
    };
    let mut row = row;
    row.approval = None;
    Ok(Some(row))
}

/// One acquisition. Its store-specific guard owns the stage and fence,
/// and dropping it releases ownership.
pub type Lock = Box<dyn StateWriter>;

impl dyn StateWriter {
    /// Finish releasing the stage on success or failure, while the command
    /// still has a running executor to drive any remote request.
    pub async fn run<T>(self: Box<Self>, work: impl AsyncFnOnce(&Self) -> Result<T>) -> Result<T> {
        let result = work(&*self).await;
        if let Err(error) = self.release().await {
            return Err(match result {
                Ok(_) => error.context("operation completed but unlocking the stage failed"),
                Err(original) => original.context(format!("stage unlock also failed: {error}")),
            });
        }
        result
    }
}

fn local_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed).to_string()
}

/// A string discriminator prevents even a deserialize/serialize round trip
/// through a reader that expects a u32 and silently drops unknown fields.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ArchiveFormat {
    #[serde(rename = "protected-v3")]
    Protected,
    #[serde(rename = "protected-v2")]
    ProtectedV2,
    #[serde(untagged)]
    Plain(u32),
}

/// A portable copy of a single stage. Only restore trusted snapshots, as
/// the rows tell the next deploy which cloud resources it owns.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StateArchive {
    pub format: ArchiveFormat,
    pub stack: String,
    pub stage: String,
    pub rows: BTreeMap<String, Row>,
    pub outputs: Option<Sealed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<WrappedKey>,
}

impl StateArchive {
    pub fn digest(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        self.check(&self.stack, &self.stage)?;
        let mut archive = serde_json::to_value(self)?;
        archive.sort_all_objects();
        let hash = crate::seal::hex(&Sha256::digest(serde_json::to_vec(&archive)?));
        Ok(format!("{}:{hash}", self.stage))
    }

    pub fn obsolete_format() -> Error {
        Error::invalid(
            "unsupported state format protected-v2. This unreleased format cannot be converted. Use the build that wrote it to tear down the stage and recreate it with this version, or recover from a trusted pre-v2 backup",
        )
    }

    pub fn set_key(&mut self, key: WrappedKey) {
        self.key = Some(key);
        self.format = ArchiveFormat::Protected;
    }

    /// Take under the stage lock when a consistent copy is needed.
    pub async fn read(store: &dyn StateStore, stack: &str, stage: &str) -> Result<Self> {
        let mut archive = Self::empty(stack, stage);
        archive.rows = Row::index(store.list(stack, stage).await?)?;
        archive.outputs = store.outputs(stack, stage).await?;
        if let Some(key) = store.wrapped_key(stack, stage).await? {
            archive.set_key(key);
        }
        Ok(archive)
    }

    pub fn empty(stack: &str, stage: &str) -> Self {
        Self {
            format: ArchiveFormat::Plain(1),
            stack: stack.into(),
            stage: stage.into(),
            rows: BTreeMap::new(),
            outputs: None,
            key: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.outputs.is_none() && self.key.is_none()
    }

    pub fn check(&self, stack: &str, stage: &str) -> Result<()> {
        match (self.format, &self.key) {
            (ArchiveFormat::Plain(1), None) | (ArchiveFormat::Protected, Some(_)) => {}
            (ArchiveFormat::ProtectedV2, _) => return Err(Self::obsolete_format()),
            (ArchiveFormat::Protected, None) => return Err(Self::missing_key()),
            (ArchiveFormat::Plain(1), Some(_)) => return Err(Self::older_writer()),
            _ => {
                return Err(Error::invalid(
                    "unsupported archive format. Use the deployer that wrote this archive or restore a complete backup",
                ));
            }
        }
        if self.stack != stack || self.stage != stage {
            return Err(Error::invalid(
                "the archive stack or stage does not match. Select its original stack and stage",
            ));
        }
        crate::Document::empty(stack, stage).check()?;
        Self::check_rows(&self.rows)
    }

    pub fn missing_key() -> Error {
        Error::invalid("missing stage key record. Restore the complete stage from a trusted backup")
    }

    pub fn older_writer() -> Error {
        Error::invalid(
            "old or missing format information beside a stage key. Stop any older deployer, restore a complete protected backup and rotate any exposed secrets",
        )
    }

    pub fn refusals(
        rows: &BTreeMap<String, Row>,
        generates: impl Fn(&Row) -> bool,
    ) -> BTreeMap<String, String> {
        let mut problems = BTreeMap::new();
        let mut instances = BTreeMap::new();
        for (id, row) in rows {
            for instance in std::iter::once(row.current.instance())
                .chain(row.retired.iter().map(Retired::instance))
            {
                if instance.is_empty() {
                    problems.insert(id.clone(), "a generation has no instance ID".to_owned());
                } else if let Some(other) = instances.insert(instance, id) {
                    for name in [other, id] {
                        problems.insert(
                            name.clone(),
                            format!("repeated generation instance in {other} and {id}"),
                        );
                    }
                }
            }
            if let Some(error) = std::iter::once(row.current.provider())
                .chain(row.retired.iter().map(Retired::provider))
                .find_map(|config| config.check().err())
            {
                problems.insert(id.clone(), error.to_string());
            } else if row.kind.is_empty() {
                problems.insert(id.clone(), "the resource type is missing".into());
            } else if let Some(problem) = row.checkpoint_problem() {
                problems.insert(id.clone(), problem.into());
            } else if generates(row) {
                if matches!(row.status, Status::Live | Status::Pending(Step::Update))
                    && row.current.encrypted_attrs.is_none()
                {
                    problems.insert(
                        id.clone(),
                        "the generator is missing its encrypted attributes".into(),
                    );
                }
                if row.status == Status::Pending(Step::Create)
                    && row.retired.is_empty()
                    && let Some(other) = rows.values().find(|other| {
                        other.id != row.id
                            && other.confirmed_reference(id)
                            && !row.in_cycle_with(other, rows)
                    })
                {
                    problems.insert(
                        id.clone(),
                        format!(
                            "{} refers to an unconfirmed first create of this generator",
                            other.id
                        ),
                    );
                }
            }
        }
        problems
    }

    pub fn forget_question(&self, id: &str, refused: bool, generator: bool) -> Result<String> {
        let row = self
            .rows
            .get(id)
            .ok_or_else(|| Error::invalid("no such resource in state"))?;
        let stage = &self.stage;
        if !refused && (row.protect() || row.status() != Status::Live || !row.retired().is_empty())
        {
            return Err(Error::conflict(format!(
                "cannot forget protected or unfinished resource {id}. Lift protection in the program and run cargo spelter deploy --stage {stage} to finish outstanding work"
            )));
        }
        let mut question = format!(
            "Forget {id} ({}) in stage {stage}? Its current and retired objects, if any, stay in place and will no longer be managed.",
            row.kind()
        );
        if generator {
            question.push_str(" Its credential stays live until you revoke it.");
        }
        for other in self
            .rows
            .values()
            .filter(|r| r.id() != id && r.references().any(|name| name == id))
        {
            let name = other.id();
            if !refused {
                return Err(Error::conflict(format!(
                    "{name} still depends on {id}. Remove the dependency and run cargo spelter deploy --stage {stage} first"
                )));
            }
            if generator {
                question.push_str(&format!(" {name} refers to {id}. If still declared, the missing generator will block planning. Run cargo spelter state delete {name} --stage {stage} and then cargo spelter deploy --adopt --stage {stage} to reconnect it."));
            } else {
                question.push_str(&format!(" {name} refers to {id}. If still declared, the plan will show a create for {id} and any change to {name}."));
            }
        }
        question.push_str(" Continue?");
        Ok(question)
    }

    pub fn check_rows(rows: &BTreeMap<String, Row>) -> Result<()> {
        for (id, row) in rows {
            if id != &row.id || crate::invalid_id(id).is_some() {
                return Err(Error::invalid(format!(
                    "cannot identify archive row {id:?}. Restore the complete stage from a trusted backup"
                )));
            }
        }
        Ok(())
    }
}

/// A place to keep state. Implement it to store state somewhere shared, so
/// a team and its CI deploy from the same record.
///
/// Return a private [`StateWriter`] from [`lock`](Self::lock). Bind it to this
/// store, stack and stage for its entire life. A remote lock request sends
/// the stack and stage and receives an opaque fence. Each write sends those
/// three values, the operation and its payload (row, ID, outputs, row map,
/// archive or nothing for clear). Release sends the same three values.
/// The server must check ownership atomically with each mutation, including
/// release, and reject superseded writers even after another acquisition.
/// A dedicated locked database session can itself serve as the fence.
pub trait StateStore: Send + Sync + 'static {
    /// Public address of the exact state store for a saved deployment.
    /// Never include credentials. Ordinary in-process deployments need no address.
    fn address(&self) -> Result<String> {
        Err(Error::invalid(
            "this state store does not support saved plans",
        ))
    }

    /// Take the stage for one deploy. Fails at once if another deploy holds
    /// it: two deploys of one stage must not run at the same time.
    fn lock<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Lock>>;

    /// Release a lock abandoned by a dead process. Only stores with an
    /// explicit, checkable ownership token can support this.
    fn unlock<'a>(
        &'a self,
        _stack: &'a str,
        _stage: &'a str,
        _owner: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async {
            Err(Error::invalid(
                "this store does not support manual unlocking",
            ))
        })
    }

    /// Every row of a stage.
    fn list<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Vec<Row>>>;

    /// The stage's client-side key envelope, if any.
    fn wrapped_key<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<WrappedKey>>>;

    /// The outputs the program reported on the last deploy. Secrets are
    /// fingerprints.
    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Sealed>>>;

    /// The stages of a stack that have state.
    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>>;
}

/// Exclusive access to the stage acquired by [`StateStore::lock`].
/// Never take a destination or fence from the caller. In particular,
/// validate an archive against the held stage before installing it.
pub trait StateWriter: Send + Sync + 'static {
    /// Remote guards can await release. Keep a drop fallback for cancellation.
    fn release(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Prepare a stage removal under the source lock. Reject unsupported
    /// transfers now. Only remove the rows and outputs when the caller
    /// awaits the future after verifying the destination.
    fn prepare_clear(&self) -> Result<BoxFuture<'_, Result<()>>> {
        Err(Error::invalid("this store cannot clear a migrated stage"))
    }

    /// Atomically publish one envelope, preserving rows and outputs.
    fn put_key<'a>(&'a self, _key: &'a WrappedKey) -> BoxFuture<'a, Result<()>> {
        Box::pin(async {
            Err(Error::invalid(
                "this state store does not support stage keys",
            ))
        })
    }

    /// Atomically install a complete stage, including its envelope.
    fn replace_stage<'a>(&'a self, _archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(async {
            Err(Error::invalid(
                "this state store does not support atomic stage replacement",
            ))
        })
    }

    /// Atomically install an archive in an empty stage under its lock.
    fn restore<'a>(&'a self, _archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(async {
            Err(Error::invalid(
                "this state store does not support importing an archive",
            ))
        })
    }

    /// Atomically replace a stage's rows under its lock. Renames can move
    /// several identities and their dependencies in one operation.
    fn replace_rows<'a>(&'a self, _rows: &'a BTreeMap<String, Row>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async {
            Err(Error::invalid(
                "this state store does not support atomic resource renames",
            ))
        })
    }

    /// Write one row, replacing any earlier one.
    fn put<'a>(&'a self, row: &'a Row) -> BoxFuture<'a, Result<()>>;

    /// Remove one row. Removing a missing row succeeds.
    fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>>;

    /// Record the outputs, or clear them with `None`.
    fn put_outputs<'a>(&'a self, outputs: Option<&'a Sealed>) -> BoxFuture<'a, Result<()>>;
}

fn busy(stack: &str, stage: &str) -> Error {
    Error::conflict(format!(
        "another deploy of {stack} stage {stage} is running; wait for it to finish"
    ))
}

struct StageFileLock(std::fs::File);

impl Drop for StageFileLock {
    fn drop(&mut self) {
        // A fork on another thread can briefly keep a copy of the open file.
        // Unlock on scope exit even while that child is waiting to exec.
        // Closing the last descriptor still releases the lock after a crash.
        let _ = self.0.unlock();
    }
}

fn lock_file(file: std::fs::File, stack: &str, stage: &str) -> Result<StageFileLock> {
    match file.try_lock() {
        Ok(()) => Ok(StageFileLock(file)),
        Err(std::fs::TryLockError::WouldBlock) => Err(busy(stack, stage)),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(Error::from(error).context(format!("locking {stack} stage {stage}")))
        }
    }
}

/// State on the local disk, one JSON file per resource:
/// `.spelter/state/{stack}/{stage}/resources/{id}.json`.
///
/// This is the default. It suits one person; a team needs a shared store.
/// On Windows the directory entry is not flushed after a rename.
#[derive(Clone)]
pub struct LocalState {
    root: PathBuf,
    writers: Arc<Mutex<LocalOwners>>,
}

type LocalOwners = BTreeMap<StageKey, (String, StageFileLock)>;

struct LocalGuard {
    store: LocalState,
    key: StageKey,
    token: String,
}

impl LocalGuard {
    fn check(&self) -> Result<std::sync::MutexGuard<'_, LocalOwners>> {
        let owners = self.store.owners();
        if owners
            .get(&self.key)
            .is_none_or(|(owner, _)| owner != &self.token)
        {
            return Err(Error::conflict(format!(
                "lost lock for {}/{}",
                self.key.0, self.key.1
            )));
        }
        Ok(owners)
    }

    fn writing(&self) -> Result<std::sync::MutexGuard<'_, LocalOwners>> {
        let owners = self.check()?;
        if let Some(archive) = self.store.restoring(&self.key.0, &self.key.1)? {
            self.store.finish_restore(&archive)?;
        }
        Ok(owners)
    }
}

impl Drop for LocalGuard {
    fn drop(&mut self) {
        if let Ok(mut owners) = self.check() {
            owners.remove(&self.key);
        }
    }
}

// This is deliberately not a Row. A reader predating protected state must
// fail to list even a stage that holds only an envelope or outputs.
const MARKER: &str = "$format.json";
const PROTECTED: &[u8] = br#""protected-v3""#;

fn decode_state<T: serde::de::DeserializeOwned>(path: &Path, bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|_| {
        Error::invalid(format!(
            "damaged {}. Restore a complete stage backup",
            path.display()
        ))
    })
}

impl LocalState {
    fn marker(&self, stack: &str, stage: &str) -> PathBuf {
        self.stage_directory(stack, stage)
            .join("resources")
            .join(MARKER)
    }

    fn marked(&self, stack: &str, stage: &str) -> Result<bool> {
        let path = self.marker(stack, stage);
        let marked = match std::fs::read(&path) {
            Ok(bytes) if bytes == PROTECTED => true,
            Ok(bytes) if bytes == br#""protected-v2""# => {
                return Err(StateArchive::obsolete_format());
            }
            Ok(_) => {
                return Err(Error::invalid(format!(
                    "unsupported state format in {}. Check the deployer version or restore a complete backup",
                    path.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        Ok(marked)
    }

    fn protected(&self, stack: &str, stage: &str) -> Result<bool> {
        let marked = self.marked(stack, stage)?;
        match (
            marked,
            self.stage_directory(stack, stage)
                .join("key.json")
                .try_exists()?,
        ) {
            (true, false) => Err(StateArchive::missing_key().context("missing key.json")),
            (false, true) => {
                Err(StateArchive::older_writer().context("missing resources/$format.json"))
            }
            _ => Ok(marked),
        }
    }

    fn read_wrapped_key(&self, stack: &str, stage: &str) -> Result<Option<WrappedKey>> {
        if let Some(archive) = self.restoring(stack, stage)? {
            return Ok(archive.key);
        }
        if !self.protected(stack, stage)? {
            return Ok(None);
        }
        let path = self.stage_directory(stack, stage).join("key.json");
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        Ok(Some(decode_state(&path, &bytes)?))
    }

    fn read_outputs(&self, stack: &str, stage: &str) -> Result<Option<Sealed>> {
        if let Some(archive) = self.restoring(stack, stage)? {
            return Ok(archive.outputs);
        }
        self.protected(stack, stage)?;
        self.output_file(stack, stage)
    }

    fn output_file(&self, stack: &str, stage: &str) -> Result<Option<Sealed>> {
        let path = self.stage_directory(stack, stage).join("outputs.json");
        match std::fs::read(&path) {
            Ok(contents) => Ok(Some(decode_state(&path, &contents)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn read_list(&self, stack: &str, stage: &str) -> Result<Vec<Row>> {
        if let Some(archive) = self.restoring(stack, stage)? {
            return Ok(archive.rows.into_values().collect());
        }
        self.protected(stack, stage)?;
        if let Some(rows) = self.snapshot(stack, stage)? {
            return Ok(rows.into_values().collect());
        }
        self.resource_files(stack, stage)
    }

    fn resource_files(&self, stack: &str, stage: &str) -> Result<Vec<Row>> {
        let directory = self.stage_directory(stack, stage).join("resources");
        let mut rows = Vec::new();
        for path in read_directory(&directory)? {
            if path.file_name().is_some_and(|s| s == MARKER)
                || path.extension().is_none_or(|extension| extension != "json")
            {
                continue;
            }
            let contents = std::fs::read(&path)?;
            let row: Row = decode_state(&path, &contents)?;
            let legacy = row.id.replace('/', "__");
            if path != directory.join(row_filename(&row.id))
                && !(legacy.contains("___") && path == directory.join(format!("{legacy}.json")))
            {
                return Err(Error::invalid(format!(
                    "the resource ID in {} does not match the file name. Restore a complete stage backup",
                    path.display()
                )));
            }
            rows.push(row);
        }
        Ok(rows)
    }

    fn owners(&self) -> std::sync::MutexGuard<'_, LocalOwners> {
        self.writers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// State under `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        LocalState {
            root: root.into(),
            writers: Arc::default(),
        }
    }

    /// State under `$SPELTER_DIR/state`, or `.spelter/state` in the working
    /// directory.
    pub fn from_env() -> Self {
        let directory = std::env::var_os("SPELTER_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".spelter"));
        LocalState::new(directory.join("state"))
    }

    fn acquire(&self, stack: &str, stage: &str) -> Result<StageFileLock> {
        let directory = self.stage_directory(stack, stage);
        ensure_directory(&directory)?;
        let path = directory.join("lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening the lock file {}", path.display()))?;
        file.sync_all()?;
        sync_parent(&path)?;
        lock_file(file, stack, stage)
    }

    pub async fn prepare_scratch(
        &self,
        stack: &str,
        stage: &str,
        incompatible: impl AsyncFnOnce(&StateArchive) -> Result<bool>,
    ) -> Result<bool> {
        crate::Document::empty(stack, stage).check()?;
        let _held = self.acquire(stack, stage)?;
        let directory = self.stage_directory(stack, stage);
        let mut archive = StateArchive::empty(stack, stage);
        let raw = Row::index(self.resource_files(stack, stage)?)?;
        let migration = self.snapshot(stack, stage)?;
        let restoring = self.restoring(stack, stage)?;
        let mut local = true;
        for rows in std::iter::once(&raw)
            .chain(migration.as_ref())
            .chain(restoring.as_ref().map(|a| &a.rows))
        {
            for row in rows.values() {
                let remote = !row.current.provider.local
                    || row.retired.iter().any(|old| !old.provider.local);
                local &= !remote;
                if remote && row.kind() != crate::ACTION {
                    return Err(Error::conflict(format!(
                        "{} names a remote resource",
                        row.id
                    )));
                }
            }
            if let Some((id, reason)) = StateArchive::refusals(rows, |_| false).first_key_value() {
                return Err(Error::invalid(format!("{id}: {reason}")));
            }
        }
        let missing = !directory.join("key.json").try_exists()?;
        let marked = self.marked(stack, stage)?;
        archive.outputs = self.output_file(stack, stage)?;
        archive.rows = migration.unwrap_or(raw);
        if !missing && let Some(key) = self.read_wrapped_key(stack, stage)? {
            archive.set_key(key);
        }
        let archive = restoring.unwrap_or(archive);
        if !(missing && marked && archive.key.is_none() || incompatible(&archive).await?) {
            return Ok(false);
        }
        if !local {
            return Err(Error::invalid(
                "the cache contains a generation without a local provider",
            ));
        }
        self.write_archive(&StateArchive::empty(stack, stage))?;
        Ok(true)
    }

    fn stage_directory(&self, stack: &str, stage: &str) -> PathBuf {
        self.root.join(stack).join(stage)
    }

    fn restoring(&self, stack: &str, stage: &str) -> Result<Option<StateArchive>> {
        let path = self.stage_directory(stack, stage).join("restore.json");
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(Error::from(err).context(format!("reading {}", path.display()))),
        };
        let damaged = || {
            format!(
                "cannot recover {}. Preserve the journal and restore the complete stage from a trusted backup before deploying",
                path.display()
            )
        };
        let archive: StateArchive =
            serde_json::from_slice(&bytes).map_err(|_| Error::invalid(damaged()))?;
        archive.check(stack, stage).with_context(damaged)?;
        Ok(Some(archive))
    }

    fn has_state(&self, stack: &str, stage: &str) -> Result<bool> {
        if let Some(archive) = self.restoring(stack, stage)? {
            return Ok(!archive.is_empty());
        }
        let directory = self.stage_directory(stack, stage);
        if self.protected(stack, stage)? || directory.join("outputs.json").try_exists()? {
            return Ok(true);
        }
        if let Some(rows) = self.snapshot(stack, stage)? {
            return Ok(!rows.is_empty());
        }
        Ok(read_directory(&directory.join("resources"))?
            .iter()
            .any(|path| path.extension().is_some_and(|ext| ext == "json")))
    }

    fn write_outputs(&self, stack: &str, stage: &str, outputs: Option<&Sealed>) -> Result<()> {
        let path = self.stage_directory(stack, stage).join("outputs.json");
        match outputs {
            Some(outputs) => write_atomically(&path, &serde_json::to_vec_pretty(outputs)?),
            None => remove_if_present(&path),
        }
    }

    fn write_key(&self, stack: &str, stage: &str, key: Option<&WrappedKey>) -> Result<()> {
        let path = self.stage_directory(stack, stage).join("key.json");
        match key {
            Some(key) => write_atomically(&path, &serde_json::to_vec(key)?),
            None => remove_if_present(&path),
        }
    }

    fn write_archive(&self, archive: &StateArchive) -> Result<()> {
        let path = self
            .stage_directory(&archive.stack, &archive.stage)
            .join("restore.json");
        write_atomically(&path, &serde_json::to_vec(archive)?).with_context(|| {
            format!(
                "writing {}. Check disk space and permissions, then retry",
                path.display()
            )
        })?;
        // The journal is now the authoritative stage. A failed materialization
        // is retried under the lock before the next write.
        let _ = self.finish_restore(archive);
        Ok(())
    }

    fn finish_restore(&self, archive: &StateArchive) -> Result<()> {
        let (stack, stage) = (&archive.stack, &archive.stage);
        let marker = self.marker(stack, stage);
        if archive.key.is_some() {
            write_atomically(&marker, PROTECTED)?;
        } else {
            remove_if_present(&marker)?;
        }
        self.install(stack, stage, &archive.rows)?;
        self.write_outputs(stack, stage, archive.outputs.as_ref())?;
        self.write_key(stack, stage, archive.key.as_ref())?;
        remove_if_present(&self.stage_directory(stack, stage).join("restore.json"))
    }

    fn snapshot(&self, stack: &str, stage: &str) -> Result<Option<BTreeMap<String, Row>>> {
        let path = self.stage_directory(stack, stage).join("migration.json");
        match std::fs::read(&path) {
            Ok(bytes) => {
                let rows = decode_state(&path, &bytes)?;
                StateArchive::check_rows(&rows)?;
                Ok(Some(rows))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    // The snapshot is authoritative from its atomic rename until the last
    // file has been installed. Replaying under the stage lock is idempotent.
    fn install(&self, stack: &str, stage: &str, rows: &BTreeMap<String, Row>) -> Result<()> {
        let directory = self.stage_directory(stack, stage);
        let mut keep = std::collections::BTreeSet::new();
        keep.insert(self.marker(stack, stage));
        for (id, row) in rows {
            let path = self.row_path(stack, stage, id);
            write_atomically(&path, &serde_json::to_vec_pretty(row)?)?;
            keep.insert(path);
        }
        for path in read_directory(&directory.join("resources"))? {
            if path.extension().is_some_and(|ext| ext == "json") && !keep.contains(&path) {
                remove_if_present(&path)?;
            }
        }
        remove_if_present(&directory.join("migration.json"))
    }

    fn row_path(&self, stack: &str, stage: &str, id: &str) -> PathBuf {
        self.stage_directory(stack, stage)
            .join("resources")
            .join(row_filename(id))
    }

    fn migrate_filenames(&self, stack: &str, stage: &str) -> Result<()> {
        for path in read_directory(&self.stage_directory(stack, stage).join("resources"))? {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(".json") || !name.contains("___") {
                continue;
            }
            let row: Row = decode_state(&path, &std::fs::read(&path)?)?;
            let next = self.row_path(stack, stage, &row.id);
            if crate::invalid_id(&row.id).is_some()
                || name != format!("{}.json", row.id.replace('/', "__"))
                || next.try_exists()?
            {
                return Err(Error::conflict(format!(
                    "cannot resolve the state file {} for {}. Restore a complete stage backup",
                    path.display(),
                    row.id
                )));
            }
            std::fs::rename(path, &next)?;
            sync_parent(&next)?;
        }
        Ok(())
    }
}

fn row_filename(id: &str) -> String {
    use sha2::{Digest, Sha256};

    const MAX_FILENAME_BYTES: usize = 255;
    let flat = id.replace('/', "__");
    let ambiguous = id.contains("__") || flat.contains("___");
    if !ambiguous && flat.len() + ".json.tmp".len() <= MAX_FILENAME_BYTES {
        return format!("{flat}.json");
    }
    let digest = crate::naming::base32(&Sha256::digest(id.as_bytes()));
    format!("~{digest}.json")
}

// A synced file is insufficient if a crash can still lose its directory
// entry. Rust exposes directory fsync on Unix.
fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let directory = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        std::fs::File::open(directory)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn ensure_directory(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() || path.try_exists()? {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        ensure_directory(parent)?;
    }
    std::fs::create_dir_all(path)?;
    sync_parent(path)
}

fn write_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        ensure_directory(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(contents)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)?;
    sync_parent(path)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => sync_parent(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn read_directory(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        paths.push(entry?.path());
    }
    paths.sort();
    Ok(paths)
}

impl StateStore for LocalState {
    fn wrapped_key<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<WrappedKey>>> {
        Box::pin(async move { self.read_wrapped_key(stack, stage) })
    }

    fn address(&self) -> Result<String> {
        let path = std::path::absolute(&self.root)?;
        let mut existing = path.as_path();
        while !existing.try_exists()? {
            existing = existing
                .parent()
                .ok_or_else(|| Error::invalid("invalid state path"))?;
        }
        let resolved = existing.canonicalize()?.join(path.strip_prefix(existing)?);
        Ok(format!(
            "file://{}",
            resolved
                .to_str()
                .ok_or_else(|| Error::invalid("state path is not UTF-8"))?
                .trim_end_matches('/')
        ))
    }

    fn lock<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Lock>> {
        Box::pin(async move {
            let directory = self.stage_directory(stack, stage);
            let held = self.acquire(stack, stage)?;
            // Only the lock holder can know these are abandoned writes.
            for dir in [&directory, &directory.join("resources")] {
                for path in read_directory(dir)? {
                    if path
                        .file_name()
                        .is_some_and(|name| name.as_encoded_bytes().ends_with(b".json.tmp"))
                        && !path.is_dir()
                    {
                        remove_if_present(&path)?;
                    }
                }
            }
            if let Some(archive) = self.restoring(stack, stage)? {
                self.finish_restore(&archive)?;
            }
            self.protected(stack, stage)?;
            if let Some(rows) = self.snapshot(stack, stage)? {
                self.install(stack, stage, &rows)?;
            }
            self.migrate_filenames(stack, stage)?;
            let token = local_token();
            let key = key(stack, stage);
            self.owners().insert(key.clone(), (token.clone(), held));
            Ok(Box::new(LocalGuard {
                store: self.clone(),
                key,
                token,
            }) as Lock)
        })
    }

    fn list<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(async move { self.read_list(stack, stage) })
    }

    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Sealed>>> {
        Box::pin(async move { self.read_outputs(stack, stage) })
    }

    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let mut stages = Vec::new();
            for path in read_directory(&self.root.join(stack))? {
                if path.is_dir()
                    && let Some(stage) = path.file_name().and_then(|name| name.to_str())
                    && self.has_state(stack, stage)?
                {
                    stages.push(stage.to_owned());
                }
            }
            Ok(stages)
        })
    }
}

impl StateWriter for LocalGuard {
    fn put_key<'a>(&'a self, key: &'a WrappedKey) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _writer = self.writing()?;
            let (stack, stage) = &self.key;
            if self.store.protected(stack, stage)? {
                return self.store.write_key(stack, stage, Some(key));
            }
            let mut archive = StateArchive::empty(stack, stage);
            archive.rows = Row::index(self.store.read_list(stack, stage)?)?;
            archive.outputs = self.store.read_outputs(stack, stage)?;
            archive.set_key(key.clone());
            self.store.write_archive(&archive)
        })
    }

    fn replace_stage<'a>(&'a self, archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _writer = self.writing()?;
            archive.check(&self.key.0, &self.key.1)?;
            self.store.write_archive(archive)
        })
    }

    fn prepare_clear(&self) -> Result<BoxFuture<'_, Result<()>>> {
        Ok(Box::pin(async move {
            let _writer = self.writing()?;
            let (stack, stage) = &self.key;
            self.store.write_archive(&StateArchive::empty(stack, stage))
        }))
    }

    fn restore<'a>(&'a self, archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _writer = self.writing()?;
            let (stack, stage) = &self.key;
            archive.check(stack, stage)?;
            if self.store.has_state(stack, stage)? {
                return Err(Error::conflict("the destination stage already has state"));
            }
            self.store.write_archive(archive)
        })
    }

    fn replace_rows<'a>(&'a self, rows: &'a BTreeMap<String, Row>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _writer = self.writing()?;
            let (stack, stage) = &self.key;
            StateArchive::check_rows(rows)?;
            // Old readers consult migration.json before listing resources.
            // Keep protected migrations behind the archive format barrier.
            if let Some(key) = self.store.read_wrapped_key(stack, stage)? {
                let mut archive = StateArchive::empty(stack, stage);
                archive.set_key(key);
                archive.rows = rows.clone();
                archive.outputs = self.store.read_outputs(stack, stage)?;
                return self.store.write_archive(&archive);
            }
            let path = self
                .store
                .stage_directory(stack, stage)
                .join("migration.json");
            write_atomically(&path, &serde_json::to_vec(rows)?)?;
            self.store.install(stack, stage, rows)
        })
    }

    fn put<'a>(&'a self, row: &'a Row) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _writer = self.writing()?;
            let (stack, stage) = &self.key;
            let path = self.store.row_path(stack, stage, &row.id);
            let contents = serde_json::to_vec_pretty(row)?;
            write_atomically(&path, &contents)
                .with_context(|| format!("writing state file {}", path.display()))
        })
    }

    fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _writer = self.writing()?;
            let (stack, stage) = &self.key;
            remove_if_present(&self.store.row_path(stack, stage, id))
        })
    }

    fn put_outputs<'a>(&'a self, outputs: Option<&'a Sealed>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _writer = self.writing()?;
            let (stack, stage) = &self.key;
            self.store.write_outputs(stack, stage, outputs)
        })
    }
}

type StageKey = (String, String);

#[derive(Default)]
struct Memory {
    rows: BTreeMap<StageKey, BTreeMap<String, Row>>,
    outputs: BTreeMap<StageKey, Sealed>,
    keys: BTreeMap<StageKey, WrappedKey>,
    locked: BTreeMap<StageKey, String>,
}

/// State held in memory, for tests.
#[derive(Clone, Default)]
pub struct MemoryState {
    address: Arc<std::sync::OnceLock<String>>,
    memory: Arc<Mutex<Memory>>,
}

impl MemoryState {
    /// An empty store.
    pub fn new() -> Self {
        MemoryState::default()
    }

    fn writer(
        &self,
        token: &str,
        stack: &str,
        stage: &str,
    ) -> Result<std::sync::MutexGuard<'_, Memory>> {
        let memory = self.memory();
        check_owner(&memory.locked, token, stack, stage)?;
        Ok(memory)
    }

    fn memory(&self) -> std::sync::MutexGuard<'_, Memory> {
        self.memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct MemoryLock {
    token: String,
    store: MemoryState,
    key: StageKey,
}

impl Drop for MemoryLock {
    fn drop(&mut self) {
        let mut memory = self.store.memory();
        if memory.locked.get(&self.key) == Some(&self.token) {
            memory.locked.remove(&self.key);
        }
    }
}

fn key(stack: &str, stage: &str) -> StageKey {
    (stack.to_string(), stage.to_string())
}

fn check_owner(
    owners: &BTreeMap<StageKey, String>,
    token: &str,
    stack: &str,
    stage: &str,
) -> Result<()> {
    if owners
        .get(&key(stack, stage))
        .is_some_and(|owner| owner == token)
    {
        Ok(())
    } else {
        Err(Error::conflict(format!("lost lock for {stack}/{stage}")))
    }
}

impl StateStore for MemoryState {
    fn wrapped_key<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<WrappedKey>>> {
        Box::pin(async move { Ok(self.memory().keys.get(&key(stack, stage)).cloned()) })
    }

    fn unlock<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        owner: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.writer(owner, stack, stage)?
                .locked
                .remove(&key(stack, stage));
            Ok(())
        })
    }

    fn address(&self) -> Result<String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Ok(self
            .address
            .get_or_init(|| {
                format!(
                    "memory://{}/{:?}/{}",
                    std::process::id(),
                    std::time::SystemTime::now(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                )
            })
            .clone())
    }

    fn lock<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Lock>> {
        Box::pin(async move {
            let key = key(stack, stage);
            let mut memory = self.memory();
            if memory.locked.contains_key(&key) {
                return Err(busy(stack, stage));
            }
            let token = local_token();
            memory.locked.insert(key.clone(), token.clone());
            Ok(Box::new(MemoryLock {
                token,
                store: self.clone(),
                key,
            }) as Lock)
        })
    }

    fn list<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(async move {
            Ok(self
                .memory()
                .rows
                .get(&key(stack, stage))
                .map(|rows| rows.values().cloned().collect())
                .unwrap_or_default())
        })
    }

    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Sealed>>> {
        Box::pin(async move { Ok(self.memory().outputs.get(&key(stack, stage)).cloned()) })
    }

    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let store = self.memory();
            let stages: std::collections::BTreeSet<_> = store
                .rows
                .iter()
                .filter(|(_, rows)| !rows.is_empty())
                .map(|(key, _)| key)
                .chain(store.outputs.keys())
                .chain(store.keys.keys())
                .filter(|(name, _)| name == stack)
                .map(|(_, stage)| stage.clone())
                .collect();
            Ok(stages.into_iter().collect())
        })
    }
}

impl Memory {
    fn install(&mut self, key: &StageKey, archive: &StateArchive) {
        self.rows.insert(key.clone(), archive.rows.clone());
        self.outputs.remove(key);
        self.keys.remove(key);
        if let Some(outputs) = &archive.outputs {
            self.outputs.insert(key.clone(), outputs.clone());
        }
        if let Some(record) = &archive.key {
            self.keys.insert(key.clone(), record.clone());
        }
    }
}

impl MemoryLock {
    fn check(&self) -> Result<std::sync::MutexGuard<'_, Memory>> {
        self.store.writer(&self.token, &self.key.0, &self.key.1)
    }
}

impl StateWriter for MemoryLock {
    fn put_key<'a>(&'a self, key: &'a WrappedKey) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.check()?.keys.insert(self.key.clone(), key.clone());
            Ok(())
        })
    }

    fn replace_stage<'a>(&'a self, archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut store = self.check()?;
            archive.check(&self.key.0, &self.key.1)?;
            store.install(&self.key, archive);
            Ok(())
        })
    }

    fn prepare_clear(&self) -> Result<BoxFuture<'_, Result<()>>> {
        Ok(Box::pin(async move {
            let mut store = self.check()?;
            let key = self.key.clone();
            store.rows.remove(&key);
            store.outputs.remove(&key);
            store.keys.remove(&key);
            Ok(())
        }))
    }

    fn restore<'a>(&'a self, archive: &'a StateArchive) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut store = self.check()?;
            archive.check(&self.key.0, &self.key.1)?;
            let key = self.key.clone();
            if store.keys.contains_key(&key)
                || store.outputs.contains_key(&key)
                || store.rows.get(&key).is_some_and(|rows| !rows.is_empty())
            {
                return Err(Error::conflict("the destination stage already has state"));
            }
            store.install(&key, archive);
            Ok(())
        })
    }

    fn replace_rows<'a>(&'a self, rows: &'a BTreeMap<String, Row>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut store = self.check()?;
            StateArchive::check_rows(rows)?;
            store.rows.insert(self.key.clone(), rows.clone());
            Ok(())
        })
    }

    fn put<'a>(&'a self, row: &'a Row) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.check()?
                .rows
                .entry(self.key.clone())
                .or_default()
                .insert(row.id.clone(), row.clone());
            Ok(())
        })
    }

    fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Some(rows) = self.check()?.rows.get_mut(&self.key) {
                rows.remove(id);
            }
            Ok(())
        })
    }

    fn put_outputs<'a>(&'a self, outputs: Option<&'a Sealed>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut memory = self.check()?;
            match outputs {
                Some(outputs) => {
                    memory.outputs.insert(self.key.clone(), outputs.clone());
                }
                None => {
                    memory.outputs.remove(&self.key);
                }
            }
            Ok(())
        })
    }
}

impl<S: StateStore + ?Sized> StateStore for Arc<S> {
    fn address(&self) -> Result<String> {
        (**self).address()
    }

    fn wrapped_key<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<WrappedKey>>> {
        (**self).wrapped_key(stack, stage)
    }

    fn lock<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Lock>> {
        (**self).lock(stack, stage)
    }

    fn unlock<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
        owner: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        (**self).unlock(stack, stage, owner)
    }

    fn list<'a>(&'a self, stack: &'a str, stage: &'a str) -> BoxFuture<'a, Result<Vec<Row>>> {
        (**self).list(stack, stage)
    }

    fn outputs<'a>(
        &'a self,
        stack: &'a str,
        stage: &'a str,
    ) -> BoxFuture<'a, Result<Option<Sealed>>> {
        (**self).outputs(stack, stage)
    }

    fn stages<'a>(&'a self, stack: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        (**self).stages(stack)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Tree;
    use serde_json::json;

    fn generation(instance: &str) -> Attempt {
        Attempt {
            instance: instance.to_string(),
            naming_id: None,
            provider: Default::default(),
            destination: None,
            version: 0,
            secret_inputs: Default::default(),
            inputs: Inputs::default(),
            attrs: None,
            upstream: Vec::new(),
        }
    }

    fn created() -> Row {
        step(
            None,
            Transition::Create {
                default_provider: false,
                id: "Main".to_string(),
                kind: "Test.Thing".to_string(),
                origin: None,
                on_removal: OnRemoval::Delete,
                protect: false,
                generation: generation("one"),
            },
        )
        .unwrap()
        .unwrap()
    }

    fn confirm() -> Transition {
        Transition::Confirm {
            recorded: Recorded::default(),
            access: None,
            encrypted_attrs: None,
            inputs: Inputs::default(),
            attrs: json!({ "name": "main" }),
            upstream: vec!["Base".to_string()],
            on_removal: OnRemoval::Delete,
            protect: false,
        }
    }

    #[test]
    fn a_resource_goes_from_nothing_to_live_and_back() {
        let row = created();
        assert_eq!(row.status, Status::Pending(Step::Create));
        let row = step(Some(&row), confirm()).unwrap().unwrap();
        assert_eq!(row.status, Status::Live);
        assert_eq!(row.current.attrs, Some(json!({ "name": "main" })));

        let row = step(Some(&row), Transition::Delete).unwrap().unwrap();
        assert_eq!(row.status, Status::Pending(Step::Delete));
        assert_eq!(step(Some(&row), Transition::Forget).unwrap(), None);
    }

    /// Every step that starts an attempt records the removal choice it is
    /// given, the program's own word to destroy included: a deploy that
    /// stops part way and is resumed, recreated or replaced must leave
    /// state saying what the program said, since a removal reads it there.
    #[test]
    fn every_attempt_records_the_removal_choice_it_is_given() {
        let live = step(Some(&created()), confirm()).unwrap().unwrap();
        for on_removal in [OnRemoval::Delete, OnRemoval::Retain, OnRemoval::Destroy] {
            let resumed = step(
                Some(&created()),
                Transition::Resume {
                    generation: generation("one"),
                    on_removal,
                    protect: false,
                },
            )
            .unwrap()
            .unwrap();
            assert_eq!(resumed.on_removal(), on_removal, "resume");
            let recreated = step(
                Some(&live),
                Transition::Recreate {
                    generation: generation("one"),
                    on_removal,
                    protect: false,
                },
            )
            .unwrap()
            .unwrap();
            assert_eq!(recreated.on_removal(), on_removal, "recreate");
            let replaced = step(
                Some(&live),
                Transition::Replace {
                    generation: generation("two"),
                    delete_first: false,
                    on_removal,
                },
            )
            .unwrap()
            .unwrap();
            assert_eq!(replaced.on_removal(), on_removal, "replace");
        }
    }

    #[test]
    fn an_update_keeps_the_last_confirmed_record_and_adds_what_it_will_depend_on() {
        let row = step(Some(&created()), confirm()).unwrap().unwrap();
        let updating = step(
            Some(&row),
            Transition::Update {
                protect: false,
                upstream: vec!["Other".to_string()],
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(updating.status, Status::Pending(Step::Update));
        assert_eq!(updating.current.inputs, row.current.inputs);
        assert_eq!(updating.current.attrs, row.current.attrs);
        assert_eq!(updating.current.upstream, ["Base", "Other"]);
    }

    #[test]
    fn a_replacement_retires_the_current_generation_until_it_is_dropped() {
        let row = step(Some(&created()), confirm()).unwrap().unwrap();
        let replacing = step(
            Some(&row),
            Transition::Replace {
                generation: generation("two"),
                delete_first: false,
                on_removal: OnRemoval::Delete,
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(replacing.status, Status::Pending(Step::Replace));
        assert_eq!(replacing.current.instance, "two");
        assert_eq!(replacing.retired.len(), 1);
        assert_eq!(replacing.retired[0].instance, "one");
        assert_eq!(replacing.retired[0].upstream, ["Base"]);

        // A resource with retired generations cannot be forgotten.
        let deleting = step(Some(&replacing), Transition::Delete).unwrap().unwrap();
        assert!(step(Some(&deleting), Transition::Forget).is_err());
        let dropped = step(
            Some(&deleting),
            Transition::Drop {
                instance: "one".to_string(),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(step(Some(&dropped), Transition::Forget).unwrap(), None);
    }

    #[test]
    fn steps_the_lifecycle_does_not_allow_are_refused() {
        let pending = created();
        let live = step(Some(&pending), confirm()).unwrap().unwrap();
        // Nothing to confirm.
        assert!(step(Some(&live), confirm()).is_err());
        // A create that was never confirmed cannot be updated or replaced.
        let update = Transition::Update {
            protect: false,
            upstream: Vec::new(),
        };
        assert!(step(Some(&pending), update).is_err());
        let replace = Transition::Replace {
            generation: generation("two"),
            delete_first: false,
            on_removal: OnRemoval::Delete,
        };
        assert!(step(Some(&pending), replace).is_err());
        // A row cannot be created twice, and a missing row cannot move.
        let create = Transition::Create {
            default_provider: false,
            id: "Main".to_string(),
            kind: "Test.Thing".to_string(),
            origin: None,
            on_removal: OnRemoval::Delete,
            protect: false,
            generation: generation("three"),
        };
        assert!(step(Some(&live), create).is_err());
        let error = step(None, Transition::Delete).unwrap_err().to_string();
        assert_eq!(
            error,
            "spelter bug: `delete` needs a resource that is in state"
        );
        let drop = Transition::Drop {
            instance: "nine".to_string(),
        };
        assert!(step(Some(&live), drop).is_err());
    }

    #[test]
    fn a_row_reads_back_from_its_written_form() {
        let mut confirmation = confirm();
        if let Transition::Confirm { inputs, .. } = &mut confirmation {
            inputs.props = Tree::from(json!({ "size": 3 }));
        }
        let row = step(Some(&created()), confirmation).unwrap().unwrap();
        let written = serde_json::to_value(&row).unwrap();
        assert_eq!(
            written,
            json!({
                "id": "Main",
                "type": "Test.Thing",
                "status": "live",
                "retain": false,
                "current": {
                    "instance": "one",
                    "inputs": { "props": { "size": 3 } },
                    "attrs": { "name": "main" },
                    "upstream": ["Base"],
                },
            })
        );
        assert_eq!(serde_json::from_value::<Row>(written.clone()).unwrap(), row);
        let pending = serde_json::to_value(created()).unwrap();
        assert_eq!(pending["status"], json!({ "pending": "create" }));

        // The program's own word to destroy it is written beside `retain`,
        // and a row written before it existed reads as it was.
        let mut destroying = confirm();
        if let Transition::Confirm { on_removal, .. } = &mut destroying {
            *on_removal = OnRemoval::Destroy;
        }
        let row = step(Some(&created()), destroying).unwrap().unwrap();
        let written = serde_json::to_value(&row).unwrap();
        assert_eq!(
            (&written["retain"], &written["destroy"]),
            (&json!(false), &json!(true))
        );
        assert_eq!(serde_json::from_value::<Row>(written).unwrap(), row);
        assert!(!row.retain());
        let mut old = serde_json::to_value(created()).unwrap();
        old["retain"] = json!(true);
        let old: Row = serde_json::from_value(old).unwrap();
        assert_eq!(old.on_removal(), OnRemoval::Retain);
        assert!(old.retain());
        let mut both = serde_json::to_value(&row).unwrap();
        both["retain"] = json!(true);
        assert!(serde_json::from_value::<Row>(both).is_err());
    }

    /// These stores answer at once, so one poll is enough.
    pub(super) fn block_on<F: std::future::Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(output) => output,
            std::task::Poll::Pending => panic!("the store did not answer at once"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_duplicated_descriptor_does_not_extend_a_finished_deploy() {
        let path = std::env::temp_dir().join(format!("spelter-lock-dup-{}", std::process::id()));
        let file = std::fs::File::create_new(&path).unwrap();
        let next = std::fs::File::options().write(true).open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        // A concurrent child process holds such a reference between fork and exec.
        let child = file.try_clone().unwrap();
        let held = lock_file(file, "app", "prod").unwrap();
        assert!(matches!(
            next.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(held);
        next.try_lock().unwrap();
        drop(child);
    }

    #[test]
    fn breaking_a_live_lock_fences_even_prepared_writes_and_stale_drops() {
        block_on(async {
            let store = MemoryState::new();
            let a = store.lock("app", "prod").await.unwrap();
            let owner = store.memory().locked[&key("app", "prod")].clone();
            let clear = a.prepare_clear().unwrap();
            store.unlock("app", "prod", &owner).await.unwrap();
            let b = store.lock("app", "prod").await.unwrap();
            let live = step(Some(&created()), confirm()).unwrap().unwrap();
            b.put(&live).await.unwrap();
            let output = Tree::from(json!(42));
            b.put_outputs(Some(&output)).await.unwrap();
            for result in [
                a.put(&created()).await,
                a.remove("Main").await,
                a.replace_rows(&BTreeMap::new()).await,
                a.put_outputs(None).await,
                a.restore(&StateArchive::empty("app", "prod")).await,
                clear.await,
            ] {
                assert_eq!(result.unwrap_err().kind(), crate::ErrorKind::Conflict);
            }
            drop(a);
            assert!(store.lock("app", "prod").await.is_err());
            assert_eq!(store.list("app", "prod").await.unwrap(), [live]);
            assert_eq!(store.outputs("app", "prod").await.unwrap(), Some(output));
        });
    }

    #[test]
    fn a_poisoned_writer_registry_still_releases_the_file_lock() {
        let directory = std::env::temp_dir().join(format!("spelter-poison-{}", std::process::id()));
        let store = LocalState::new(&directory);
        let lock = block_on(store.lock("app", "prod")).unwrap();
        let panic = std::panic::catch_unwind(|| {
            let _registry = store.owners();
            panic!("interrupted local write");
        });
        assert!(panic.is_err());
        assert!(store.writers.is_poisoned());
        drop(lock);
        drop(block_on(store.lock("app", "prod")).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn only_one_deploy_holds_a_stage_at_a_time() {
        let directory =
            std::env::temp_dir().join(format!("spelter-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let local = LocalState::new(&directory);
        let memory = MemoryState::new();
        let stores: [&dyn StateStore; 2] = [&memory, &local];
        for store in stores {
            block_on(async {
                let held = store.lock("app", "prod").await.unwrap();
                let error = store.lock("app", "prod").await.err().unwrap();
                assert_eq!(
                    error.to_string(),
                    "another deploy of app stage prod is running; wait for it to finish"
                );
                assert_eq!(error.kind(), crate::ErrorKind::Conflict);
                // Another stage is free.
                store.lock("app", "dev").await.unwrap();
                // Simulate losing the underlying lock with the writer still alive.
                memory.memory().locked.remove(&key("app", "prod"));
                local.writers.lock().unwrap().remove(&key("app", "prod"));
                let _next = store.lock("app", "prod").await.unwrap();
                assert_eq!(
                    held.put(&created()).await.unwrap_err().kind(),
                    crate::ErrorKind::Conflict
                );
                assert!(store.list("app", "prod").await.unwrap().is_empty());
            });
        }
        std::fs::remove_dir_all(&directory).unwrap();
    }
}

#[cfg(test)]
mod fencing {
    use super::{LocalState, MemoryState, key};
    use crate as spelter_core;
    include!("state/fencing.rs");

    #[test]
    fn local_writes_fail_after_losing_the_file_lock() {
        let directory = std::env::temp_dir().join(format!("spelter-fence-{}", std::process::id()));
        let store = LocalState::new(&directory);
        super::tests::block_on(check(&store, "app", "prod", async {
            store
                .writers
                .lock()
                .unwrap()
                .remove(&key("app", "prod"))
                .unwrap();
        }));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn memory_writes_fail_after_manual_unlock() {
        let store = MemoryState::new();
        super::tests::block_on(check(&store, "app", "prod", async {
            let owner = store.memory().locked[&key("app", "prod")].clone();
            store.unlock("app", "prod", &owner).await.unwrap();
        }));
    }
}
