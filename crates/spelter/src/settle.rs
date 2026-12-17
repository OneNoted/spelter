//! Which resource a capability that names a declared type uses.
//!
//! A type lives where it is added: the scope that adds it and every scope
//! below use that one. If no scope on the way to the root adds it, it is
//! declared at the root. Nothing is decided while the program runs, so the
//! order of its calls does not matter. A capability gets a placeholder,
//! and the answer is settled once the program has finished.
//!
//! The deployer and the running artifact both settle with this rule, in
//! [`Scope::settle`]. A function that the program only names is declared
//! at the root by the deployer, and the same step declares it inside the
//! artifact, where that declaration is how the artifact finds its handler.
//!
//! Falling to the root is right when nothing on the way asked for more. It
//! is refused when the scope that names the type has settings the root
//! does not, or when a resource of the same kind and name was added
//! somewhere the scope cannot see: either way the program meant another
//! resource than the root's.

use std::any::TypeId;
use std::collections::{BTreeSet, HashMap};
use std::panic::Location;

use crate::resource::{Declare, Resource, StackInfo};
use crate::scope::Scope;

/// What each scope added and what each scope named, by declared type.
#[derive(Default)]
pub(crate) struct Targets {
    /// The IDs each scope gave each declared type.
    added: HashMap<(TypeId, Vec<String>), BTreeSet<String>>,
    /// What scopes below the root added, by kind and by the ID it has
    /// within its scope.
    below_root: HashMap<(&'static str, String), BTreeSet<String>>,
    /// What was asked for, in order. The index is the placeholder.
    wanted: Vec<Wanted>,
    asked: HashMap<(TypeId, Vec<String>), usize>,
}

struct Wanted {
    declared_as: TypeId,
    name: &'static str,
    kind: &'static str,
    path: Vec<String>,
    local: fn(&StackInfo) -> String,
    declare: fn(&Scope) -> String,
    /// What the scopes that named it would have given it and the root
    /// does not.
    settings: BTreeSet<String>,
    origins: Vec<&'static Location<'static>>,
}

/// What a placeholder stands for, once the program has finished.
pub(crate) enum Outcome {
    /// The ID of what a scope added.
    Added(String),
    /// Nothing on the way to the root adds the type. Declare it there, and
    /// report what is wrong with that, if anything is.
    Declare {
        declare: fn(&Scope) -> String,
        origins: Vec<&'static Location<'static>>,
        problems: Vec<String>,
    },
}

fn declare_at_root<D: Declare + Default + 'static>(root: &Scope) -> String {
    root.add(D::default()).key().to_owned()
}

fn local_id<D: Declare + Default>(stack: &StackInfo) -> String {
    D::default().declare(stack).declaration().id.clone()
}

fn place(path: &[String]) -> String {
    match path {
        [] => "a scope at the root of the stack".to_string(),
        _ => format!("scope {:?}", path.join("/")),
    }
}

/// The type's name without its module path, as a program writes it.
fn short(name: &str) -> &str {
    let plain = name.split('<').next().unwrap_or(name);
    let start = plain.rfind("::").map_or(0, |at| at + 2);
    &name[start..]
}

impl Targets {
    /// The ID a capability is handed until the program has finished. No
    /// declared ID can look like it.
    pub(crate) fn placeholder(index: usize) -> String {
        format!("?{index}")
    }

    /// Remember that the scope at `path` added `D`, a resource of the kind
    /// `kind`, as `id`.
    pub(crate) fn added(
        &mut self,
        declared_as: TypeId,
        kind: &'static str,
        path: &[String],
        id: &str,
    ) {
        self.added
            .entry((declared_as, path.to_vec()))
            .or_default()
            .insert(id.to_owned());
        if !path.is_empty() {
            let local = id.rsplit('/').next().unwrap_or(id);
            self.below_root
                .entry((kind, local.to_owned()))
                .or_default()
                .insert(id.to_owned());
        }
    }

