//! The plan: what a deploy will do.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value;
use spelter_core::{Difference, Given, Inputs, Seal, Sealed, Tree};

use crate::Advice;
use crate::seal::{SECRET, UNKNOWN, Veil, Veiled, show};

/// How many objects of one kind a plan names in its text before it counts
/// the rest.
const HANDFUL: usize = 5;

/// The kind of object a line names going, and whether it goes later, for a
/// line a plan may count rather than print: one that names an object
/// without data, here, of a kind its provider gave.
fn countable(line: &Line) -> Option<(bool, &str)> {
    let (later, object) = match line {
        Line::Goes {
            what: Gone::Object(object),
            ..
        } => (false, object),
        Line::OnRemoval(Gone::Object(object)) => (true, object),
        _ => return None,
    };
    if object.loses.is_some() || object.destination.is_some() {
        return None;
    }
    Some((later, object.kind.as_deref()?))
}

/// The one word a plan uses for what it keeps in the cloud and forgets.
const RETAINED: &str = "retained";

/// What a deploy does to one resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Declared and absent, including a confirmed target lost to drift.
    Create,
    /// Declared, not in state, and found in the cloud: taken over and
    /// brought to its declared props.
    Adopt,
    /// Deployed, and its props or what it is given changed.
    Update,
    /// Needs another generation. See [Change::removals] for which objects
    /// will be retained or deleted and when.
    Replace,
    /// Deployed and no longer declared.
    Delete,
    /// No longer declared but marked `retain`: spelter forgets it and the
    /// cloud object stays.
    Forget,
    /// Execute a memoized action.
    Run,
    /// Read a resource without managing it.
    Read,
    /// Unchanged.
    Noop,
}

impl Action {
    /// The one-character marker used in the plan.
    pub fn symbol(self) -> &'static str {
        match self {
            Action::Create | Action::Adopt => "+",
            Action::Update => "~",
            Action::Replace => "±",
            Action::Delete | Action::Forget => "-",
            Action::Run => ">",
            Action::Read => "?",
            Action::Noop => "•",
        }
    }

    /// The past participle, for progress lines.
    pub fn done(self) -> &'static str {
        match self {
            Action::Create => "created",
            Action::Run => "ran",
            Action::Adopt => "adopted",
            Action::Update => "updated",
            Action::Replace => "replaced",
            Action::Delete => "deleted",
            Action::Forget => "retained",
            Action::Read => "read",
            Action::Noop => "unchanged",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Action::Create => "to create",
            Action::Run => "to run",
            Action::Adopt => "to adopt",
            Action::Update => "to update",
            Action::Replace => "to replace",
            Action::Delete => "to delete",
            Action::Forget => "to forget",
            Action::Read => "to read",
            Action::Noop => "unchanged",
        }
    }

    /// How much an action changes: nothing, in place, or a new resource.
    pub(crate) fn weight(self) -> u8 {
        match self {
            Action::Read | Action::Noop => 0,
            Action::Run | Action::Update => 1,
            _ => 2,
        }
    }
}

/// One prop that differs from the last deploy.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PropChange {
    /// Where the value is, for example `tags.team`.
    pub path: String,
    /// The value of the last deploy. A secret reads `<secret>`.
    pub before: Option<Value>,
    /// The new value. A secret reads `<secret>`, and a value that depends
    /// on something not deployed yet reads `<known after deploy>`.
    pub after: Option<Value>,
}

/// How what a resource is given changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantKind {
    /// Newly given.
    Granted,
    /// No longer given.
    Revoked,
    /// Still given, with different permissions or wiring.
    Changed,
}

/// One capability a resource gains, loses or keeps in another form.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GrantChange {
    /// The field that holds the capability.
    pub field: String,
    /// The capability's name, for example `AWS.S3.GetObject`.
    pub capability: String,
    /// What it lets the code do, as a verb.
    pub may: Option<String>,
    /// The resources it is on.
    pub on: Vec<String>,
    /// What happens to it.
    pub kind: GrantKind,
    /// Permissions the binding requests from the host, or the ones being
    /// revoked. Public statements only. Wiring is never part of a grant diff.
    pub allow: Value,
    /// For an in-place policy change, the permissions it replaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_allow: Option<Value>,
}

impl fmt::Display for GrantChange {
    /// `may read Notes`, `may no longer write Notes`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let on = self.on.join(", ");
        match (&self.may, self.kind) {
            (Some(may), GrantKind::Granted) => write!(f, "may {may} {on}"),
            (Some(may), GrantKind::Revoked) => write!(f, "may no longer {may} {on}"),
            (Some(may), GrantKind::Changed) => {
                write!(f, "may {may} {on}, with changed permissions")
            }
            (None, kind) => {
                let verb = match kind {
                    GrantKind::Granted => "is given",
                    GrantKind::Revoked => "is no longer given",
                    GrantKind::Changed => "is given a different",
                };
                write!(f, "{verb} {} ({})", self.field, self.capability)?;
                if !on.is_empty() {
                    write!(f, " on {on}")?;
                }
                Ok(())
            }
        }
    }
}

/// What happens to a generation leaving the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// The provider cannot create a successor beside this object.
    BeforeReplacement,
    /// Cleanup starts once all the desired resources have succeeded.
    AfterDeployment,
    /// Forget the state entry without touching the object.
    Retain,
}

/// A physical generation the deployment will delete or stop managing.
/// Its provider and destination may differ from the new generation.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Removal {
    pub disposition: Disposition,
    pub instance: String,
    #[serde(flatten)]
    pub provider: spelter_core::ProviderConfig,
    pub destination: Option<String>,
    pub target: Option<String>,
}

/// What goes along with a generation that is deleted, or would go with a
/// later removal, as a [`Line`] says it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gone {
    /// What deleting the generation destroys of its own, as its provider
    /// says it: "the data in its volume".
    Loses(String),
    /// An object this stack does not declare, which the service deletes
    /// along with it. Its `destination` is set when it is not the
    /// generation's.
    Object(spelter_core::Inside),
    /// What its provider could not look into, and whatever is there.
    Unseen(spelter_core::Unseen),
    /// What its provider could not look into and leaves where it is: it
    /// deletes the generation so that only what is named goes with it.
    Spared(spelter_core::Unseen),
    /// A controller that acts on the generation's object itself as it
    /// goes, as its provider names it: "finalizer example.org/drop". What
    /// it does is not shown, and nothing is refused for it.
    Acts(String),
}

