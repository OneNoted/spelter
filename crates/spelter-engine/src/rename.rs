//! Resolve all rename claims against the saved rows before any provider
//! plans. The same projection is committed under the stage lock at apply.

use std::collections::{BTreeMap, BTreeSet};

use spelter_core::{Document, Error, Result, Row, Status, Step};

pub(crate) type Rows = BTreeMap<String, Row>;

pub(crate) struct Migration {
    pub rows: Rows,
    pub sources: BTreeMap<String, String>,
}

pub(crate) fn resolve(
    doc: &Document,
    saved: &Rows,
    providers: &crate::Providers,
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
        if row.kind == spelter_core::ACTION {
            continue;
        }
        let config = &row.current.provider;
        if let Some(kind) = providers.canonical(&row.kind, config)? {
            let provider = providers.select(kind, config).unwrap();
            let version = provider.version();
            if version < row.current.version {
                return Err(Error::conflict(format!(
                    "{} needs provider version {} or later",
                    row.id, row.current.version
                )));
            }
            if version > row.current.version {
                provider.upgrade(spelter_core::Upgrade {
                    from: row.current.version,
                    props: &mut row.current.inputs.props,
                    links: &mut row.links,
                })?;
            }
            if kind != row.kind || version != row.current.version {
                upgraded = true;
                row.kind = kind.into();
                row.current.version = version;
                if row.status == Status::Live {
                    row.status = Status::Pending(Step::Update);
                }
            }
        }
        for old in &mut row.retired {
            if let Some(provider) = providers.select(&row.kind, &old.provider) {
                let version = provider.version();
                if version < old.version {
                    return Err(Error::conflict(format!(
                        "{} needs provider version {} or later for cleanup",
                        row.id, old.version
                    )));
                }
                if version > old.version {
                    provider.upgrade(spelter_core::Upgrade {
                        from: old.version,
                        props: &mut old.props,
                        links: &mut [],
                    })?;
                    old.version = version;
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
            && let Some(old) = resource
                .former
                .iter()
                .find(|old| rows.get(*old).is_some_and(|row| row.kind == resource.kind))
        {
            let mut row = rows.remove(old).unwrap();
            row.id = next.clone();
            row.current.naming_id.get_or_insert_with(|| old.clone());
            for retired in &mut row.retired {
                retired.naming_id.get_or_insert_with(|| old.clone());
            }
            // Reconcile exactly once under the new logical ID, including
            // providers whose only change is the ownership tag.
            if row.status == Status::Live {
                row.status = Status::Pending(Step::Update);
            }
            rows.insert(next.clone(), row);
            sources.insert(next.clone(), old.clone());
            redirects.insert(old.clone(), next.clone());
        }
        let Some(current) = rows.get(next) else {
            continue;
        };
        let instance = current.current.instance.clone();
        for old in &resource.former {
            // An interrupted move may have left identical copies. A reused
            // ID has a distinct instance and must follow its own lifecycle.
            if rows
                .get(old)
                .is_some_and(|row| row.kind == resource.kind && row.current.instance == instance)
            {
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
    for row in rows.values_mut() {
        for link in &mut row.links {
            if let Some(id) = redirects.get(&link.source.resource) {
                link.source.resource = id.clone();
            }
        }
        let edges = std::iter::once(&mut row.current.upstream)
            .chain(row.retired.iter_mut().map(|old| &mut old.upstream));
        for upstream in edges {
            *upstream = upstream
                .iter()
                .map(|id| redirects.get(id).unwrap_or(id).clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
        }
    }
    Ok(Some(Migration { rows, sources }))
}