    /// A capability in the scope at `path` names `D`. `settings` says what
    /// that scope gives what it adds and the root does not.
    pub(crate) fn want<D: Declare + Default + 'static>(
        &mut self,
        path: &[String],
        settings: Vec<String>,
        origin: Option<&'static Location<'static>>,
    ) -> String {
        let key = (TypeId::of::<D>(), path.to_vec());
        let index = *self.asked.entry(key).or_insert_with(|| {
            self.wanted.push(Wanted {
                declared_as: TypeId::of::<D>(),
                name: std::any::type_name::<D>(),
                kind: <D::Resource as Resource>::TYPE,
                path: path.to_vec(),
                local: local_id::<D>,
                declare: declare_at_root::<D>,
                settings: BTreeSet::new(),
                origins: Vec::new(),
            });
            self.wanted.len() - 1
        });
        let wanted = &mut self.wanted[index];
        wanted.settings.extend(settings);
        if let Some(origin) = origin
            && !wanted.origins.contains(&origin)
        {
            wanted.origins.push(origin);
        }
        Self::placeholder(index)
    }

    /// Settle the placeholder `index`: the nearest scope at or above the
    /// one that asked that adds the type, or the root. `None` once every
    /// placeholder is settled.
    pub(crate) fn settle(
        &mut self,
        index: usize,
        stack: &StackInfo,
    ) -> Option<Result<Outcome, String>> {
        let wanted = self.wanted.get_mut(index)?;
        let found = (0..=wanted.path.len()).rev().find_map(|depth| {
            self.added
                .get(&(wanted.declared_as, wanted.path[..depth].to_vec()))
                .map(|ids| (depth, ids))
        });
        Some(match found {
            Some((_, ids)) if ids.len() == 1 => Ok(Outcome::Added(
                ids.iter().next().cloned().unwrap_or_default(),
            )),
            Some((depth, ids)) => Err(format!(
                "{} is added more than once in {}, as {}. A capability that names the type cannot choose. Add it once, or bind one with Scope::bind",
                wanted.name,
                match depth {
                    0 => "the root of the stack".to_string(),
                    _ => format!("scope {:?}", wanted.path[..depth].join("/")),
                },
                ids.iter()
                    .map(|id| format!("{id:?}"))
                    .collect::<Vec<_>>()
                    .join(" and "),
            )),
            None => {
                let mut problems = Vec::new();
                let here = place(&wanted.path);
                let fix = format!(
                    "Add the type in the scope that should own it, as in `.add({})`",
                    short(wanted.name)
                );
                if !wanted.settings.is_empty() {
                    problems.push(format!(
                        "{} is named in {here}, which has {}, but no scope on the way to the root adds it, so it would be declared at the root of the stack without {}. {fix}",
                        wanted.name,
                        wanted.settings.iter().cloned().collect::<Vec<_>>().join(" and "),
                        if wanted.settings.len() == 1 { "it" } else { "them" },
                    ));
                }
                let local = (wanted.local)(stack);
                if let Some(elsewhere) = self.below_root.get(&(wanted.kind, local.clone())) {
                    problems.push(format!(
                        "{} is named in {here}, but no scope on the way to the root adds it, so it would be declared at the root of the stack as {local:?}, apart from the {} {} added in {}. {fix}, at or above {here}, rather than a resource of the same name",
                        wanted.name,
                        wanted.kind,
                        elsewhere
                            .iter()
                            .map(|id| format!("{id:?}"))
                            .collect::<Vec<_>>()
                            .join(" and "),
                        if elsewhere.len() == 1 { "another scope" } else { "other scopes" },
                    ));
                }
                Ok(Outcome::Declare {
                    declare: wanted.declare,
                    origins: std::mem::take(&mut wanted.origins),
                    problems,
                })
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_type_is_named_without_its_module_path() {
        assert_eq!(super::short("jobs::Jobs"), "Jobs");
        assert_eq!(super::short("Jobs"), "Jobs");
        assert_eq!(super::short("app::Pair<app::Left>"), "Pair<app::Left>");
    }
}