/// Why a later removal of a resource will be refused, as things stand.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    /// It would delete an object that the stack keeps, as `by`.
    Kept {
        /// The object.
        #[serde(flatten)]
        object: spelter_core::Inside,
        /// The resource of this stack that keeps it.
        by: String,
    },
    /// It would delete an object that holds data, and no deletion that
    /// takes it carries the program's word.
    Data(spelter_core::Inside),
    /// It would delete what could not be looked into, without the
    /// program's word.
    Unseen(spelter_core::Unseen),
    /// It would delete a protected resource, `by`, or `by` is this
    /// resource and protected itself.
    Protected {
        /// The protected resource.
        by: String,
    },
    /// It would wait for ever for an object that would still be there.
    Waits(spelter_core::Inside),
    /// It would delete an object that another stack holds.
    Held(spelter_core::Inside),
}

/// One thing a plan says under a change beside its props, grants and
/// removals. A change holds them in one list, in the order a plan prints
/// them: what goes now, what a later removal will do, content that
/// changes, and what the provider says. Every line is printed.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Line {
    NewSecret,
    /// Goes with a generation that this deploy deletes.
    Goes {
        /// The generation, by instance.
        generation: String,
        /// What goes.
        #[serde(flatten)]
        what: Gone,
    },
    /// Will go when the resource is later removed or its stage destroyed,
    /// as things stand: this deploy changes what that removal does.
    OnRemoval(Gone),
    /// Will stop that later removal, as things stand.
    Stops(Stop),
    /// Content that the provider names by digest, such as a container
    /// image, that this change replaces with other content.
    Changed(String),
    /// What the provider says a reviewer must know about this change that
    /// the differing props do not show.
    Note(String),
}

/// An object that goes with another, in words: its address, where it is
/// when that is elsewhere, and that this stack does not declare it.
fn undeclared(object: &spelter_core::Inside) -> String {
    let mut words = object.address.clone();
    if let Some(place) = &object.destination {
        words.push_str(&format!(" at {place}"));
    }
    words.push_str(", not declared by this stack");
    if let Some(what) = &object.loses {
        words.push_str(&format!(", and {what}"));
    }
    words
}

/// What could not be looked into and stays, in words.
fn spared(what: &spelter_core::Unseen) -> String {
    format!(
        "what could not be looked into stays: {} ({})",
        what.what, what.why
    )
}

/// Why a protected resource is not deleted or replaced, in the words of
/// the refusal and of a plan that foretells it.
pub(crate) fn protected(action: &str) -> String {
    format!("cannot {action} a protected resource")
}

/// What could not be looked into, in words.
fn unseen(what: &spelter_core::Unseen) -> String {
    format!(
        "what could not be looked into: {} ({})",
        what.what, what.why
    )
}

/// An object and where it is, when that is elsewhere.
fn placed(object: &spelter_core::Inside) -> String {
    match &object.destination {
        Some(place) => format!("{} at {place}", object.address),
        None => object.address.clone(),
    }
}

impl Line {
    /// Where the line goes in a change's one list.
    pub(crate) fn order(&self) -> u8 {
        match self {
            Line::Goes { .. } => 0,
            Line::OnRemoval(_) => 1,
            Line::Stops(_) => 2,
            Line::Changed(_) => 3,
            Line::NewSecret | Line::Note(_) => 4,
        }
    }

    /// The line as a plan prints it under a change whose action is
    /// `action`, without color.
    pub fn text(&self, action: Action) -> String {
        match self {
            Line::Goes { what, .. } => match what {
                // The engine never carries anything from one generation to
                // the next, whatever the provider: say so, so a reviewer
                // does not take a replacement for a move.
                Gone::Loses(what) if action == Action::Replace => {
                    format!("this also deletes {what}; none of it is copied to the replacement")
                }
                Gone::Loses(what) => format!("this also deletes {what}"),
                Gone::Object(object) => format!("this also deletes {}", undeclared(object)),
                Gone::Unseen(what) => format!("this also deletes {}", unseen(what)),
                Gone::Spared(what) => {
                    format!("only what is named goes with it, and {}", spared(what))
                }
                Gone::Acts(act) => {
                    format!("its controller acts when it goes: {act}; what that does is not shown")
                }
            },
            Line::OnRemoval(what) => match what {
                Gone::Loses(what) => format!("removing it then also deletes {what}"),
                Gone::Object(object) => {
                    format!("removing it then also deletes {}", undeclared(object))
                }
                Gone::Unseen(what) => format!("removing it then also deletes {}", unseen(what)),
                Gone::Spared(what) => format!(
                    "removing it then takes only what is named, and {}",
                    spared(what)
                ),
                Gone::Acts(act) => format!(
                    "removing it then, its controller acts as it goes: {act}; what that does is not shown"
                ),
            },
            Line::Stops(stop) => match stop {
                Stop::Kept { object, by } => {
                    let mut address = object.address.clone();
                    if let Some(place) = &object.destination {
                        address.push_str(&format!(" at {place}"));
                    }
                    format!(
                        "removing it then is refused: it would also delete {address}, which this stack keeps as {by}"
                    )
                }
                Stop::Data(object) => format!(
                    "removing it then is refused without the program's word: it would also delete {}",
                    undeclared(object)
                ),
                Stop::Unseen(what) => format!(
                    "removing it then is refused without the program's word: it would also delete {}",
                    unseen(what)
                ),
                Stop::Protected { by } => {
                    format!("removing it then is refused: {by}: {}", protected("delete"))
                }
                Stop::Waits(object) => format!(
                    "removing it then is refused: it would wait for ever for {}, which would still be there",
                    placed(object)
                ),
                Stop::Held(object) => format!(
                    "removing it then is refused: it would also delete {}, which is held by {}",
                    placed(object),
                    object.held.as_deref().unwrap_or("another stack")
                ),
            },
            Line::Changed(name) => format!("{name} changed"),
            Line::NewSecret => "Generate a new secret.".into(),
            Line::Note(note) => note.clone(),
        }
    }
}

