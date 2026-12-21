#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deletion {
    Replaced { keep: bool },
    Removed,
    Destroyed,
    Updated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Advice {
    Rename {
        id: String,
        old: String,
    },
    KeepOrLetGo {
        container: String,
        deletion: Deletion,
        contained: String,
        declared: bool,
        retains: bool,
    },
    TakeOrKeep {
        id: String,
        deletion: Deletion,
    },
    AllowReplacement {
        id: String,
    },
    Forget {
        id: String,
    },
    ForgetGone {
        id: String,
    },
    Unprotect,
    Adopt {
        kept: bool,
    },
    EveryOne,
    Details,
    Pattern {
        exclude: bool,
    },
    Negated,
    LocalProvider,
    LocalProviders,
    ProviderNames,
    ProviderGone {
        origin: Option<String>,
    },
    ResolvedPolicies,
    Force {
        supply: bool,
    },
    Lean {
        toolchain: String,
    },
}

impl Advice {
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
                    Deletion::Updated => {
                        Some(format!("Change {container} so that it leaves the object in place"))
                    }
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
                Deletion::Updated => format!(
                    "Say on {id} that this write may delete what goes with it, or change the declaration to keep it"
                ),
            },
            Advice::AllowReplacement { id } => format!(
                "First allow deletion on removal for {id} and deploy without replacing it. Then make the change that replaces it"
            ),
            Advice::Forget { id } => {
                format!("To leave it and forget {id}, remove {id} from the stage's state")
            }
            Advice::ForgetGone { id } => format!("To forget {id}, remove {id} from the stage's state"),
            Advice::Unprotect => "Deploy it without protection first".to_owned(),
            Advice::Adopt { kept: false } => "deploy allowing adoption to take it over".to_owned(),
            Advice::Adopt { kept: true } => "deploy allowing adoption to take it back".to_owned(),
            Advice::EveryOne => "the plan as data names every one".to_owned(),
            Advice::Details => "the plan as data has all of it".to_owned(),
            Advice::Pattern { exclude: false } => "the pattern to include".to_owned(),
            Advice::Pattern { exclude: true } => "the pattern to exclude".to_owned(),
            Advice::Negated => {
                "exclude what a negated pattern would leave out instead".to_owned()
            }
            Advice::LocalProvider => {
                "Register a local provider for it in the program".to_owned()
            }
            Advice::LocalProviders => "A local plan and deploy use only the local providers the program registers; a local development session runs a stack locally without them when its provider has a local session".to_owned(),
            Advice::ProviderNames => "Give each configuration a name of its own".to_owned(),
            Advice::ProviderGone { origin: Some(origin) } => {
                format!("give the program the provider from {origin} again")
            }
            Advice::ProviderGone { origin: None } => "add its provider back".to_owned(),
            Advice::ResolvedPolicies => {
                "Take them from the permissions of a resolved plan".to_owned()
            }
            Advice::Force { supply: true } => {
                "Deploy, reviewing every object again, to supply it".to_owned()
            }
            Advice::Force { supply: false } => {
                "Deploy, reviewing every object again, to review the change".to_owned()
            }
            Advice::Lean { toolchain } => format!("Install Lean {toolchain} where this runs"),
        }
    }
}

fn sentence(words: &str) -> String {
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
