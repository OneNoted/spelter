//! The providers of a deploy.
//!
//! This is the deploying half of providers: which types each one manages,
//! and the typed provider of a resource behind the interface the engine
//! calls. A program built to run as a function does not have it.

use std::any::{Any, TypeId};
use std::collections::{BTreeSet, HashMap};
use std::marker::PhantomData;
use std::sync::Arc;

use serde_json::Value as Json;
use spelter_core::{
    BoxFuture, Data, Error, Hidden, Identity, Inputs, Opaque, Result, Seal, Sealed, Tree, from_tree,
};

use crate::provider::{Apply, Changes, Delete, Found, Observe, Planning, Prior, Provider};
use crate::resource::{Attrs, Resource};

/// A provider says which resource types it manages.
///
/// The engine needs the list to delete a resource that is in state and no
/// longer declared: no declaration is left to name its type. Implement it
/// with [`manages!`](crate::manages). A type that is left out does not
/// compile.
pub trait Manages: Default + Clone + Send + Sync + 'static {
    /// The resource types, as a list the compiler can check.
    type Kinds;

    /// Add the provider of every resource type this manages.
    fn register(&self, registry: &mut Registry);
}

/// `Self` is a list of resource types that holds `T`.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{T}` is not in the list of resource types its provider manages",
    label = "missing from the provider's `spelter::manages!` list",
    note = "add `{T}` to the `spelter::manages!` list of its provider; without it, the last resource of this type could not be deleted"
)]
pub trait Listed<T, Position> {}

#[doc(hidden)]
pub struct Here;

#[doc(hidden)]
pub struct Further<Position>(PhantomData<Position>);

impl<T, Rest> Listed<T, Here> for (T, Rest) {}

impl<T, Head, Rest: Listed<T, Position>, Position> Listed<T, Further<Position>> for (Head, Rest) {}

/// Fails to compile unless `R` is in its provider's list.
#[doc(hidden)]
pub const fn listed<R, Position>()
where
    R: Resource,
    <R::Provider as Manages>::Kinds: Listed<R, Position>,
{
}

/// The providers of a deploy: the ones the program handed over, the ones
/// built for what it declared, and the engine's view of both.
#[derive(Default)]
pub struct Registry {
    /// Providers by their own type.
    instances: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
    /// Provider types whose resource types are all registered.
    complete: BTreeSet<TypeId>,
    explicit: BTreeSet<TypeId>,
    pub(crate) by_kind: spelter_engine::Providers,
}

impl Registry {
    /// Use this provider wherever its type is needed.
    pub(crate) fn provide<P: Manages>(&mut self, provider: P) {
        self.instances
            .insert(TypeId::of::<P>(), Box::new(provider.clone()));
        self.explicit.insert(TypeId::of::<P>());
        self.complete.insert(TypeId::of::<P>());
        provider.register(self);
    }

    /// Make sure the provider of `R` is known, building one if the program
    /// did not hand one over.
    #[doc(hidden)]
    pub fn ensure<R: Resource>(&mut self) {
        let id = TypeId::of::<R::Provider>();
        let provider = match self.instances.get(&id) {
            Some(provider) => provider.downcast_ref::<R::Provider>().cloned(),
            None => None,
        }
        .unwrap_or_default();
        self.instances
            .entry(id)
            .or_insert_with(|| Box::new(provider.clone()));
        if self.complete.insert(id) {
            provider.register(self);
        }
        if !self.by_kind.contains(R::TYPE) {
            self.add::<R>(provider);
        }
    }

    /// Add the provider of one resource type.
    pub fn add<R: Resource>(&mut self, provider: R::Provider) {
        if self.by_kind.contains(R::TYPE) {
            return;
        }
        self.by_kind.insert(
            R::TYPE,
            Some(R::ORIGIN),
            Arc::new(Typed::<R> {
                provider,
                resource: PhantomData,
            }),
        );
        if !self.explicit.contains(&TypeId::of::<R::Provider>()) {
            self.by_kind.mark_default(R::TYPE);
        }
    }
}

/// The typed provider of `R` behind the untyped interface the engine
/// calls.
struct Typed<R: Resource> {
    provider: R::Provider,
    resource: PhantomData<fn() -> R>,
}

fn props<R: Resource, L: spelter_core::Marked + Clone>(
    identity: &Identity<'_>,
    tree: &Tree<L>,
) -> Result<R::Props> {
    from_tree(tree.clone()).map_err(|error| {
        Error::invalid(format!(
            "the props of {} do not fit {}: {error}",
            identity.id,
            R::TYPE
        ))
    })
}

/// Attributes written by an earlier version of a provider may no longer
/// parse. They are a hint, so a provider does without.
fn attrs<R: Resource>(json: &Json) -> Option<R::Attrs> {
    if !R::Attrs::PRIVATE.is_empty() {
        return None;
    }
    serde_json::from_value(json.clone()).ok()
}