/// What a deploy does to one resource, and why.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Change {
    /// The resource's ID.
    pub id: String,
    /// Its type, for example `AWS.S3.Bucket`.
    pub kind: String,
    /// The selected configuration, including its local/remote mode.
    #[serde(flatten)]
    pub provider: spelter_core::ProviderConfig,
    /// Public account/region or cluster identity reported by the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    /// The provider's public physical address, when known. Opaque engine
    /// instance IDs are omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Previous logical ID when this deploy moves the object.
    pub renamed_from: Option<String>,
    /// What happens to it.
    pub action: Action,
    /// Applying this change takes ownership of an existing object. A
    /// replacement can also adopt its new target.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub adopting: bool,
    /// True if the action only happens should a value that is not known
    /// yet turn out to differ. The deploy then does this or nothing.
    pub conditional: bool,
    /// The props that differ.
    pub props: Vec<PropChange>,
    /// The capabilities that differ.
    pub grants: Vec<GrantChange>,
    /// Changes in requested permissions including provider-specific grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<crate::AccessChange>,
    /// New deletion protection, only when changing the stored policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protect: Option<bool>,
    /// What becomes of its object when it leaves the stack, only when
    /// this deploy changes what state records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_removal: Option<spelter_core::OnRemoval>,
    /// Number of already displaced generations awaiting cleanup.
    pub leftovers: usize,
    /// Displaced generations first, followed by the current one if removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removals: Vec<Removal>,
    /// What else the plan says about the change, in order: what goes with
    /// a generation it deletes, what a later removal will do, content that
    /// changes and what the provider says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<Line>,
    /// Resources whose deletions this deploy makes before this change's:
    /// each lets go of an object that this change's deletion takes, which
    /// goes only once both are gone, so it goes as the plan says only if
    /// they go first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
}

/// Something a plan shows going with what it deletes, besides what each
/// generation holds of its own: a deletion may take only what the review
/// showed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Going {
    /// Another object, by its destination and address.
    Object(Option<String>, String),
    /// What a provider could not look into, by its identity alone: a read
    /// that gives other reasons for the same thing is the same thing.
    Unseen(String),
    /// A controller that acts on a deleted object itself, by the object's
    /// destination and address and the controller's name.
    Acts(Option<String>, String, String),
}

impl fmt::Display for Going {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Going::Object(None, address) => f.write_str(address),
            Going::Object(Some(place), address) => write!(f, "{address} at {place}"),
            Going::Unseen(what) => write!(f, "what could not be looked into: {what}"),
            Going::Acts(_, address, act) => write!(f, "what {act} on {address} does"),
        }
    }
}

impl Going {
    /// What goes with the generation at `own` and its destination
    /// `place`, from its provider's answer, each with what else must go
    /// for it to go.
    pub(crate) fn of(
        contents: &spelter_core::Contents,
        place: Option<&str>,
        own: &str,
    ) -> Vec<(Going, Vec<Going>)> {
        let mut going = Vec::new();
        for inside in &contents.objects {
            let at = inside
                .destination
                .clone()
                .or_else(|| place.map(str::to_owned));
            let with: Vec<Going> = inside
                .with
                .iter()
                .map(|address| Going::Object(at.clone(), address.clone()))
                .collect();
            let object = Going::Object(at, inside.address.clone());
            // What acts on an object goes as it goes.
            for act in &inside.acts {
                let mut when = with.clone();
                when.push(object.clone());
                going.push((
                    Going::Unseen(spelter_core::Unseen::acting(act, &inside.address).what),
                    when,
                ));
            }
            going.push((object, with));
        }
        going.extend(
            contents
                .unseen
                .iter()
                .map(|unseen| (Going::Unseen(unseen.what.clone()), Vec::new())),
        );
        going.extend(contents.acts.iter().map(|act| {
            (
                Going::Acts(place.map(str::to_owned), own.to_owned(), act.clone()),
                Vec::new(),
            )
        }));
        going
    }
}

impl Change {
    /// Where the generation `generation` of this change is, and its
    /// address: a removal's, or the change's own for an update, whose
    /// generation is the current one, which no removal names.
    pub(crate) fn generation(&self, generation: &str) -> (Option<String>, String) {
        match self
            .removals
            .iter()
            .find(|removal| removal.instance == generation)
        {
            Some(removal) => (
                removal.destination.clone(),
                removal
                    .target
                    .clone()
                    .unwrap_or_else(|| removal.instance.clone()),
            ),
            None => (
                self.destination.clone(),
                self.target.clone().unwrap_or_else(|| generation.to_owned()),
            ),
        }
    }

    pub(crate) fn describe_generation(&mut self, provider: &dyn spelter_core::Provider) {
        if matches!(
            self.action,
            Action::Create | Action::Adopt | Action::Replace
        ) && provider.generates_secrets()
            && !self.lines.contains(&Line::NewSecret)
        {
            self.lines.push(Line::NewSecret);
        }
    }

    /// What the change shows going with the generations it deletes.
    pub(crate) fn going(&self) -> impl Iterator<Item = Going> {
        self.lines.iter().filter_map(|line| {
            let Line::Goes { generation, what } = line else {
                return None;
            };
            let (place, own) = self.generation(generation);
            match what {
                Gone::Object(object) => Some(Going::Object(
                    object.destination.clone().or(place),
                    object.address.clone(),
                )),
                Gone::Unseen(what) => Some(Going::Unseen(what.what.clone())),
                Gone::Acts(act) => Some(Going::Acts(place, own, act.clone())),
                Gone::Loses(_) | Gone::Spared(_) => None,
            }
        })
    }

    /// The change as a review compares it with what applying it plans:
    /// what could not be looked into by what it is, not by the reason a
    /// read gave, which can differ from one read to the next.
    pub(crate) fn compared(&self) -> Change {
        let mut change = self.clone();
        for line in &mut change.lines {
            let unseen = match line {
                Line::Goes {
                    what: Gone::Unseen(unseen) | Gone::Spared(unseen),
                    ..
                }
                | Line::OnRemoval(Gone::Unseen(unseen) | Gone::Spared(unseen))
                | Line::Stops(Stop::Unseen(unseen)) => unseen,
                _ => continue,
            };
            unseen.why.clear();
        }
        change
    }

