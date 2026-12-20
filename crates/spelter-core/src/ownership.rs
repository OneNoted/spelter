use crate::provider::Identity;

/// Spelter's marks as read off an object: its tags, annotations or owner
/// record. Each is `None` where the object carries none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mark {
    pub stack: Option<String>,
    pub stage: Option<String>,
    /// The resource ID the object was named for.
    pub id: Option<String>,
    pub instance: Option<String>,
    /// Something a person cannot copy onto another object, such as the
    /// object's field managers, shows that Spelter wrote the instance mark.
    pub written_by_spelter: bool,
}

impl Mark {
    /// Whom the object is held by when the mark names a stack or a stage
    /// and not both `stack` and `stage`, in words that finish "it is held
    /// by ...".
    pub fn held_by_another(&self, stack: &str, stage: &str) -> Option<String> {
        match (self.stack.as_deref(), self.stage.as_deref()) {
            (Some(theirs), Some(at)) if theirs != stack || at != stage => {
                Some(format!("stack {theirs}, stage {at}"))
            }
            (Some(theirs), None) => Some(format!("stack {theirs}")),
            (None, Some(at)) => Some(format!("stage {at}")),
            _ => None,
        }
    }
}

/// What shows that an object is Spelter's: the marks Spelter writes on
/// it, and whether it is Spelter's only through the object it belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    pub stack: bool,
    pub stage: bool,
    pub id: bool,
    pub instance: bool,
    /// It is Spelter's only when its [`Parent`] is.
    pub parent: bool,
}

impl Marks {
    /// The service keeps no owner on it.
    pub const NONE: Marks = Marks {
        stack: false,
        stage: false,
        id: false,
        instance: false,
        parent: false,
    };

    /// Stack, stage, resource ID and instance.
    pub const ALL: Marks = Marks {
        stack: true,
        stage: true,
        id: true,
        instance: true,
        parent: false,
    };
}

/// The object's own identity, such as its ID, UID or creation time,
/// against the one state recorded for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AsRecorded {
    Same,
    /// Another object under the same name: the one state recorded was
    /// deleted and this one made in its place.
    Different,
    /// State recorded nothing to compare, or the service reports no
    /// identity.
    #[default]
    Unknown,
}

/// The object another one belongs to, when it is the one the declaration
/// names: the function a log group was made for, the Worker a domain
/// routes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parent {
    /// Its resource type, such as `AWS.Lambda.Function`.
    pub kind: String,
    /// Its address, as its own provider's `physical_key` gives it.
    pub address: String,
    pub mark: Mark,
}

/// What a provider read off an object about who holds it: facts, never a
/// verdict. [`judge`] decides from them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evidence {
    pub mark: Mark,
    pub writes: Marks,
    pub recorded: AsRecorded,
    /// Its name is the one generated for this instance.
    pub named_for_instance: bool,
    pub parent: Option<Parent>,
    /// This object never changes hands, with adoption or without: whom it
    /// is held by when it is not Spelter's, in words that finish "it is
    /// held by ...".
    pub never_taken: Option<String>,
}

/// Who holds an object, as [`judge`] decides it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The generation asked about.
    Ours,
    /// It belongs to an object of this stage and state has no record of it
    /// yet. A create takes it.
    Made,
    /// Another generation of this stack and stage, by its instance.
    Generation(String),
    /// Nobody Spelter knows of. Adoption takes it over.
    Foreign,
    /// Another object under the name of the one state recorded. Adoption
    /// takes it over.
    Replaced,
    /// Someone who must not be displaced, with adoption or without, in
    /// words that finish "it is held by ...".
    Claimed(String),
}