fn top(path: &str) -> &str {
    let end = path.find(['.', '[']).unwrap_or(path.len());
    &path[..end]
}

fn same(sealed: &Sealed, data: &Data) -> bool {
    match (sealed, data) {
        (Tree::Leaf(seal), Tree::Leaf(hidden)) => seal.matches(hidden.expose()),
        (Tree::Map(a), Tree::Map(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| same(value, other)))
        }
        (Tree::List(a), Tree::List(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Tree::Null, Tree::Null) => true,
        (Tree::Bool(a), Tree::Bool(b)) => a == b,
        (Tree::Number(a), Tree::Number(b)) => a == b,
        (Tree::String(a), Tree::String(b)) => a == b,
        _ => false,
    }
}

/// Which props of filled-in inputs differ from the recorded ones.
fn changes_between(prior: &Inputs<Seal>, inputs: &Inputs<Hidden>) -> Changes {
    let mut changes = Changes::default();
    let empty = std::collections::BTreeMap::new();
    let before = match &prior.props {
        Tree::Map(map) => map,
        _ => &empty,
    };
    let empty = std::collections::BTreeMap::new();
    let after = match &inputs.props {
        Tree::Map(map) => map,
        _ => &empty,
    };
    for name in before.keys().chain(after.keys()) {
        let unchanged = match (before.get(name), after.get(name)) {
            (Some(before), Some(after)) => same(before, after),
            _ => false,
        };
        if !unchanged {
            changes.changed.insert(name.clone());
        }
    }
    changes.given = prior.given.len() != inputs.given.len()
        || prior.given.iter().any(|(field, before)| {
            !inputs.given.get(field).is_some_and(|after| {
                before.capability == after.capability
                    && before.on == after.on
                    && same(&before.allow, &after.allow)
                    && same(&before.wiring, &after.wiring)
            })
        });
    changes
}