    fn changes_management(&self) -> bool {
        self.protect.is_some() || self.on_removal.is_some() || self.renamed_from.is_some()
    }

    /// The change as the lines a plan shows for it, with ANSI colors if
    /// `color` is set.
    pub fn render(&self, color: bool) -> String {
        self.render_with(color, Advice::plain)
    }

    /// [`Change::render`], with what to do in the words of `advise`.
    pub fn render_with(&self, color: bool, advise: fn(&Advice) -> String) -> String {
        self.render_in(color, None, advise)
    }

    fn render_in(
        &self,
        color: bool,
        common: Option<&str>,
        advise: fn(&Advice) -> String,
    ) -> String {
        let paint = Paint { color };
        let note = match (self.action, self.conditional) {
            // The same word as everywhere else the plan keeps something.
            (Action::Forget, _) => " retained",
            (Action::Adopt, _) => " exists already",
            _ if self.adopting => " adopting an existing target",
            (_, true) => " if what it depends on changes",
            _ => "",
        };
        let mut text = format!(
            "{} {} {}{}\n",
            paint.action(self.action, self.action.symbol()),
            paint.bold(&self.id),
            paint.dim(&format!("({})", self.kind)),
            paint.dim(note),
        );
        if let Some(name) = &self.provider.name {
            text.push_str(&format!(
                "    provider {}{name}\n",
                if self.provider.local { "local " } else { "" }
            ));
        } else if self.provider.local {
            text.push_str("    provider local\n");
        }
        if let Some(destination) = &self.destination
            && Some(destination.as_str()) != common
        {
            text.push_str(&format!("    destination {destination}\n"));
        }
        if let Some(old) = &self.renamed_from {
            text.push_str(&format!("    renamed from {old}\n"));
        }
        if let Some(protect) = self.protect {
            let verb = if protect { "enable" } else { "disable" };
            text.push_str(&format!("    {verb} deletion protection\n"));
        }
        if let Some(on_removal) = self.on_removal {
            text.push_str(match on_removal {
                spelter_core::OnRemoval::Retain => "    retained on removal\n",
                spelter_core::OnRemoval::Delete => "    deleted on removal\n",
                spelter_core::OnRemoval::Destroy => {
                    "    deleted on removal, with whatever it holds\n"
                }
            });
        }
        if (self.action != Action::Noop || self.changes_management())
            && let Some(target) = &self.target
        {
            text.push_str(&format!(
                "    {}\n",
                paint.dim(&format!("target {target:?}"))
            ));
        }
        let compact = |value: &Value| compact(value, advise);
        for prop in &self.props {
            let before = prop.before.as_ref().map(compact);
            let after = prop.after.as_ref().map(compact);
            let line = match (before, after) {
                (Some(before), Some(after)) => format!("~ {}: {before} → {after}", prop.path),
                (None, Some(after)) => format!("+ {}: {after}", prop.path),
                (Some(before), None) => format!("- {}: {before}", prop.path),
                (None, None) => continue,
            };
            text.push_str(&format!("    {}\n", paint.dim(&line)));
        }
        // A direct deletion already names the current target above.
        let count = match self.action {
            Action::Delete | Action::Forget => self.leftovers,
            _ => self.removals.len(),
        };
        for removal in self.removals.iter().take(count) {
            let when = match removal.disposition {
                Disposition::BeforeReplacement => "delete before replacement",
                Disposition::AfterDeployment => "delete after deployment",
                Disposition::Retain => RETAINED,
            };
            let target = removal.target.as_ref().unwrap_or(&removal.instance);
            let mut line = format!("{when} {target:?}");
            if removal.provider != self.provider {
                if removal.provider.local {
                    line.push_str(" via local");
                }
                let name = removal.provider.name.as_deref().unwrap_or("default");
                line.push_str(&format!(" provider {name}"));
            }
            if removal.destination != self.destination
                && let Some(place) = &removal.destination
            {
                line.push_str(&format!(" at {place}"));
            }
            text.push_str(&format!("    {line}\n"));
        }
        if !self.after.is_empty() {
            text.push_str(&format!(
                "    {}\n",
                paint.dim(&format!(
                    "deleted after {}, which let go of what it takes",
                    self.after.join(", ")
                ))
            ));
        }
        // Each thing is said once, though several generations that go hold
        // the same: one sentence for what goes, under the removals. Many
        // objects of one kind are counted beyond a handful; the plan as
        // data still names each.
        let mut said = Vec::new();
        let mut counted: BTreeMap<(bool, &str), usize> = BTreeMap::new();
        for line in &self.lines {
            if let Some((later, kind)) = countable(line) {
                let seen = counted.entry((later, kind)).or_default();
                *seen += 1;
                if *seen > HANDFUL {
                    continue;
                }
            }
            let words = if self.conditional && matches!(line, Line::NewSecret) {
                "May generate a new secret.".to_owned()
            } else {
                line.text(self.action)
            };
            if said.contains(&words) {
                continue;
            }
            text.push_str(&match line {
                Line::Changed(_) | Line::Note(_) => format!("    {words}\n"),
                _ => format!("    {}\n", paint.red(&words)),
            });
            said.push(words);
        }
        for ((later, kind), count) in counted {
            if count <= HANDFUL {
                continue;
            }
            let more = count - HANDFUL;
            let words = format!(
                "{} {more} more {kind}, not declared by this stack; {}",
                if later {
                    "removing it then also deletes"
                } else {
                    "this also deletes"
                },
                advise(&Advice::EveryOne)
            );
            text.push_str(&format!("    {}\n", paint.red(&words)));
        }
        if let Some(access) = &self.access {
            if access.requires_review && !access.unresolved {
                if access
                    .after
                    .as_ref()
                    .is_some_and(|a| a.additional.is_none())
                {
                    text.push_str("    provider permissions unreported\n");
                } else {
                    text.push_str("    permissions require review\n");
                }
            }
            let empty = Default::default();
            let previous = access.before.as_ref().map_or(&empty, |a| &a.secrets);
            let requested = access.after.as_ref().map_or(&empty, |a| &a.secrets);
            for (mark, diff) in [
                ("-", previous.difference(requested)),
                ("+", requested.difference(previous)),
            ] {
                for secret in diff {
                    text.push_str(&format!(
                        "    {mark} secret {:?} → {}\n",
                        secret.name, secret.pointer
                    ));
                }
            }
            let before = access.before.as_ref().and_then(|a| a.additional.as_ref());
            let after = access.after.as_ref().and_then(|a| a.additional.as_ref());
            let new_without_access = access.before.is_none()
                && after.is_some_and(|v| v.as_object().is_some_and(|m| m.is_empty()));
            if access.unresolved {
                text.push_str("    permissions depend on unresolved inputs\n");
            } else if !new_without_access && !crate::inspection::same_statement(before, after) {
                if let (Some(before), Some(after)) = (before, after) {
                    // Show exactly which provider requests changed, even for
                    // two large policies that would otherwise abbreviate alike.
                    let mut changes = Vec::new();
                    collect(
                        Some(&Tree::from(before.clone())),
                        Some(&Tree::from(after.clone())),
                        "provider access".into(),
                        &mut changes,
                    );
                    for change in changes {
                        let path = change.path;
                        match (change.before, change.after) {
                            (Some(old), Some(new)) => {
                                text.push_str(&format!("    ~ {path}  {old} → {new}\n"))
                            }
                            (None, Some(new)) => text.push_str(&format!("    + {path}  {new}\n")),
                            (Some(old), None) => text.push_str(&format!("    - {path}  {old}\n")),
                            (None, None) => (),
                        }
                    }
                } else {
                    let show = |report: Option<&Value>, present: bool| match report {
                        Some(v) => compact(v),
                        None if present => "unreported".to_owned(),
                        None => "none".to_owned(),
                    };
                    text.push_str(&format!(
                        "    provider access  {} → {}\n",
                        show(before, access.before.is_some()),
                        show(after, access.after.is_some())
                    ));
                }
            }
        }
        for grant in &self.grants {
            let (mark, action) = match grant.kind {
                GrantKind::Granted => ("+", Action::Create),
                GrantKind::Revoked => ("-", Action::Delete),
                GrantKind::Changed => ("~", Action::Update),
            };
            text.push_str(&format!("    {} {grant}\n", paint.action(action, mark)));
            if let Some(previous) = &grant.previous_allow {
                text.push_str(&format!("      {previous} → {}\n", grant.allow));
            } else if !grant.allow.is_null() && !grant.allow.as_array().is_some_and(Vec::is_empty) {
                text.push_str(&format!("      {}\n", grant.allow));
            }
        }
        text
    }
}

