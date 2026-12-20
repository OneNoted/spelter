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
    /// Whom the object is held by when the mark names another stack or
    /// stage than `stack` and `stage`, or names only one of the two where
    /// Spelter `writes` both, in words that finish "it is held by ...".
    pub fn held_by_another(&self, writes: Marks, stack: &str, stage: &str) -> Option<String> {
        match (self.stack.as_deref(), self.stage.as_deref()) {
            (Some(theirs), Some(at)) if theirs != stack || at != stage => {
                Some(format!("stack {theirs}, stage {at}"))
            }
            (Some(theirs), None) if theirs != stack || writes.stage => {
                Some(format!("stack {theirs}"))
            }
            (None, Some(at)) if at != stage || writes.stack => Some(format!("stage {at}")),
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
///
/// An object without an instance mark, where Spelter writes one and the
/// resource ID mark too, is the confirmed generation's when its other marks
/// still name it or it is the object state recorded ([`AsRecorded::Same`]),
/// and [`Verdict::Foreign`] otherwise.
pub fn judge(
    evidence: &Evidence,
    me: Identity<'_>,
    confirmed: bool,
    parent_ours: Option<bool>,
) -> Verdict {
    if let Some(by) = marked_elsewhere(evidence, me) {
        return Verdict::Claimed(by);
    }
    let parent = evidence.parent.as_ref();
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
/// just before the write: it is Spelter's or free to take, or it is as the
/// engine found it when it decided to write, `expected`, and still the
/// object the request's attributes name. `parent_ours` is what the provider
/// knows of the parent its declaration names, where it knows anything.
pub fn may_write(
    fresh: &Evidence,
    expected: Option<&Evidence>,
    me: Identity<'_>,
    confirmed: bool,
    parent_ours: Option<bool>,
) -> bool {
    let claimed = marked_elsewhere(fresh, me).is_some();
    let unchanged = |expected: &Evidence| {
        fresh.recorded != AsRecorded::Different
            && *expected
                == Evidence {
                    recorded: expected.recorded,
                    ..fresh.clone()
                }
    };
    let verdict = judge(fresh, me, confirmed, parent_ours);
    matches!(verdict, Verdict::Ours | Verdict::Made) || !claimed && expected.is_some_and(unchanged)
}

fn marked_elsewhere(evidence: &Evidence, me: Identity<'_>) -> Option<String> {
    let held = |mark: &Mark, writes| mark.held_by_another(writes, me.stack, me.stage);
    let parent = evidence.parent.as_ref();
    held(&evidence.mark, evidence.writes).or_else(|| held(&parent?.mark, Marks::NONE))
}

fn agrees(mark: &Mark, me: Identity<'_>, marks: Marks) -> bool {
    let id = |id: &str| id == me.id || Some(id) == me.naming_id;
    (!marks.stack || mark.stack.as_deref() == Some(me.stack))
        && (!marks.stage || mark.stage.as_deref() == Some(me.stage))
        && (!marks.id || mark.id.as_deref().is_some_and(id))
}

fn by_marks(evidence: &Evidence, me: Identity<'_>, confirmed: bool) -> Verdict {
    let Evidence { mark, writes, .. } = evidence;
    let stack_and_stage = Marks {
        id: false,
        ..*writes
    };
    match &mark.instance {
        Some(instance) if instance == me.instance && agrees(mark, me, *writes) => Verdict::Ours,
        Some(instance)
            if instance != me.instance
                && mark.written_by_spelter
                && agrees(mark, me, stack_and_stage) =>
        {
            Verdict::Generation(instance.clone())
        }
        Some(_) => Verdict::Foreign,
        None if writes.instance => {
            let recorded = evidence.recorded == AsRecorded::Same;
            if confirmed && writes.id && (agrees(mark, me, *writes) || recorded) {
                Verdict::Ours
            } else {
                Verdict::Foreign
            }
        }
        None if writes.parent => Verdict::Foreign,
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

    use AsRecorded::{Different, Same, Unknown};
    use Verdict::{Claimed, Foreign, Generation, Made, Ours, Replaced};

    fn held(by: &str) -> Verdict {
        Claimed(by.to_owned())
    }

    fn verdict(
        evidence: Evidence,
        me: Identity<'_>,
        confirmed: bool,
        parent: Option<bool>,
    ) -> Verdict {
        judge(&evidence, me, confirmed, parent)
    }

    #[test]
    fn aws_tags() {
        let aws = |stack, stage, id, instance| tagged(mark(stack, stage, id, instance));
        let other = Identity {
            instance: "i2",
            ..MOVED
        };
        assert_eq!(
            verdict(aws("notes", "test", "Data", "i1"), ME, false, None),
            Ours
        );
        assert_eq!(
            verdict(aws("notes", "test", "Data", "i1"), MOVED, false, None),
            Ours
        );
        assert_eq!(
            verdict(aws("notes", "test", "Data", "i1"), other, true, None),
            Foreign
        );
        assert_eq!(
            verdict(aws("notes", "test", "Data", ""), MOVED, true, None),
            Ours
        );
        assert_eq!(
            verdict(aws("notes", "test", "Data", ""), MOVED, false, None),
            Foreign
        );
        assert_eq!(
            verdict(aws("notes", "test", "", ""), ME, true, None),
            Foreign
        );
        assert_eq!(verdict(aws("", "", "", "i1"), ME, true, None), Foreign);
        assert_eq!(
            verdict(aws("notes", "test", "Data", "i2"), ME, true, None),
            Foreign
        );
        assert_eq!(verdict(aws("", "", "", ""), ME, true, None), Foreign);
        let theirs = aws("shop", "prod", "Data", "i9");
        assert_eq!(
            verdict(theirs, ME, false, None),
            held("stack shop, stage prod")
        );
        assert_eq!(
            verdict(aws("shop", "", "", ""), ME, false, None),
            held("stack shop")
        );
        assert_eq!(
            verdict(aws("", "prod", "", ""), ME, false, None),
            held("stage prod")
        );
        assert_eq!(
            verdict(aws("notes", "", "Data", "i1"), ME, true, None),
            held("stack notes")
        );
        let stripped = |recorded| Evidence {
            recorded,
            ..aws("", "", "", "")
        };
        assert_eq!(verdict(stripped(Same), ME, true, None), Ours);
        assert_eq!(verdict(stripped(Same), ME, false, None), Foreign);
        assert_eq!(verdict(stripped(Unknown), ME, true, None), Foreign);
        assert_eq!(verdict(stripped(Different), ME, true, None), Replaced);
        let elsewhere = Evidence {
            recorded: Same,
            ..aws("shop", "prod", "", "")
        };
        assert_eq!(
            verdict(elsewhere, ME, true, None),
            held("stack shop, stage prod")
        );
    }

    #[test]
    fn a_log_group_and_its_function() {
        let group = |instance| function(tagged(mark("notes", "test", "Data", instance)));
        let made = || function(tagged(Mark::default()));
        assert_eq!(verdict(made(), ME, false, Some(true)), Made);
        assert_eq!(verdict(made(), ME, true, Some(true)), Ours);
        assert_eq!(verdict(made(), ME, false, Some(false)), Foreign);
        assert_eq!(verdict(group("i1"), ME, true, Some(false)), Ours);
        assert_eq!(verdict(group("i2"), ME, false, Some(true)), Foreign);
        assert_eq!(verdict(group(""), ME, true, Some(false)), Ours);
    }

    #[test]
    fn kubernetes_annotations() {
        let k8s = |stack, stage, instance, written, recorded| {
            annotated(mark(stack, stage, "", instance), written, recorded)
        };
        assert_eq!(
            verdict(k8s("notes", "test", "i1", true, Same), ME, true, None),
            Ours
        );
        assert_eq!(
            verdict(k8s("notes", "test", "i1", false, Unknown), ME, false, None),
            Ours
        );
        let copied = k8s("notes", "test", "i1", true, Different);
        assert_eq!(verdict(copied, ME, true, None), Replaced);
        let theirs = k8s("shop", "prod", "i1", true, Same);
        assert_eq!(
            verdict(theirs, ME, true, None),
            held("stack shop, stage prod")
        );
        let unstaged = k8s("shop", "", "i1", true, Same);
        assert_eq!(verdict(unstaged, ME, true, None), held("stack shop"));
        let earlier = k8s("notes", "test", "i0", true, Unknown);
        assert_eq!(verdict(earlier, ME, false, None), Generation("i0".into()));
        assert_eq!(
            verdict(k8s("notes", "test", "i0", false, Unknown), ME, false, None),
            Foreign
        );
        assert_eq!(
            verdict(k8s("", "", "i0", true, Unknown), ME, false, None),
            Foreign
        );
        assert_eq!(
            verdict(k8s("", "", "", false, Unknown), ME, false, None),
            Foreign
        );
        assert_eq!(
            verdict(k8s("", "", "i1", true, Unknown), ME, false, None),
            Foreign
        );
        assert_eq!(
            verdict(k8s("notes", "test", "", true, Same), ME, true, None),
            Foreign
        );
    }

    #[test]
    fn a_kubernetes_namespace_and_a_generated_secret() {
        let ns = |instance, written, recorded| {
            namespace(annotated(
                mark("notes", "test", "", instance),
                written,
                recorded,
            ))
        };
        let anyone = || namespace(annotated(Mark::default(), false, Unknown));
        assert_eq!(verdict(anyone(), ME, false, None), held("whoever made it"));
        assert_eq!(
            verdict(ns("i0", false, Unknown), ME, false, None),
            held("whoever made it")
        );
        assert_eq!(
            verdict(ns("i0", true, Unknown), ME, false, None),
            Generation("i0".into())
        );
        assert_eq!(verdict(ns("i1", true, Different), ME, true, None), Replaced);
        assert_eq!(
            verdict(ns("i1", false, Different), ME, true, None),
            held("whoever made it")
        );
        let secret = Evidence {
            never_taken: Some("whoever wrote it".into()),
            ..annotated(mark("notes", "test", "", "i0"), true, Unknown)
        };
        assert_eq!(verdict(secret, ME, false, None), held("whoever wrote it"));
    }

    #[test]
    fn cloudflare_identities_names_and_workers() {
        assert_eq!(verdict(remote(Same, false), ME, true, None), Ours);
        assert_eq!(verdict(remote(Different, true), ME, true, None), Replaced);
        assert_eq!(verdict(remote(Unknown, true), ME, false, None), Ours);
        assert_eq!(verdict(remote(Unknown, false), ME, false, None), Foreign);
        assert_eq!(verdict(worker("i1"), ME, true, None), Ours);
        assert_eq!(
            verdict(worker("i2"), ME, true, None),
            held("the owner of Worker api")
        );
        assert_eq!(
            verdict(worker(""), ME, true, None),
            held("the owner of Worker api")
        );
    }

    #[test]
    fn cloudflare_domains_and_their_workers() {
        assert_eq!(verdict(domain(Different), ME, true, Some(true)), Ours);
        assert_eq!(verdict(domain(Unknown), ME, false, Some(true)), Made);
        assert_eq!(verdict(domain(Different), ME, true, Some(false)), Replaced);
        assert_eq!(verdict(domain(Same), ME, true, Some(false)), Ours);
        assert_eq!(verdict(domain(Unknown), ME, false, Some(false)), Foreign);
        let current = held("the current binding");
        assert_eq!(verdict(binding(Same, true), ME, true, Some(true)), Ours);
        assert_eq!(
            verdict(binding(Different, true), ME, true, Some(true)),
            current
        );
        assert_eq!(verdict(binding(Same, false), ME, true, None), current);
    }

    #[test]
    fn a_write_goes_to_what_is_ours_or_to_what_the_engine_found_unchanged() {
        let ours = tagged(mark("notes", "test", "Data", "i1"));
        assert!(may_write(&ours, None, ME, false, None));
        let found = tagged(Mark::default());
        assert!(!may_write(&found, None, ME, false, None));
        assert!(may_write(&found, Some(&found), ME, false, None));
        let retagged = tagged(mark("", "", "", "i9"));
        assert!(!may_write(&retagged, Some(&found), ME, false, None));
        let adopted = remote(Unknown, false);
        assert!(may_write(
            &remote(Same, false),
            Some(&adopted),
            ME,
            true,
            None
        ));
        assert!(!may_write(
            &remote(Different, false),
            Some(&adopted),
            ME,
            true,
            None
        ));
        let theirs = tagged(mark("shop", "prod", "Data", "i9"));
        assert!(!may_write(&theirs, Some(&theirs), ME, false, None));
        let routed = binding(Same, true);
        assert!(!may_write(&routed, None, ME, true, None));
        assert!(may_write(&routed, Some(&routed), ME, true, None));
        assert!(may_write(&routed, None, ME, true, Some(true)));
        assert!(may_write(
            &binding(Unknown, true),
            None,
            ME,
            false,
            Some(true)
        ));
        assert!(!may_write(
            &binding(Different, true),
            None,
            ME,
            true,
            Some(true)
        ));
        let free = function(tagged(Mark::default()));
        assert!(!may_write(&free, None, ME, false, None));
        assert!(may_write(&free, Some(&free), ME, false, None));
    }
}
