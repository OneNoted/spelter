//! Resolve all rename claims against the saved rows before any provider
//! plans. The same projection is committed under the stage lock at apply.

use std::collections::BTreeMap;

use spelter_core::{Document, Error, Result, Row, Transition, step};

pub(crate) type Rows = BTreeMap<String, Row>;

pub(crate) struct Migration {
    pub rows: Rows,
    pub sources: BTreeMap<String, String>,
}

pub(crate) fn resolve(
    doc: &Document,
    saved: &Rows,
    providers: &crate::Providers,
    runtime: &crate::Runtime,
) -> Result<Option<Migration>> {
    let mut claims = BTreeMap::new();
    let mut pending = BTreeMap::new();
    for resource in &doc.resources {
        for old in &resource.former {
            if let Some(other) = claims.insert(old, &resource.id) {
                return Err(Error::invalid(format!(
                    "both {other} and {} claim former ID {old}",
                    resource.id
                )));
            }
            pending.insert(&resource.id, resource);
        }
    }
    let mut upgraded = false;
    let mut rows = saved.clone();
    for row in rows.values_mut() {
        if row.kind() == spelter_core::ACTION {
            continue;
        }
        let config = row.current().provider();
        if let Some(kind) = providers.canonical(row.kind(), config)? {
            let provider = providers.select(kind, config).unwrap();
            let version = provider.version();
            if version < row.current().version() {
                return Err(Error::conflict(format!(
                    "{} needs provider version {} or later",
                    row.id(),
                    row.current().version()
                )));
            }
            if kind != row.kind() || version != row.current().version() {
                let mut props = row.current().inputs().props.clone();
                let mut links = row.links().to_owned();
                if version > row.current().version() {
                    provider.upgrade(spelter_core::Upgrade {
                        from: row.current().version(),
                        props: &mut props,
                        links: &mut links,
                    })?;
                    runtime.rebind_props(
                        row.current().instance(),
                        &row.current().inputs().props,
                        &mut props,
                    )?;
                }
                *row = step(
                    Some(row),
                    Transition::Upgrade {
                        kind: kind.into(),
                        version,
                        props,
                        links,
                    },
                )?
                .unwrap();
                upgraded = true;
            }
        }
        for index in 0..row.retired().len() {
            let old = &row.retired()[index];
            if let Some(provider) = providers.select(row.kind(), old.provider()) {
                let version = provider.version();
                if version < old.version() {
                    return Err(Error::conflict(format!(
                        "{} needs provider version {} or later for cleanup",
                        row.id(),
                        old.version()
                    )));
                }
                if version > old.version() {
                    let mut props = old.props().clone();
                    provider.upgrade(spelter_core::Upgrade {
                        from: old.version(),
                        props: &mut props,
                        links: &mut [],
                    })?;
                    runtime.rebind_props(old.instance(), old.props(), &mut props)?;
                    *row = step(
                        Some(row),
                        Transition::UpgradeRetired {
                            instance: old.instance().to_owned(),
                            version,
                            props,
                        },
                    )?
                    .unwrap();
                    upgraded = true;
                }
            }
        }
    }
    if pending.is_empty() && !upgraded {
        return Ok(None);
    }
    let mut sources = BTreeMap::new();
    let mut redirects = BTreeMap::new();
    // In a shift A -> B -> C, B must vacate its slot before A can move.
    while !pending.is_empty() {
        let next = pending
            .keys()
            .copied()
            .find(|id| {
                claims
                    .get(id)
                    .is_none_or(|dest| !pending.contains_key(dest))
            })
            .ok_or_else(|| {
                Error::invalid("rename cycle: move through a temporary ID in a separate deploy")
            })?;
        let resource = pending.remove(next).unwrap();
        if !rows.contains_key(next)
            && let Some(old) = resource.former.iter().find(|old| {
                rows.get(*old)
                    .is_some_and(|row| row.kind() == resource.kind)
            })
        {
            let prior = rows.remove(old).unwrap();
            let row = step(Some(&prior), Transition::Rename { id: next.clone() })?.unwrap();
            rows.insert(next.clone(), row);
            sources.insert(next.clone(), old.clone());
            redirects.insert(old.clone(), next.clone());
        }
        let Some(current) = rows.get(next) else {
            continue;
        };
        let instance = current.current().instance().to_owned();
        for old in &resource.former {
            // An interrupted move may have left identical copies. A reused
            // ID has a distinct instance and must follow its own lifecycle.
            if rows.get(old).is_some_and(|row| {
                row.kind() == resource.kind && row.current().instance() == instance
            }) {
                rows.remove(old);
                redirects.insert(old.clone(), next.clone());
            }
        }
    }
    if redirects.is_empty() && !upgraded {
        return Ok(None);
    }
    // Substitute edges simultaneously. Chasing A -> B -> C here would
    // attach A's dependents to the wrong generation.
    if !redirects.is_empty() {
        let ids = std::sync::Arc::new(redirects);
        for row in rows.values_mut() {
            *row = step(Some(row), Transition::Redirect { ids: ids.clone() })?.unwrap();
        }
    }
    Ok(Some(Migration { rows, sources }))
}