/// One declared resource, as the plan decided it.
#[derive(Clone, Debug)]
pub(crate) struct Decided {
    /// Fresh instance to use unless the resolved address belongs to a saved generation.
    pub(crate) instance: String,
    /// For a replacement: delete the old generation first.
    pub(crate) delete_first: bool,
    /// The sealed inputs the decision was made for, if all were known. A
    /// deploy that arrives at the same inputs does what was decided.
    pub(crate) expect: Option<Inputs<Seal>>,
    /// What an update deletes along with it, as its provider foresaw it.
    pub(crate) takes: spelter_core::Contents,
}

/// What the engine keeps from planning so that a deploy does what was
/// planned.
pub(crate) struct Work {
    pub(crate) key: Option<spelter_core::WrappedKey>,
    pub(crate) installing: bool,
    pub(crate) initial_outputs: Option<Sealed>,
    /// A repair replays only the recorded subgraph and preserves stack outputs.
    pub(crate) repair: bool,
    pub(crate) document: spelter_core::Document,
    pub(crate) claims: crate::engine::Claims,
    pub(crate) reserved: crate::graph::Reservations,
    pub(crate) imports: crate::imports::Imports,
    pub(crate) migration: Option<crate::rename::Migration>,
    pub(crate) rows: BTreeMap<String, spelter_core::Row>,
    pub(crate) decided: Vec<Decided>,
    // Plans outlive the resolution pass. Keep no readable credential bytes.
    pub(crate) secret_pins: BTreeMap<String, Sealed>,
}

/// What a deploy will do, resource by resource.
///
/// A plan is a promise. A deploy made from it does what it shows. Where a
/// value was not known when the plan was made and turns out to need more
/// than was shown, the deploy stops before that resource and asks.
#[derive(serde::Serialize)]
pub struct Plan {
    /// The name of the stack.
    pub stack: String,
    /// The stage the plan is for.
    pub stage: String,
    /// One entry per resource, declared ones first in declaration order.
    pub changes: Vec<Change>,
    /// Private output paths awaiting their first authenticated value.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) reseal_outputs: Vec<String>,
    #[serde(
        rename = "partial",
        skip_serializing_if = "Option::is_none",
        serialize_with = "partial"
    )]
    pub(crate) selection: Option<crate::Selection>,
    #[serde(skip)]
    pub(crate) work: Work,
}

fn partial<S: serde::Serializer>(
    scope: &Option<crate::Selection>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(scope.is_some())
}

impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field("stack", &self.stack)
            .field("stage", &self.stage)
            .field("changes", &self.changes)
            .finish_non_exhaustive()
    }
}

const ORDER: [Action; 8] = [
    Action::Run,
    Action::Read,
    Action::Create,
    Action::Adopt,
    Action::Update,
    Action::Replace,
    Action::Delete,
    Action::Forget,
];

impl Plan {
    /// Partial deployments preserve other resources and the stack outputs.
    pub fn is_partial(&self) -> bool {
        self.selection.is_some()
    }

    /// How many resources get this action for certain.
    pub fn count(&self, action: Action) -> usize {
        count(&self.changes, action)
    }

    /// True if applying the plan changes nothing.
    pub fn is_noop(&self) -> bool {
        self.reseal_outputs.is_empty()
            && self.changes.iter().all(|change| {
                matches!(change.action, Action::Read | Action::Noop)
                    && change.removals.is_empty()
                    && !change.changes_management()
            })
    }

    /// The change planned for one resource.
    pub fn change(&self, id: &str) -> Option<&Change> {
        self.changes.iter().find(|change| change.id == id)
    }

    /// The plan as text, with ANSI colors if `color` is set.
    pub fn render(&self, color: bool) -> String {
        self.render_with(color, Advice::plain)
    }

