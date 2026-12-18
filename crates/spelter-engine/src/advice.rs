//! What a refusal tells a person to write, kept apart from the refusal.
//!
//! The engine knows no language, so the advice in a refusal is data: the
//! engine says what is wrong in its own words and asks
//! [`Options::advise`](crate::Options::advise) how to say what to write.
//! The default, [`Advice::plain`], says what to do in words alone. A
//! language's SDK gives its own function, and every refusal that carries
//! advice reads in that language.
//!
//! Advice must lead somewhere: what it offers, the next plan accepts. So
//! each kind carries what decides that, such as which [`Deletion`] a
//! refusal is about.

/// Which deletion of a resource a refusal is about. What may be written
/// about it, and when it counts, differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deletion {
    /// A replacement deletes the object it replaces. The program still
    /// declares the resource, so what it says now counts. `keep` says
    /// whether the old object could be kept instead: not when the
    /// replacement takes its place at the same address.
    Replaced {
        /// The old object can be kept.
        keep: bool,
    },
    /// The program no longer declares the resource, so state's record of
    /// what its removal does counts, and a choice must be declared and
    /// deployed first.
    Removed,
    /// The stage is destroyed. State's record counts here too, whether or
    /// not the program still declares the resource.
    Destroyed,
}

/// What a person can write about a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Advice {
    /// The resource `id` may be `old` under a new ID: `old` still holds
    /// the object that `id` addresses.
    Rename {
        /// The resource being planned.
        id: String,
        /// The resource of the stage that holds its object.
        old: String,
    },
    /// The plan deletes `container`, and that deletes `contained` with it,
    /// which the plan keeps: keep the one, or let the other go too.
    KeepOrLetGo {
        /// What the plan deletes.
        container: String,
        /// Which deletion of it.
        deletion: Deletion,
        /// What is in it and kept.
        contained: String,
        /// The program declares `contained`. Otherwise state keeps it: it
        /// is retained, or a partial deploy leaves it alone.
        declared: bool,
        /// `contained` is kept when it is removed, so the program must
        /// say it may go before it stops declaring it.
        retains: bool,
    },
    /// The plan deletes `id`, and that deletes with it what holds data or
    /// what could not be looked into, and the program has not said on `id`
    /// that it may go with whatever it holds: say so, or keep it.
    TakeOrKeep {
        /// What the plan deletes.
        id: String,
        /// Which deletion of it.
        deletion: Deletion,
    },
    /// The resource `id` no longer holds its object, and the stack can
    /// stop managing it without touching the object.
    Forget {
        /// The resource whose object someone else holds.
        id: String,
    },
    /// A protected resource cannot be deleted or replaced: lift its
    /// protection in a deploy first.
    Unprotect,
    /// An object is in the way that this stack did not create, or that an
    /// earlier deploy or destroy of this stack and stage kept: a deploy
    /// that allows adoption takes it.
    Adopt {
        /// This stack and stage kept it earlier: adopting takes it back.
        kept: bool,
    },
}

impl Advice {
    /// What to do, in words alone, for a program in any language.
    pub fn plain(&self) -> String {
        match self {
            Advice::Rename { id, old } => {
                format!("If {id} is {old} under a new ID, declare {id} as renamed from {old}")
            }
            Advice::KeepOrLetGo {
                container,
                deletion,
                contained,
                declared,
                retains,
            } => {
                let keep = match deletion {
                    Deletion::Replaced { keep: true } => {
                        Some(format!("Keep the object {container} replaces"))
                    }
                    Deletion::Replaced { keep: false } => None,
                    Deletion::Removed => Some(format!(
                        "Declare {container} again, saying it is kept on removal, and deploy that first"
                    )),
                    Deletion::Destroyed => Some(format!(
                        "Deploy {container} saying it is kept on removal first"
                    )),
                };
                let go = match (declared, retains) {
                    (true, false) => format!("stop declaring {contained}, so that it goes too"),
                    (true, true) => format!(
                        "deploy {contained} saying that it may be deleted with whatever it holds, then stop declaring it"
                    ),
                    (false, _) => format!(
                        "deploy {contained} saying that it may be deleted with whatever it holds first, so that it goes too"
                    ),
                };
                match keep {
                    Some(keep) => format!("{keep}, or {go}"),
                    None => sentence(&go),
                }
            }
            Advice::TakeOrKeep { id, deletion } => match deletion {
                Deletion::Replaced { keep: true } => format!(
                    "Say on {id} that the object it replaces may be deleted with whatever it holds, or that it is kept"
                ),
                Deletion::Replaced { keep: false } => format!(
                    "Say on {id} that the object it replaces may be deleted with whatever it holds"
                ),
                Deletion::Removed => format!(
                    "Declare {id} again, saying on it that it may be deleted with whatever it holds or that it is kept, and deploy that first: a removal reads that choice from state"
                ),
                Deletion::Destroyed => format!(
                    "Deploy {id} saying on it that it may be deleted with whatever it holds, or that it is kept, before destroying the stage: a destroy reads that choice from state"
                ),
            },
            Advice::Forget { id } => {
                format!("To leave it and forget {id}, remove {id} from the stage's state")
            }
            Advice::Unprotect => "Deploy it without protection first".to_owned(),
            Advice::Adopt { kept: false } => "deploy allowing adoption to take it over".to_owned(),
            Advice::Adopt { kept: true } => "deploy allowing adoption to take it back".to_owned(),
        }
    }
}

/// A sentence that begins with `words`.
fn sentence(words: &str) -> String {
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
