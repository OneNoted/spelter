use std::any::TypeId;
use std::collections::{BTreeSet, HashMap};
use std::panic::Location;

use crate::resource::{Declare, Resource, StackInfo};
use crate::scope::Scope;

#[derive(Default)]
pub(crate) struct Targets {
    added: HashMap<(TypeId, Vec<String>), BTreeSet<String>>,
    below_root: HashMap<(&'static str, String), BTreeSet<String>>,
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
    settings: BTreeSet<String>,
    origins: Vec<&'static Location<'static>>,
}

pub(crate) enum Outcome {
    Added(String),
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
    D::default()
        .declare_in(&Scope::detached(&stack.name, &stack.stage))
        .declaration()
        .id
        .clone()
}

fn place(path: &[String]) -> String {
    match path {
        [] => "a scope at the root of the stack".to_string(),
        _ => format!("scope {:?}", path.join("/")),
    }
}

fn short(name: &str) -> &str {
    let plain = name.split('<').next().unwrap_or(name);
    let start = plain.rfind("::").map_or(0, |at| at + 2);
    &name[start..]
}

impl Targets {
    pub(crate) fn placeholder(index: usize) -> String {
        format!("?{index}")
    }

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