    /// [`Plan::render`], with what to do in the words of `advise`.
    pub fn render_with(&self, color: bool, advise: fn(&Advice) -> String) -> String {
        render_changes(
            &self.changes,
            &self.reseal_outputs,
            color,
            self.is_partial(),
            advise,
        )
    }
}

fn count(changes: &[Change], action: Action) -> usize {
    changes
        .iter()
        .filter(|change| change.action == action && !change.conditional)
        .count()
}

pub(crate) fn render_changes(
    changes: &[Change],
    reseal_outputs: &[String],
    color: bool,
    partial: bool,
    advise: fn(&Advice) -> String,
) -> String {
    let paint = Paint { color };
    let mut text = String::new();
    if partial {
        text.push_str("Partial deployment. Other resources and stack outputs stay unchanged.\n");
    }
    let mut counts: Vec<String> = ORDER
        .iter()
        .filter_map(|&action| {
            let count = count(changes, action);
            (count > 0).then(|| paint.action(action, &format!("{count} {}", action.summary())))
        })
        .collect();
    for (action, message) in [(Action::Update, "may update"), (Action::Run, "may run")] {
        let count = changes
            .iter()
            .filter(|change| change.conditional && change.action == action)
            .count();
        if count > 0 {
            counts.push(paint.action(action, &format!("{count} {message}")));
        }
    }
    let management = changes
        .iter()
        .filter(|change| change.action == Action::Noop && change.changes_management())
        .count();
    if management != 0 {
        counts.push(format!("{management} state change(s)"));
    }
    let leftovers: usize = changes.iter().map(|change| change.leftovers).sum();
    if leftovers != 0 {
        counts.push(format!("{leftovers} pending cleanup"));
    }
    if !reseal_outputs.is_empty() {
        counts.push(format!("{} output(s) to reseal", reseal_outputs.len()));
    }
    let headline = if counts.is_empty() {
        "no changes".to_string()
    } else {
        counts.join(", ")
    };
    text.push_str(&format!("{}: {headline}\n", paint.underline("Plan")));
    for path in reseal_outputs {
        text.push_str(&format!("    Secret output at {path} was unverified before protection. Seal its current value.\n"));
    }
    let common = changes
        .first()
        .and_then(|first| first.destination.as_deref())
        .filter(|&dest| {
            changes.len() > 1
                && changes
                    .iter()
                    .all(|change| change.destination.as_deref() == Some(dest))
        });
    if let Some(destination) = common {
        text.push_str(&format!("Destination  {destination}\n"));
    }
    if !changes.is_empty() {
        text.push('\n');
    }
    let mut unchanged = 0;
    for change in changes {
        if changes.len() > 6
            && change.action == Action::Noop
            && change.removals.is_empty()
            && !change.changes_management()
        {
            unchanged += 1;
        } else {
            text.push_str(&change.render_in(color, common, advise));
        }
    }
    if unchanged > 0 {
        text.push_str(&format!("• {unchanged} unchanged\n"));
    }
    text
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render(false))
    }
}

