//! What a refusal tells a person to write, kept apart from the refusal.
//!
//! The engine knows no language, so the advice in a refusal is data: the
//! engine says what is wrong in its own words and asks
//! [`Options::advise`](crate::Options::advise) how to say what to write.
//! The default speaks for the Rust SDK and its command line. A command line
//! for another language gives its own function, and every refusal that
//! carries advice reads in that language.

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
    /// The resource `id` no longer holds its object, and the stack can
    /// stop managing it without touching the object.
    Forget {
        /// The resource whose object someone else holds.
        id: String,
    },
}

impl Advice {
    /// The words of the Rust SDK.
    pub fn rust(&self) -> String {
        match self {
            Advice::Rename { id, old } => format!(
                "If {id} is {old} under a new ID, declare it with .renamed_from({:?})",
                relative(id, old)
            ),
            Advice::KeepOrLetGo {
                container,
                contained,
            } => format!(
                "Keep {container} with .retain(), or let {contained} go with it: .destroy() on {contained}"
            ),
            Advice::Forget { id } => {
                format!("To leave it and forget {id}: cargo spelter state delete {id}")
            }
        }
    }
}

/// How `renamed_from` on the resource `id` names the ID `old`: relative to
/// the scope of `id` where they share it, from the root otherwise.
fn relative(id: &str, old: &str) -> String {
    let scope = |id: &str| id.rsplit_once('/').map(|(scope, _)| scope.to_owned());
    match (scope(id), scope(old)) {
        (a, b) if a == b => old.rsplit('/').next().unwrap_or(old).to_owned(),
        _ => format!("/{old}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rename_names_the_old_id_as_renamed_from_reads_it() {
        let advice = |id: &str, old: &str| {
            Advice::Rename {
                id: id.into(),
                old: old.into(),
            }
            .rust()
        };
        assert!(advice("moved", "data").ends_with(".renamed_from(\"data\")"));
        assert!(advice("next/moved", "next/data").ends_with(".renamed_from(\"data\")"));
        assert!(advice("next/moved", "data").ends_with(".renamed_from(\"/data\")"));
        assert!(advice("moved", "old/data").ends_with(".renamed_from(\"/old/data\")"));
    }
}
