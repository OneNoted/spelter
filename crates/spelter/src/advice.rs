//! What a refusal tells a Rust program to write. The engine says what is
//! wrong and hands the advice over as data; these are its words in Rust.

use spelter_engine::Advice;

/// The advice in the words of this SDK and its command line.
pub(crate) fn rust(advice: &Advice) -> String {
    match advice {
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
        Advice::TakeOrKeep { id, declared: true } => format!(
            "Write .destroy() on {id} to delete it with whatever it holds, or .retain() to keep it"
        ),
        Advice::TakeOrKeep {
            id,
            declared: false,
        } => format!(
            "Declare {id} again with .destroy() to delete it with whatever it holds, or with .retain() to keep it, and deploy that first: a removal reads that choice from state"
        ),
        Advice::Forget { id } => {
            format!("To leave it and forget {id}: cargo spelter state delete {id}")
        }
        other => other.plain(),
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
            rust(&Advice::Rename {
                id: id.into(),
                old: old.into(),
            })
        };
        assert!(advice("moved", "data").ends_with(".renamed_from(\"data\")"));
        assert!(advice("next/moved", "next/data").ends_with(".renamed_from(\"data\")"));
        assert!(advice("next/moved", "data").ends_with(".renamed_from(\"/data\")"));
        assert!(advice("moved", "old/data").ends_with(".renamed_from(\"/old/data\")"));
    }

    /// The engine's own words name no language's syntax; these name Rust's.
    #[test]
    fn the_engine_speaks_plainly_and_the_sdk_in_rust() {
        let all = [
            Advice::Rename {
                id: "moved".into(),
                old: "data".into(),
            },
            Advice::KeepOrLetGo {
                container: "Namespace".into(),
                contained: "data".into(),
            },
            Advice::TakeOrKeep {
                id: "Namespace".into(),
                declared: true,
            },
            Advice::TakeOrKeep {
                id: "Namespace".into(),
                declared: false,
            },
            Advice::Forget { id: "data".into() },
        ];
        for advice in &all {
            let plain = advice.plain();
            assert!(!plain.contains('(') && !plain.contains("cargo"), "{plain}");
            assert_ne!(rust(advice), plain);
        }
    }
}
