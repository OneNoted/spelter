//! What a refusal tells a Rust program to write. The engine says what is
//! wrong and hands the advice over as data; these are its words in Rust.

use spelter_engine::{Advice, Deletion};

/// The advice in the words of this SDK and its command line.
pub(crate) fn rust(advice: &Advice) -> String {
    match advice {
        Advice::Rename { id, old } => format!(
            "If {id} is {old} under a new ID, declare it with .renamed_from({:?})",
            relative(id, old)
        ),
        Advice::KeepOrLetGo {
            container,
            deletion,
            contained,
            declared,
            retains,
        } => {
            let keep = match deletion {
                Deletion::Replaced { keep: true } => Some(format!(
                    "Keep the object {container} replaces with .retain() on {container}"
                )),
                Deletion::Replaced { keep: false } => None,
                Deletion::Removed => Some(format!(
                    "Declare {container} again with .retain() and deploy that first"
                )),
                Deletion::Destroyed => Some(format!("Deploy {container} with .retain() first")),
                Deletion::Updated => Some(format!("Change {container} so that it leaves the object in place")),
            };
            let go = match (declared, retains) {
                (true, false) => format!("stop declaring {contained}, so that it goes too"),
                (true, true) => {
                    format!("deploy {contained} with .destroy(), then stop declaring it")
                }
                (false, _) => {
                    format!("deploy {contained} with .destroy() first, so that it goes too")
                }
            };
            match keep {
                Some(keep) => format!("{keep}, or {go}"),
                None => sentence(&go),
            }
        }
        Advice::TakeOrKeep { id, deletion } => match deletion {
            Deletion::Replaced { keep: true } => format!(
                "Write .destroy() on {id} to delete the object it replaces with whatever it holds, or .retain() to keep that object"
            ),
            Deletion::Replaced { keep: false } => format!(
                "Write .destroy() on {id} to delete the object it replaces with whatever it holds"
            ),
            Deletion::Removed => format!(
                "Declare {id} again with .destroy() to delete it with whatever it holds, or with .retain() to keep it, and deploy that first: a removal reads that choice from state"
            ),
            Deletion::Destroyed => format!(
                "Deploy {id} with .destroy() to delete it with whatever it holds, or with .retain() to keep it, before destroying the stage: a destroy reads that choice from state"
            ),
            Deletion::Updated => format!(
                "Write .destroy() on {id} to let this write delete what goes with it, or change the declaration to keep it"
            ),
        },
        Advice::AllowReplacement { id } => format!(
            "First put .destroy() on {id} and deploy without replacing it. Then make the change that replaces it"
        ),
        Advice::Forget { id } => {
            format!("To leave it and forget {id}: cargo spelter state delete {id}")
        }
        Advice::Unprotect => "Deploy it without .protect() first".to_owned(),
        Advice::Adopt { kept: false } => "if you moved state, run cargo spelter --backend NAME plan. Only use cargo spelter deploy --adopt for an unmanaged object".to_owned(),
        Advice::Adopt { kept: true } => "deploy with --adopt to take it back".to_owned(),
        Advice::EveryOne => "cargo spelter plan --json names every one".to_owned(),
        Advice::Details => "plan --json for details".to_owned(),
        Advice::Pattern { exclude: false } => "--include pattern".to_owned(),
        Advice::Pattern { exclude: true } => "--exclude pattern".to_owned(),
        Advice::Negated => "use --exclude instead of a negated pattern".to_owned(),
        Advice::LocalProvider => "Register it with Stack::provide_local".to_owned(),
        Advice::LocalProviders => "Plan and deploy with --local use only the local providers the program registers with Stack::provide_local; `cargo spelter dev` runs a stack locally without them when its provider has a local session".to_owned(),
        Advice::ProviderNames => "Register distinct names with Stack::provide_as".to_owned(),
        Advice::ProviderGone {
            origin: Some(origin),
        } => format!("depend on `{origin}` again"),
        Advice::ResolvedPolicies => "Use permissions FILE --json".to_owned(),
        Advice::Force { supply: true } => "Run deploy --force to supply it".to_owned(),
        Advice::Force { supply: false } => "Run deploy --force to review the change".to_owned(),
        Advice::Lean { toolchain } => {
            format!("Install the Lean toolchain {toolchain} with elan and put lean on PATH")
        }
        other => other.plain(),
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

    /// Every kind of advice, with each deletion it can be about.
    fn every() -> Vec<Advice> {
        let deletions = [
            Deletion::Replaced { keep: true },
            Deletion::Replaced { keep: false },
            Deletion::Removed,
            Deletion::Destroyed,
            Deletion::Updated,
        ];
        let mut all = vec![
            Advice::Rename {
                id: "moved".into(),
                old: "data".into(),
            },
            Advice::AllowReplacement { id: "data".into() },
            Advice::Forget { id: "data".into() },
            Advice::Unprotect,
            Advice::Adopt { kept: false },
            Advice::Adopt { kept: true },
            Advice::EveryOne,
            Advice::Details,
            Advice::Pattern { exclude: false },
            Advice::Pattern { exclude: true },
            Advice::Negated,
            Advice::LocalProvider,
            Advice::LocalProviders,
            Advice::ProviderNames,
            Advice::ProviderGone {
                origin: Some("spelter-kubernetes".into()),
            },
            Advice::ProviderGone { origin: None },
            Advice::ResolvedPolicies,
            Advice::Force { supply: true },
            Advice::Force { supply: false },
            Advice::Lean {
                toolchain: "leanprover/lean4:v4.0.0".into(),
            },
        ];
        for deletion in deletions {
            all.push(Advice::TakeOrKeep {
                id: "Namespace".into(),
                deletion,
            });
            for (declared, retains) in [(true, false), (true, true), (false, true)] {
                all.push(Advice::KeepOrLetGo {
                    container: "Namespace".into(),
                    deletion,
                    contained: "data".into(),
                    declared,
                    retains,
                });
            }
        }
        all
    }

    /// The engine's own words name no language's syntax and no command
    /// line; these name Rust's and the command line's.
    #[test]
    fn the_engine_speaks_plainly_and_the_sdk_in_rust() {
        for advice in &every() {
            let plain = advice.plain();
            assert!(
                !plain.contains('(')
                    && !plain.contains("cargo")
                    && !plain.contains("--")
                    && !plain.contains("::")
                    && !plain.contains("json")
                    && !plain.contains("PATH")
                    && !plain.contains("elan"),
                "{plain}"
            );
            // The same words only where nothing is to be written.
            if rust(advice) == plain {
                for written in ["say", "kept", "protection", "adoption", "state"] {
                    assert!(!plain.contains(written), "{plain}");
                }
            }
        }
    }

    /// Advice never offers what the next plan refuses: a replacement that
    /// takes its old object's place cannot keep that object, and what
    /// state decides must be deployed before a removal or destroy reads
    /// it. A destroy of the stage does not ask to declare again what the
    /// program may still declare.
    #[test]
    fn advice_offers_only_what_the_next_plan_accepts() {
        for advice in every() {
            let words = rust(&advice);
            match &advice {
                Advice::TakeOrKeep { deletion, .. } => match deletion {
                    Deletion::Replaced { keep } => {
                        assert_eq!(words.contains(".retain()"), *keep, "{words}");
                        assert!(!words.contains("first"), "{words}");
                    }
                    Deletion::Removed => assert!(words.contains("deploy that first"), "{words}"),
                    Deletion::Destroyed => {
                        assert!(!words.contains("Declare"), "{words}");
                        assert!(words.contains("before destroying the stage"), "{words}");
                    }
                    // The program declares it and says now: nothing to
                    // deploy first, and nothing to keep but by the update.
                    Deletion::Updated => {
                        assert!(
                            !words.contains("first") && !words.contains(".retain()"),
                            "{words}"
                        );
                    }
                },
                Advice::KeepOrLetGo {
                    deletion, declared, ..
                } => {
                    match deletion {
                        Deletion::Replaced { keep } => {
                            assert_eq!(words.contains(".retain()"), *keep, "{words}")
                        }
                        Deletion::Removed => {
                            assert!(words.contains("deploy that first"), "{words}")
                        }
                        Deletion::Destroyed => {
                            assert!(!words.contains("Declare"), "{words}");
                            assert!(words.contains(".retain() first"), "{words}");
                        }
                        Deletion::Updated => assert!(!words.contains(".retain()"), "{words}"),
                    }
                    // What state keeps goes only once its word is deployed.
                    if !declared {
                        assert!(words.contains(".destroy() first"), "{words}");
                    }
                }
                _ => {}
            }
            if let Advice::KeepOrLetGo {
                declared: true,
                retains: true,
                ..
            } = &advice
            {
                // Stopping to declare what is retained forgets it, and the
                // plan would still keep it.
                assert!(words.contains(".destroy(), then stop declaring"), "{words}");
            }
        }
    }
}