impl<R: Resource> spelter_core::Provider for Typed<R> {
    fn list(&self) -> BoxFuture<'_, Result<Vec<Json>>> {
        Box::pin(async move {
            if self.generates_secrets() {
                return Err(Error::invalid(
                    "private provider attributes cannot be listed",
                ));
            }
            self.provider
                .list()
                .await?
                .into_iter()
                .map(|attrs| Ok(serde_json::to_value(attrs)?))
                .collect()
        })
    }

    fn generates_secrets(&self) -> bool {
        !R::Attrs::PRIVATE.is_empty()
    }
    fn aliases(&self) -> &'static [&'static str] {
        self.provider.aliases()
    }
    fn version(&self) -> u32 {
        self.provider.version()
    }

    fn stable_identity(&self, identity: Identity<'_>) -> Option<Json> {
        self.provider.stable_identity(identity)?.attrs.as_plain()
    }

    fn physical_key(&self, identity: Identity<'_>, inputs: &Sealed) -> Result<String> {
        let props = props::<R, _>(&identity, inputs)?;
        self.provider.physical_key(identity, &props)
    }

    fn observe<'a>(
        &'a self,
        request: spelter_core::Observe<'a>,
    ) -> BoxFuture<'a, Result<Option<spelter_core::Observed>>> {
        Box::pin(async move {
            let props = props::<R, _>(&request.identity, request.props)?;
            let known = request.attrs.and_then(attrs::<R>);
            let found = self
                .provider
                .observe(Observe {
                    identity: request.identity,
                    props: &props,
                    attrs: known.as_ref(),
                })
                .await?;
            Ok(match found {
                None => None,
                Some(Found::Owned(attrs)) => Some(spelter_core::Observed {
                    attrs: serde_json::to_value(attrs)?,
                    owned: true,
                }),
                Some(Found::Unowned(attrs)) => Some(spelter_core::Observed {
                    attrs: serde_json::to_value(attrs)?,
                    owned: false,
                }),
            })
        })
    }

    fn plan<'a>(
        &'a self,
        request: spelter_core::PlanRequest<'a>,
    ) -> BoxFuture<'a, Result<spelter_core::Planned>> {
        Box::pin(async move {
            // Records written by an earlier version of the provider may no
            // longer parse. Then there is nothing to compare with.
            let prior = request.prior.and_then(|prior| {
                Some((
                    props::<R, _>(&request.identity, &prior.inputs.props).ok()?,
                    attrs::<R>(prior.attrs)?,
                ))
            });
            let complete = request.inputs.props.try_map(&mut |leaf| match leaf {
                Opaque::Secret(hidden) => Ok(Tree::Leaf(hidden.clone())),
                Opaque::Unknown => Err(()),
            });
            let news = match complete {
                Ok(data) => Some(props::<R, Hidden>(&request.identity, &data)?),
                Err(()) => None,
            };
            let mut changes = if request.prior.is_some() {
                Changes::default()
            } else {
                Changes::everything()
            };
            for difference in request.differences {
                if let Some(name) = difference.path.strip_prefix("props.") {
                    let name = top(name).to_string();
                    if difference.known {
                        changes.changed.insert(name);
                    } else {
                        changes.unknown.insert(name);
                    }
                } else if difference.path.starts_with("given.") {
                    changes.given |= difference.known;
                }
            }
            let forecast = self
                .provider
                .plan(Planning {
                    protected: request.protected,
                    identity: request.identity,
                    prior: prior.as_ref().map(|(props, attrs)| Prior { props, attrs }),
                    props: news.as_ref(),
                    changes: &changes,
                })
                .await?;
            Ok(spelter_core::Planned {
                effect: forecast.effect,
                attrs: {
                    let mut attrs = forecast.attrs;
                    if let Tree::Map(fields) = &mut attrs {
                        for key in R::Attrs::FIELDS {
                            fields
                                .entry((*key).to_string())
                                .or_insert(Tree::Leaf(Opaque::Unknown));
                        }
                        for key in R::Attrs::PRIVATE {
                            fields.insert((*key).to_string(), Tree::Leaf(Opaque::Unknown));
                        }
                    }
                    attrs
                },
            })
        })
    }

    fn apply<'a>(&'a self, request: spelter_core::Apply<'a>) -> BoxFuture<'a, Result<Data>> {
        Box::pin(async move {
            let news = props::<R, Hidden>(&request.identity, &request.inputs.props)?;
            let secrets = R::secrets(request.inputs.props.clone()).map_err(|error| {
                error.context(format!("reading the secrets of {}", request.identity.id))
            })?;
            let previous: Option<R::Attrs> = request
                .previous
                .cloned()
                .map(Data::into_typed)
                .transpose()?;
            let prior = request.prior.and_then(|prior| {
                Some((
                    props::<R, _>(&request.identity, &prior.inputs.props).ok()?,
                    previous.clone().or_else(|| attrs::<R>(prior.attrs))?,
                ))
            });
            let known = previous.or_else(|| request.attrs.and_then(attrs::<R>));
            let changes = match request.prior {
                Some(prior) => changes_between(prior.inputs, request.inputs),
                None => Changes::everything(),
            };
            let reported = self
                .provider
                .apply(Apply {
                    protected: request.protected,
                    identity: request.identity,
                    props: &news,
                    secrets: &secrets,
                    given: &request.inputs.given,
                    prior: prior.as_ref().map(|(props, attrs)| Prior { props, attrs }),
                    attrs: known.as_ref(),
                    changes: &changes,
                })
                .await?;
            reported.into_data()
        })
    }

    fn delete<'a>(&'a self, request: spelter_core::Delete<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let props = props::<R, _>(&request.identity, request.props)?;
            let known = request.attrs.and_then(attrs::<R>);
            self.provider
                .delete(Delete {
                    identity: request.identity,
                    props: &props,
                    attrs: known.as_ref(),
                })
                .await
        })
    }
}

/// Resource constructors linked into the deployer. This lets state-only
/// operations recover a default provider after its last declaration goes away.
#[doc(hidden)]
pub struct Registration {
    pub kind: &'static str,
    pub origin: &'static str,
    pub ensure: fn(&mut Registry),
}

inventory::collect!(Registration);

impl Registry {
    pub(crate) fn ensure_kind(&mut self, kind: &str, local: bool) -> Result<()> {
        if local || self.by_kind.contains(kind) {
            return Ok(());
        }
        let mut matches = inventory::iter::<Registration>
            .into_iter()
            .filter(|r| r.kind == kind);
        let selected = matches
            .next()
            .ok_or_else(|| Error::invalid(format!("no linked provider for {kind}")))?;
        if matches.next().is_some() {
            return Err(Error::invalid(format!(
                "multiple linked providers for {kind}. Select one with Stack::provide"
            )));
        }
        (selected.ensure)(self);
        Ok(())
    }

    pub(crate) fn for_state(&mut self, rows: &[spelter_core::Row]) -> Result<()> {
        for row in rows {
            if !row.default_provider
                || self.by_kind.contains(&row.kind)
                || row.kind == spelter_core::ACTION
                || (row.current.local && row.retired.iter().all(|r| r.local))
            {
                continue;
            }
            let mut candidates = inventory::iter::<Registration>.into_iter().filter(|r| {
                r.kind == row.kind && row.origin.as_deref().is_none_or(|o| o == r.origin)
            });
            if let Some(registration) = candidates.next() {
                if candidates.next().is_some() {
                    return Err(Error::invalid(format!(
                        "multiple linked providers for {}. Select one with Stack::provide",
                        row.kind
                    )));
                }
                (registration.ensure)(self);
            }
        }
        Ok(())
    }
}
