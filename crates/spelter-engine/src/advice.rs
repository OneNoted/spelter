//! What a refusal tells a person to write, kept apart from the refusal.
//!
//! The engine knows no language, so the advice in a refusal is data: the
//! engine says what is wrong in its own words and asks
//! [`Options::advise`](crate::Options::advise) how to say what to write.
//! The default, [`Advice::plain`], says what to do in words alone. A
//! language's SDK gives its own function, and every refusal that carries
//! advice reads in that language.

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
    /// which the plan keeps: keep the one, or let the other go with it.
    KeepOrLetGo {
        /// What the plan deletes.
        container: String,
        /// What is in it and kept.
        contained: String,
    },
    /// The plan deletes `id`, and that deletes with it what the stack
    /// does not declare: say on `id` that it may go with whatever it
    /// holds, or keep it.
    TakeOrKeep {
        /// What the plan deletes.
        id: String,
        /// Whether the program still declares it. A resource it no longer
        /// declares, or a stage it destroys, is deleted by what state
        /// recorded, so the choice must be declared and deployed first.
        declared: bool,
    },
    /// The resource `id` no longer holds its object, and the stack can
    /// stop managing it without touching the object.
    Forget {
        /// The resource whose object someone else holds.
        id: String,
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
                contained,
            } => format!(
                "Keep {container} when it is removed, or say on {contained} that it is deleted with it"
            ),
            Advice::TakeOrKeep { id, declared: true } => format!(
                "Say on {id} itself that it may be deleted with whatever it holds, or keep it when it is removed"
            ),
            Advice::TakeOrKeep {
                id,
                declared: false,
            } => format!(
                "Declare {id} again, saying on it that it may be deleted with whatever it holds or that it is kept, and deploy that first: a removal reads that choice from state"
            ),
            Advice::Forget { id } => {
                format!("To leave it and forget {id}, remove {id} from the stage's state")
            }
        }
    }
}
