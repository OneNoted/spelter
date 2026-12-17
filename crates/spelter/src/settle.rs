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

use std::any::TypeId;
use std::collections::{BTreeSet, HashMap};
use std::panic::Location;

use crate::resource::Declare;
use crate::scope::Scope;

/// What each scope added and what each scope named, by declared type.
#[derive(Default)]
pub(crate) struct Targets {
    /// The IDs each scope gave each declared type.
    added: HashMap<(TypeId, Vec<String>), BTreeSet<String>>,
    /// What was asked for, in order. The index is the placeholder.
    wanted: Vec<Wanted>,
    asked: HashMap<(TypeId, Vec<String>), usize>,
}

struct Wanted {
    declared_as: TypeId,
    name: &'static str,
    path: Vec<String>,
    declare: fn(&Scope) -> String,
    origins: Vec<&'static Location<'static>>,
}

/// What a placeholder stands for, once the program has finished.
pub(crate) enum Settled {
    /// The ID of what a scope added.
    Added(String),
    /// Nothing on the way to the root adds the type. Declare it there.
    Declare {
        declare: fn(&Scope) -> String,
        origins: Vec<&'static Location<'static>>,
    },
}

fn declare_at_root<D: Declare + Default + 'static>(root: &Scope) -> String {
    root.add(D::default()).id().to_owned()
}

impl Targets {
    /// The ID a capability is handed until the program has finished. No
    /// declared ID can look like it.
    pub(crate) fn placeholder(index: usize) -> String {
        format!("?{index}")
    }

    /// Remember that the scope at `path` added `D` as `id`.
    pub(crate) fn added(&mut self, declared_as: TypeId, path: &[String], id: &str) {
        self.added
            .entry((declared_as, path.to_vec()))
            .or_default()
            .insert(id.to_owned());
    }

    /// A capability in the scope at `path` names `D`.
    pub(crate) fn want<D: Declare + Default + 'static>(
        &mut self,
        path: &[String],
        origin: Option<&'static Location<'static>>,
    ) -> String {
        let key = (TypeId::of::<D>(), path.to_vec());
        let index = *self.asked.entry(key).or_insert_with(|| {
            self.wanted.push(Wanted {
                declared_as: TypeId::of::<D>(),
                name: std::any::type_name::<D>(),
                path: path.to_vec(),
                declare: declare_at_root::<D>,
                origins: Vec::new(),
            });
            self.wanted.len() - 1
        });
        let wanted = &mut self.wanted[index];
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
    pub(crate) fn settle(&mut self, index: usize) -> Option<Result<Settled, String>> {
        let wanted = self.wanted.get_mut(index)?;
        let found = (0..=wanted.path.len()).rev().find_map(|depth| {
            self.added
                .get(&(wanted.declared_as, wanted.path[..depth].to_vec()))
                .map(|ids| (depth, ids))
        });
        Some(match found {
            Some((_, ids)) if ids.len() == 1 => Ok(Settled::Added(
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
            None => Ok(Settled::Declare {
                declare: wanted.declare,
                origins: std::mem::take(&mut wanted.origins),
            }),
        })
    }
}