fn compact(value: &Value, advise: fn(&Advice) -> String) -> String {
    const LONGEST: usize = 80;
    let shorten = |text: &str| -> String {
        if text.chars().count() > LONGEST {
            let head: String = text.chars().take(LONGEST - 1).collect();
            format!("{head}…")
        } else {
            text.to_string()
        }
    };
    match value {
        Value::String(text) if text == SECRET || text == UNKNOWN => text.clone(),
        // Shortened inside its quotes, so it still reads as text.
        Value::String(text) => Value::String(shorten(text)).to_string(),
        // Keep small structured values such as artifact descriptors intact.
        Value::Array(_) | Value::Object(_) => {
            let json = value.to_string();
            if json.chars().count() <= 256 {
                json
            } else if let Some(fields) = value.as_object() {
                let keys = fields
                    .keys()
                    .map(|k| k.escape_default().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{{{} …}} ({})", shorten(&keys), advise(&Advice::Details))
            } else {
                format!(
                    "[{} items] ({})",
                    value.as_array().unwrap().len(),
                    advise(&Advice::Details)
                )
            }
        }
        other => shorten(&other.to_string()),
    }
}

/// ANSI styling that can be switched off.
#[derive(Clone, Copy, Debug)]
pub struct Paint {
    /// Whether to emit color codes.
    pub color: bool,
}

impl Paint {
    fn wrap(&self, code: &str, text: &str) -> String {
        if self.color && !text.is_empty() {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    /// Bold.
    pub fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    /// Dim.
    pub fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    /// Underlined.
    pub fn underline(&self, text: &str) -> String {
        self.wrap("4", text)
    }

    /// Red.
    pub fn red(&self, text: &str) -> String {
        self.wrap("31", text)
    }

    /// Green.
    pub fn green(&self, text: &str) -> String {
        self.wrap("32", text)
    }

    /// The color of an action.
    pub fn action(&self, action: Action, text: &str) -> String {
        match action {
            Action::Create | Action::Adopt => self.wrap("32", text),
            Action::Run | Action::Update => self.wrap("33", text),
            Action::Replace => self.wrap("35", text),
            Action::Delete | Action::Forget => self.wrap("31", text),
            Action::Read | Action::Noop => self.wrap("2", text),
        }
    }
}

/// Everything that differs between the last deploy and new inputs.
#[derive(Default)]
pub(crate) struct Diff {
    pub(crate) props: Vec<PropChange>,
    pub(crate) grants: Vec<GrantChange>,
    pub(crate) differences: Vec<Difference>,
    /// What the provider said about the change beside the props.
    pub(crate) notes: Vec<String>,
    /// What the provider said an update deletes along with it.
    pub(crate) takes: spelter_core::Contents,
}

impl Diff {
    /// True if something is known to differ.
    pub(crate) fn certain(&self) -> bool {
        self.differences.iter().any(|difference| difference.known)
    }

    /// True if nothing differs and nothing is unknown.
    pub(crate) fn is_empty(&self) -> bool {
        self.differences.is_empty()
    }
}

fn lift(sealed: &Sealed) -> Veiled {
    sealed.map_leaves(&mut |seal| Tree::Leaf(Veil::Seal(seal.clone())))
}

fn has_unknown(veiled: &Veiled) -> bool {
    let mut unknown = false;
    veiled.leaves(&mut |leaf| unknown |= *leaf == Veil::Unknown);
    unknown
}

struct Leaf {
    path: String,
    before: Option<Value>,
    after: Option<Value>,
    known: bool,
}

/// List the leaves that differ between two values.
fn collect(before: Option<&Veiled>, after: Option<&Veiled>, path: String, out: &mut Vec<Leaf>) {
    match (before, after) {
        (Some(Tree::Map(before)), Some(Tree::Map(after))) => {
            let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                collect(before.get(key), after.get(key), child, out);
            }
        }
        (Some(Tree::List(before)), Some(Tree::List(after))) => {
            for index in 0..before.len().max(after.len()) {
                collect(
                    before.get(index),
                    after.get(index),
                    format!("{path}[{index}]"),
                    out,
                );
            }
        }
        // JSON equality alone equates +0.0 and -0.0. The policy and
        // approved-input digests distinguish their encodings.
        (Some(Tree::Number(a)), Some(Tree::Number(b))) if a.to_string() == b.to_string() => {}
        (Some(a), Some(b)) if !matches!(a, Tree::Number(_)) && a == b => {}
        (None, None) => {}
        (before, after) => out.push(Leaf {
            path,
            before: before.map(show),
            after: after.map(show),
            known: !after.is_some_and(has_unknown),
        }),
    }
}

fn grant(field: &str, before: Option<&Given<Seal>>, after: Option<&Given<Veil>>) -> GrantChange {
    let (capability, may, on, kind, allow) = match (before, after) {
        (old, Some(new)) => (
            &new.capability,
            &new.may,
            &new.on,
            if old.is_some() {
                GrantKind::Changed
            } else {
                GrantKind::Granted
            },
            show(&new.allow),
        ),
        (Some(old), None) => (
            &old.capability,
            &old.may,
            &old.on,
            GrantKind::Revoked,
            show(&lift(&old.allow)),
        ),
        (None, None) => unreachable!("a grant diff must have a source or destination"),
    };
    GrantChange {
        field: field.to_string(),
        capability: capability.clone(),
        may: may.clone(),
        on: on.clone(),
        kind,
        previous_allow: before
            .map(|old| show(&lift(&old.allow)))
            .filter(|old| old != &allow),
        allow,
    }
}

/// Compare new inputs with those of the last deploy.
pub(crate) fn diff(before: &Inputs<Seal>, after: &Inputs<Veil>) -> Diff {
    let mut diff = Diff::default();
    let mut leaves = Vec::new();
    collect(
        Some(&lift(&before.props)),
        Some(&after.props),
        String::new(),
        &mut leaves,
    );
    for leaf in leaves {
        diff.differences.push(Difference {
            path: format!("props.{}", leaf.path),
            known: leaf.known,
        });
        diff.props.push(PropChange {
            path: leaf.path,
            before: leaf.before,
            after: leaf.after,
        });
    }
    let mut fields: Vec<&String> = before.given.keys().chain(after.given.keys()).collect();
    fields.sort();
    fields.dedup();
    for field in fields {
        let (kind, known) = match (before.given.get(field), after.given.get(field)) {
            (None, Some(new)) => {
                diff.grants.push(grant(field, None, Some(new)));
                (GrantKind::Granted, true)
            }
            (Some(old), None) => {
                diff.grants.push(grant(field, Some(old), None));
                (GrantKind::Revoked, true)
            }
            (Some(old), Some(new)) => {
                let mut leaves = Vec::new();
                collect(
                    Some(&lift(&old.allow)),
                    Some(&new.allow),
                    String::new(),
                    &mut leaves,
                );
                collect(
                    Some(&lift(&old.wiring)),
                    Some(&new.wiring),
                    String::new(),
                    &mut leaves,
                );
                // The same field now holds another capability, or the same
                // one on another resource: one grant goes and one comes.
                if old.capability != new.capability || old.on != new.on {
                    diff.grants.push(grant(field, Some(old), None));
                    diff.grants.push(grant(field, None, Some(new)));
                    (GrantKind::Changed, true)
                } else if leaves.is_empty() {
                    continue;
                } else {
                    let known = leaves.iter().any(|leaf| leaf.known);
                    // A grant whose values are merely not known yet is not
                    // shown as changed; the resource is planned as "may
                    // update".
                    if known {
                        diff.grants.push(grant(field, Some(old), Some(new)));
                    }
                    (GrantKind::Changed, known)
                }
            }
            (None, None) => continue,
        };
        let _ = kind;
        diff.differences.push(Difference {
            path: format!("given.{field}"),
            known,
        });
    }
    diff
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn given(may: &str, on: &str, allow: Value) -> Given<Seal> {
        Given {
            capability: format!("Test.{may}"),
            may: Some(may.to_string()),
            on: vec![on.to_string()],
            allow: Tree::from(allow),
            wiring: Tree::Null,
        }
    }

    fn veil(inputs: &Inputs<Seal>) -> Inputs<Veil> {
        inputs
            .try_map(&mut |seal| Ok::<_, ()>(Tree::Leaf(Veil::Seal(seal.clone()))))
            .unwrap()
    }

    #[test]
    fn changed_props_are_listed_leaf_by_leaf() {
        let before = Inputs {
            props: Tree::from(
                json!({ "size": 1, "tags": { "team": "a", "env": "x" }, "list": [1, 2] }),
            ),
            given: BTreeMap::new(),
        };
        let mut after = veil(&Inputs {
            props: Tree::from(json!({ "size": 2, "tags": { "team": "a" }, "list": [1, 2, 3] })),
            given: BTreeMap::new(),
        });
        if let Tree::Map(props) = &mut after.props {
            props.insert("label".to_string(), Tree::Leaf(Veil::Unknown));
        }
        let diff = diff(&before, &after);
        let lines: Vec<String> = diff
            .props
            .iter()
            .map(|prop| format!("{} {:?} {:?}", prop.path, prop.before, prop.after))
            .collect();
        assert_eq!(
            lines,
            [
                "label None Some(String(\"<known after deploy>\"))",
                "list[2] None Some(Number(3))",
                "size Some(Number(1)) Some(Number(2))",
                "tags.env Some(String(\"x\")) None",
            ]
        );
        assert!(diff.certain());
        assert_eq!(
            diff.differences[0],
            Difference {
                path: "props.label".to_string(),
                known: false
            }
        );
    }

    #[test]
    fn grants_read_as_sentences() {
        let before = Inputs {
            props: Tree::map(),
            given: BTreeMap::from([
                ("read".to_string(), given("read", "Notes", json!(["get"]))),
                (
                    "delete".to_string(),
                    given("delete from", "Notes", json!(["delete"])),
                ),
                ("list".to_string(), given("list", "Notes", json!(["list"]))),
            ]),
        };
        let mut token = given("x", "y", json!(null));
        token.may = None;
        token.on = Vec::new();
        token.capability = "Test.Secret".to_string();
        let after = veil(&Inputs {
            props: Tree::map(),
            given: BTreeMap::from([
                ("read".to_string(), given("read", "Notes", json!(["get"]))),
                ("write".to_string(), given("write", "Notes", json!(["put"]))),
                (
                    "list".to_string(),
                    given("list", "Notes", json!(["list", "versions"])),
                ),
                ("token".to_string(), token),
            ]),
        });
        let diff = diff(&before, &after);
        let lines: Vec<String> = diff.grants.iter().map(ToString::to_string).collect();
        assert_eq!(
            lines,
            [
                "may no longer delete from Notes",
                "may list Notes, with changed permissions",
                "is given token (Test.Secret)",
                "may write Notes",
            ]
        );
        assert!(diff.props.is_empty());
    }

    /// Every kind of line, as the JSON plan writes it, reads back as it was
    /// written, which a saved plan's exact round trip needs, and reads as a
    /// plan prints it. Each is printed: a line no plan prints cannot be
    /// built.
    #[test]
    fn lines_read_back_as_written_and_print_as_sentences() {
        let goes = |what| Line::Goes {
            generation: "abc".into(),
            what,
        };
        let claim = "core/PersistentVolumeClaim/ns/files-db-0";
        let object = |loses: Option<&str>, destination: Option<&str>| spelter_core::Inside {
            address: claim.into(),
            destination: destination.map(str::to_owned),
            loses: loses.map(str::to_owned),
            with: Vec::new(),
            kind: None,
            held: None,
            acts: Vec::new(),
        };
        let volume = Some("the data in its volume");
        let widgets = spelter_core::Unseen {
            what: "the Widget objects (widgets.probe.example) in namespace ns".into(),
            why: "this identity may not list them".into(),
        };
        let lines = vec![
            goes(Gone::Loses("its log history".into())),
            goes(Gone::Object(object(volume, None))),
            goes(Gone::Object(object(None, Some("kubernetes://elsewhere")))),
            goes(Gone::Unseen(widgets.clone())),
            Line::OnRemoval(Gone::Loses("its log history".into())),
            Line::OnRemoval(Gone::Object(object(None, None))),
            Line::OnRemoval(Gone::Unseen(widgets.clone())),
            Line::Stops(Stop::Kept {
                object: object(volume, None),
                by: "files".into(),
            }),
            Line::Stops(Stop::Data(object(volume, None))),
            Line::Stops(Stop::Unseen(widgets.clone())),
            Line::Changed("image".into()),
            Line::Note("its URL changes".into()),
        ];
        let json = serde_json::to_value(&lines).unwrap();
        let unseen = json!({"what": widgets.what, "why": widgets.why});
        assert_eq!(
            json,
            json!([
                {"goes": {"generation": "abc", "loses": "its log history"}},
                {"goes": {"generation": "abc",
                    "object": {"address": claim, "loses": "the data in its volume"}}},
                {"goes": {"generation": "abc",
                    "object": {"address": claim, "destination": "kubernetes://elsewhere"}}},
                {"goes": {"generation": "abc", "unseen": unseen}},
                {"on_removal": {"loses": "its log history"}},
                {"on_removal": {"object": {"address": claim}}},
                {"on_removal": {"unseen": unseen}},
                {"stops": {"kept": {"address": claim, "loses": "the data in its volume", "by": "files"}}},
                {"stops": {"data": {"address": claim, "loses": "the data in its volume"}}},
                {"stops": {"unseen": unseen}},
                {"changed": "image"},
                {"note": "its URL changes"},
            ])
        );
        let read: Vec<Line> = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(read, lines);
        assert_eq!(serde_json::to_value(&read).unwrap(), json);
        let shown: Vec<String> = lines.iter().map(|line| line.text(Action::Delete)).collect();
        let unseen = "what could not be looked into: the Widget objects (widgets.probe.example) in namespace ns (this identity may not list them)";
        assert_eq!(
            shown,
            [
                "this also deletes its log history".to_owned(),
                format!(
                    "this also deletes {claim}, not declared by this stack, and the data in its volume"
                ),
                format!(
                    "this also deletes {claim} at kubernetes://elsewhere, not declared by this stack"
                ),
                format!("this also deletes {unseen}"),
                "removing it then also deletes its log history".to_owned(),
                format!("removing it then also deletes {claim}, not declared by this stack"),
                format!("removing it then also deletes {unseen}"),
                format!(
                    "removing it then is refused: it would also delete {claim}, which this stack keeps as files"
                ),
                format!(
                    "removing it then is refused without the program's word: it would also delete {claim}, not declared by this stack, and the data in its volume"
                ),
                format!(
                    "removing it then is refused without the program's word: it would also delete {unseen}"
                ),
                "image changed".to_owned(),
                "its URL changes".to_owned(),
            ]
        );
        assert_eq!(
            lines[0].text(Action::Replace),
            "this also deletes its log history; none of it is copied to the replacement"
        );
        // The list is in the order a plan prints it.
        assert!(
            lines
                .windows(2)
                .all(|pair| pair[0].order() <= pair[1].order())
        );
    }

    #[test]
    fn equal_inputs_have_no_differences() {
        let inputs = Inputs {
            props: Tree::from(json!({ "size": 1 })),
            given: BTreeMap::from([("read".to_string(), given("read", "Notes", json!(["get"])))]),
        };
        assert!(diff(&inputs, &veil(&inputs)).is_empty());
    }
}
