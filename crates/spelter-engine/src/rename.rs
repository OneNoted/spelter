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
        let generations = std::iter::once((row.current().provider(), row.current().version()))
            .chain(
                row.retired()
                    .iter()
                    .map(|old| (old.provider(), old.version())),
            );
        for (config, saved) in generations {
            if let Some(provider) = providers.select(row.kind(), config)
                && provider.version() < saved
            {
                return Err(Error::conflict(format!(
                    "{} was saved by version {saved} of the {} provider, newer than this program's version {}. Deploy it with that provider version or later",
                    row.id(),
                    row.kind(),
                    provider.version()
                )));
            }
        }
        if let Some(provider) = providers.select(row.kind(), row.current().provider())
            && provider.version() > row.current().version()
        {
            let version = provider.version();
            *row = step(Some(row), Transition::Upgrade { version })?.unwrap();
            upgraded = true;
        }
    }
    if pending.is_empty() && !upgraded {
        return Ok(None);
    }
    let mut sources = BTreeMap::new();
    let mut redirects = BTreeMap::new();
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
            let mut prior = rows.remove(old).unwrap();
            runtime.move_row(&mut prior, next)?;
            let row = step(Some(&prior), Transition::Rename { id: next.clone() })?.unwrap();
            rows.insert(next.clone(), row);
            sources.insert(next.clone(), old.clone());
            redirects.insert(old.clone(), next.clone());
        }
    }
    if redirects.is_empty() && !upgraded {
        return Ok(None);
    }
    if !redirects.is_empty() {
        let ids = std::sync::Arc::new(redirects);
        for row in rows.values_mut() {
            *row = step(Some(row), Transition::Redirect { ids: ids.clone() })?.unwrap();
        }
    }
    Ok(Some(Migration { rows, sources }))
}