/// Who holds the object `evidence` describes, for the generation `me`.
/// `confirmed` says that state holds a confirmed deploy of `me`, and
/// `parent_ours` whether the evidence's parent is a generation of this
/// stage, where that is known.
pub fn judge(
    evidence: &Evidence,
    me: Identity<'_>,
    confirmed: bool,
    parent_ours: Option<bool>,
) -> Verdict {
    let parent = evidence.parent.as_ref();
    let claimed = |mark: &Mark| mark.held_by_another(me.stack, me.stage);
    if let Some(by) = claimed(&evidence.mark).or_else(|| claimed(&parent?.mark)) {
        return Verdict::Claimed(by);
    }
    let replaced = evidence.recorded == AsRecorded::Different;
    let another = evidence
        .mark
        .instance
        .as_deref()
        .is_some_and(|instance| instance != me.instance);
    let verdict = match &evidence.never_taken {
        Some(by) if replaced => return Verdict::Claimed(by.clone()),
        _ if another => by_marks(evidence, me, confirmed),
        _ if parent.is_some() && parent_ours == Some(true) => {
            return if confirmed {
                Verdict::Ours
            } else {
                Verdict::Made
            };
        }
        _ if replaced => Verdict::Replaced,
        _ => by_marks(evidence, me, confirmed),
    };
    match (verdict, &evidence.never_taken) {
        (Verdict::Foreign | Verdict::Replaced | Verdict::Generation(_), Some(by)) => {
            Verdict::Claimed(by.clone())
        }
        (verdict, _) => verdict,
    }
}

/// Whether a provider may write to the object `fresh` describes, read
/// just before the write: it is Spelter's, or it is as the engine found
/// it when it decided to write, `expected`, and still the object the
/// request's attributes name.
pub fn may_write(
    fresh: &Evidence,
    expected: Option<&Evidence>,
    me: Identity<'_>,
    confirmed: bool,
) -> bool {
    match judge(fresh, me, confirmed, None) {
        Verdict::Ours => true,
        Verdict::Claimed(_) => false,
        _ => expected.is_some_and(|expected| {
            fresh.recorded != AsRecorded::Different
                && *expected
                    == Evidence {
                        recorded: expected.recorded,
                        ..fresh.clone()
                    }
        }),
    }
}

fn agrees(mark: &Mark, me: Identity<'_>, marks: Marks) -> bool {
    let id = |id: &str| id == me.id || Some(id) == me.naming_id;
    (!marks.stack || mark.stack.as_deref() == Some(me.stack))
        && (!marks.stage || mark.stage.as_deref() == Some(me.stage))
        && (!marks.id || mark.id.as_deref().is_some_and(id))
}

