/// Which deletion of a resource a refusal is about. What may be written about
/// it, and when it counts, differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deletion {
    /// The program still declares the resource, so its current word counts.
    Replaced {
        /// The old object could be kept instead. Not when the replacement
        /// takes its address.
        keep: bool,
    },
    /// The program no longer declares the resource, so state's recorded choice
    /// counts, and a new choice must be deployed first.
    Removed,
    /// The stage is destroyed. State's recorded choice counts, declared or not.
    Destroyed,
    /// An update deletes what goes with the resource, such as the claims a
    /// scale-down deletes. The current word counts, and the object itself
    /// stays.
    Updated,
}

/// What a person can write about a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Advice {
    /// `old` still holds the object `id` addresses, so `id` may be `old` under
    /// a new ID.
    Rename {
        /// The resource being planned.
        id: String,
        /// The resource of the stage that holds its object.
        old: String,
    },
    /// Deleting `container` deletes `contained`, which the plan keeps: keep the
    /// one or let both go.
    KeepOrLetGo {
        container: String,
        deletion: Deletion,
        contained: String,
        /// The program declares `contained`. Otherwise state keeps it: it is
        /// retained, or a partial deploy leaves it alone.
        declared: bool,
        /// `contained` is kept on removal, so the program must say it may go
        /// before it stops declaring it.
        retains: bool,
    },
    /// Deleting `id` takes data or what could not be looked into, and the
    /// program has not consented on `id`: consent, or keep it.
    TakeOrKeep {
        id: String,
        deletion: Deletion,
    },
    AllowReplacement {
        id: String,
    },
    /// `id` no longer holds its object, and the stack can stop managing it
    /// without touching the object.
    Forget {
        id: String,
    },
    /// The object of `id` is gone and its kind cannot be made again, so the
    /// stack can stop managing it.
    ForgetGone {
        id: String,
    },
    /// Lift the resource's protection in a deploy before deleting or replacing
    /// it.
    Unprotect,
    /// An object is in the way that this stack did not create, or that an
    /// earlier deploy or destroy of this stack and stage kept. A deploy that
    /// allows adoption takes it.
    Adopt {
        /// This stack and stage kept it earlier, so adopting takes it back.
        kept: bool,
    },
    /// A plan counted many objects of one kind: where each is named.
    EveryOne,
    /// A plan shortened a large value: where all of it is.
    Details,
    /// A partial deploy's pattern, to include or exclude resources.
    Pattern {
        exclude: bool,
    },
    /// A selection pattern was negated: exclude instead.
    Negated,
    /// A resource needs a local provider the program has not registered.
    LocalProvider,
    /// Several resources need unregistered local providers.
    LocalProviders,
    /// Two configurations of one provider share a name.
    ProviderNames,
    /// State holds a resource whose provider the program no longer has.
    ProviderGone {
        /// The package the type came from, if state recorded it.
        origin: Option<String>,
    },
    /// A permission check needs resolved policies.
    ResolvedPolicies,
    /// A repair from state cannot do this; a deploy that reviews every object
    /// can.
    Force {
        /// It supplies a secret that state only fingerprints.
        supply: bool,
    },
    /// A Lean check cannot find its toolchain.
    Lean {
        /// As its pin names it.
        toolchain: String,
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