fn by_marks(evidence: &Evidence, me: Identity<'_>, confirmed: bool) -> Verdict {
    let Evidence { mark, writes, .. } = evidence;
    match &mark.instance {
        Some(instance) if instance == me.instance && agrees(mark, me, *writes) => Verdict::Ours,
        Some(instance)
            if instance != me.instance
                && mark.written_by_spelter
                && agrees(
                    mark,
                    me,
                    Marks {
                        id: false,
                        ..*writes
                    },
                ) =>
        {
            Verdict::Generation(instance.clone())
        }
        Some(_) => Verdict::Foreign,
        None if writes.instance => {
            if confirmed && writes.id && agrees(mark, me, *writes) {
                Verdict::Ours
            } else {
                Verdict::Foreign
            }
        }
        None if writes.parent || evidence.parent.is_some() => Verdict::Foreign,
        None if evidence.named_for_instance || evidence.recorded == AsRecorded::Same => {
            Verdict::Ours
        }
        None => Verdict::Foreign,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Identity<'static> = Identity {
        stack: "notes",
        stage: "test",
        id: "Data",
        instance: "i1",
        naming_id: None,
    };

    const MOVED: Identity<'static> = Identity {
        id: "Storage",
        naming_id: Some("Data"),
        ..ME
    };

    fn mark(stack: &str, stage: &str, id: &str, instance: &str) -> Mark {
        let some = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        Mark {
            stack: some(stack),
            stage: some(stage),
            id: some(id),
            instance: some(instance),
            written_by_spelter: false,
        }
    }

    fn tagged(mark: Mark) -> Evidence {
        Evidence {
            mark,
            writes: Marks::ALL,
            ..Evidence::default()
        }
    }

    fn annotated(mark: Mark, written: bool, recorded: AsRecorded) -> Evidence {
        Evidence {
            mark: Mark {
                written_by_spelter: written,
                ..mark
            },
            writes: Marks {
                id: false,
                ..Marks::ALL
            },
            recorded,
            ..Evidence::default()
        }
    }

    fn namespace(evidence: Evidence) -> Evidence {
        let never_taken = (!evidence.mark.written_by_spelter).then(|| "whoever made it".to_owned());
        Evidence {
            never_taken,
            ..evidence
        }
    }

    fn remote(recorded: AsRecorded, named: bool) -> Evidence {
        Evidence {
            recorded,
            named_for_instance: named,
            ..Evidence::default()
        }
    }

    fn parent(kind: &str, instance: &str) -> Option<Parent> {
        Some(Parent {
            kind: kind.into(),
            address: "parent".into(),
            mark: mark("", "", "", instance),
        })
    }

    fn function(group: Evidence) -> Evidence {
        Evidence {
            parent: parent("AWS.Lambda.Function", "f1"),
            ..group
        }
    }

    fn domain(recorded: AsRecorded) -> Evidence {
        Evidence {
            recorded,
            parent: parent("Cloudflare.Worker", "w1"),
            ..Evidence::default()
        }
    }

    fn binding(recorded: AsRecorded, routed: bool) -> Evidence {
        Evidence {
            recorded,
            writes: Marks {
                parent: true,
                ..Marks::NONE
            },
            parent: routed
                .then(|| parent("Cloudflare.WorkerScript", "w1"))
                .flatten(),
            never_taken: Some("the current binding".into()),
            ..Evidence::default()
        }
    }

    fn worker(instance: &str) -> Evidence {
        Evidence {
            mark: mark("", "", "", instance),
            writes: Marks {
                instance: true,
                ..Marks::NONE
            },
            never_taken: Some("the owner of Worker api".into()),
            ..Evidence::default()
        }
    }

    type Case = (
        &'static str,
        Evidence,
        Identity<'static>,
        bool,
        Option<bool>,
        Verdict,
    );

    use AsRecorded::{Different, Same, Unknown};
    use Verdict::{Claimed, Foreign, Generation, Made, Ours, Replaced};

    #[test]
    fn every_providers_rule_has_one_verdict() {
        let other = |text: &str| Claimed(text.to_owned());
        let cases: Vec<Case> = vec![
            (
                "aws: every tag of this instance",
                tagged(mark("notes", "test", "Data", "i1")),
                ME,
                false,
                None,
                Ours,
            ),
            (
                "aws: a moved resource keeps the ID it was named for",
                tagged(mark("notes", "test", "Data", "i1")),
                MOVED,
                false,
                None,
                Ours,
            ),
            (
                "aws: a move does not transfer ownership to another instance",
                tagged(mark("notes", "test", "Data", "i1")),
                Identity {
                    instance: "i2",
                    ..MOVED
                },
                true,
                None,
                Foreign,
            ),
            (
                "aws: no instance tag is ours only once confirmed",
                tagged(mark("notes", "test", "Data", "")),
                MOVED,
                true,
                None,
                Ours,
            ),
            (
                "aws: no instance tag before a confirmed deploy",
                tagged(mark("notes", "test", "Data", "")),
                MOVED,
                false,
                None,
                Foreign,
            ),
            (
                "aws: neither instance nor ID",
                tagged(mark("notes", "test", "", "")),
                ME,
                true,
                None,
                Foreign,
            ),
            (
                "aws: the instance alone is not enough",
                tagged(mark("", "", "", "i1")),
                ME,
                true,
                None,
                Foreign,
            ),
            (
                "aws: another instance's tag is never Spelter's evidence of a generation",
                tagged(mark("notes", "test", "Data", "i2")),
                ME,
                true,
                None,
                Foreign,
            ),
            (
                "aws: another stack and stage",
                tagged(mark("shop", "prod", "Data", "i9")),
                ME,
                false,
                None,
                other("stack shop, stage prod"),
            ),
            (
                "aws: another stack",
                tagged(mark("shop", "", "", "")),
                ME,
                false,
                None,
                other("stack shop"),
            ),
            (
                "aws: another stage",
                tagged(mark("", "prod", "", "")),
                ME,
                false,
                None,
                other("stage prod"),
            ),
            (
                "aws: this stack, without a stage",
                tagged(mark("notes", "", "Data", "i1")),
                ME,
                true,
                None,
                other("stack notes"),
            ),
            (
                "aws: only a person's tags",
                tagged(Mark::default()),
                ME,
                true,
                None,
                Foreign,
            ),
            (
                "log group: made for this stage's function, not yet confirmed",
                function(tagged(Mark::default())),
                ME,
                false,
                Some(true),
                Made,
            ),
            (
                "log group: made for this stage's function and confirmed",
                function(tagged(Mark::default())),
                ME,
                true,
                Some(true),
                Ours,
            ),
            (
                "log group: made for a function that is not this stage's",
                function(tagged(Mark::default())),
                ME,
                false,
                Some(false),
                Foreign,
            ),
            (
                "log group: its own tags outweigh its function",
                function(tagged(mark("notes", "test", "Data", "i1"))),
                ME,
                true,
                Some(false),
                Ours,
            ),
            (
                "log group: another instance's tag outweighs its function",
                function(tagged(mark("notes", "test", "Data", "i2"))),
                ME,
                false,
                Some(true),
                Foreign,
            ),
            (
                "log group: confirmed with this stage's tags, made for a function no longer this stage's",
                function(tagged(mark("notes", "test", "Data", ""))),
                ME,
                true,
                Some(false),
                Ours,
            ),
            (
                "kubernetes: annotated by this instance",
                annotated(mark("notes", "test", "", "i1"), true, Same),
                ME,
                true,
                None,
                Ours,
            ),
            (
                "kubernetes: annotated by this instance before a confirmed deploy",
                annotated(mark("notes", "test", "", "i1"), false, Unknown),
                ME,
                false,
                None,
                Ours,
            ),
            (
                "kubernetes: a copied annotation on a new UID",
                annotated(mark("notes", "test", "", "i1"), true, Different),
                ME,
                true,
                None,
                Replaced,
            ),
            (
                "kubernetes: another stack and stage",
                annotated(mark("shop", "prod", "", "i1"), true, Same),
                ME,
                true,
                None,
                other("stack shop, stage prod"),
            ),
            (
                "kubernetes: a stack annotation without a stage",
                annotated(mark("shop", "", "", "i1"), true, Same),
                ME,
                true,
                None,
                other("stack shop"),
            ),
            (
                "kubernetes: another generation Spelter wrote",
                annotated(mark("notes", "test", "", "i0"), true, Unknown),
                ME,
                false,
                None,
                Generation("i0".into()),
            ),
            (
                "kubernetes: another generation's annotation a person copied",
                annotated(mark("notes", "test", "", "i0"), false, Unknown),
                ME,
                false,
                None,
                Foreign,
            ),
            (
                "kubernetes: an owner annotation without the stack's",
                annotated(mark("", "", "", "i0"), true, Unknown),
                ME,
                false,
                None,
                Foreign,
            ),
            (
                "kubernetes: no annotations",
                annotated(Mark::default(), false, Unknown),
                ME,
                false,
                None,
                Foreign,
            ),
            (
                "kubernetes: a namespace nobody wrote",
                namespace(annotated(Mark::default(), false, Unknown)),
                ME,
                false,
                None,
                other("whoever made it"),
            ),
            (
                "kubernetes: a namespace with a copied annotation",
                namespace(annotated(mark("notes", "test", "", "i0"), false, Unknown)),
                ME,
                false,
                None,
                other("whoever made it"),
            ),
            (
                "kubernetes: a namespace another generation wrote",
                namespace(annotated(mark("notes", "test", "", "i0"), true, Unknown)),
                ME,
                false,
                None,
                Generation("i0".into()),
            ),
            (
                "kubernetes: a namespace this instance wrote, on a new UID",
                namespace(annotated(mark("notes", "test", "", "i1"), true, Different)),
                ME,
                true,
                None,
                Replaced,
            ),
            (
                "kubernetes: a namespace with a copied annotation, on a new UID",
                namespace(annotated(mark("notes", "test", "", "i1"), false, Different)),
                ME,
                true,
                None,
                other("whoever made it"),
            ),
            (
                "kubernetes: a generated Secret another generation wrote",
                Evidence {
                    never_taken: Some("whoever wrote it".into()),
                    ..annotated(mark("notes", "test", "", "i0"), true, Unknown)
                },
                ME,
                false,
                None,
                other("whoever wrote it"),
            ),
            (
                "cloudflare: the recorded ID",
                remote(Same, false),
                ME,
                true,
                None,
                Ours,
            ),
            (
                "cloudflare: another ID under the recorded name",
                remote(Different, true),
                ME,
                true,
                None,
                Replaced,
            ),
            (
                "cloudflare: the name generated for this instance",
                remote(Unknown, true),
                ME,
                false,
                None,
                Ours,
            ),
            (
                "cloudflare: a name fixed by hand",
                remote(Unknown, false),
                ME,
                false,
                None,
                Foreign,
            ),
            (
                "cloudflare domain: another ID, routed to this stage's Worker",
                domain(Different),
                ME,
                true,
                Some(true),
                Ours,
            ),
            (
                "cloudflare domain: not yet confirmed, routed to this stage's Worker",
                domain(Unknown),
                ME,
                false,
                Some(true),
                Made,
            ),
            (
                "cloudflare domain: another ID, routed to a Worker that is not this stage's",
                domain(Different),
                ME,
                true,
                Some(false),
                Replaced,
            ),
            (
                "cloudflare domain: the recorded ID, routed to a Worker that is not this stage's",
                domain(Same),
                ME,
                true,
                Some(false),
                Foreign,
            ),
            (
                "cloudflare binding: routed to this stage's Worker",
                binding(Same, true),
                ME,
                true,
                Some(true),
                Ours,
            ),
            (
                "cloudflare binding: another ID, routed to this stage's Worker",
                binding(Different, true),
                ME,
                true,
                Some(true),
                other("the current binding"),
            ),
            (
                "cloudflare binding: the recorded ID, routed elsewhere",
                binding(Same, false),
                ME,
                true,
                None,
                other("the current binding"),
            ),
            (
                "cloudflare worker: this instance's tag",
                worker("i1"),
                ME,
                true,
                None,
                Ours,
            ),
            (
                "cloudflare worker: another instance's tag",
                worker("i2"),
                ME,
                true,
                None,
                other("the owner of Worker api"),
            ),
            (
                "cloudflare worker: untagged",
                worker(""),
                ME,
                true,
                None,
                other("the owner of Worker api"),
            ),
            (
                "cloudflare consumer: another ID than the recorded one",
                remote(Different, false),
                ME,
                true,
                None,
                Replaced,
            ),
        ];
        for (case, evidence, me, confirmed, parent_ours, verdict) in cases {
            assert_eq!(
                judge(&evidence, me, confirmed, parent_ours),
                verdict,
                "{case}"
            );
        }
    }

    #[test]
    fn a_write_goes_to_what_is_ours_or_to_what_the_engine_found_unchanged() {
        let ours = tagged(mark("notes", "test", "Data", "i1"));
        assert!(may_write(&ours, None, ME, false));
        let found = tagged(Mark::default());
        assert!(!may_write(&found, None, ME, false));
        assert!(may_write(&found, Some(&found), ME, false));
        let retagged = tagged(mark("", "", "", "i9"));
        assert!(!may_write(&retagged, Some(&found), ME, false));
        let adopted = remote(Unknown, false);
        assert!(may_write(&remote(Same, false), Some(&adopted), ME, true));
        assert!(!may_write(
            &remote(Different, false),
            Some(&adopted),
            ME,
            true
        ));
        let claimed = Evidence {
            never_taken: Some("someone".into()),
            ..found.clone()
        };
        assert!(!may_write(&claimed, Some(&claimed), ME, false));
        let free = function(tagged(Mark::default()));
        assert!(!may_write(&free, None, ME, false));
        assert!(may_write(&free, Some(&free), ME, false));
    }
}
