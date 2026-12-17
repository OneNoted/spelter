//! Read a single snapshot per referenced stage when planning. A separately
//! applied plan checks the referenced values again before starting work.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use spelter_core::{
    Document, Error, Expr, External, Hole, Result, Source, StateStore, Status, invalid_id,
};

pub(crate) type Imports = BTreeMap<External, Value>;

fn collect(expr: &Expr, refs: &mut BTreeSet<External>) {
    expr.visit_sources(|source, _, _| {
        if let Hole::External(reference) = source {
            refs.insert(reference.clone());
        }
    });
}

pub(crate) async fn read(document: &Document, state: &dyn StateStore) -> Result<Imports> {
    let mut refs = BTreeSet::new();
    for resource in &document.resources {
        collect(&resource.inputs.props, &mut refs);
        for grant in resource.inputs.given.values() {
            collect(&grant.allow, &mut refs);
            collect(&grant.wiring, &mut refs);
        }
    }
    for output in document.outputs.values() {
        collect(output, &mut refs);
    }
    let mut imports = Imports::default();
    let mut exports = BTreeMap::new();
    let mut rows = BTreeMap::new();
    for reference in refs {
        let stack = &reference.stack;
        let stage = &reference.stage;
        Document::empty(stack, stage).check()?;
        if stack == &document.stack && stage == &document.stage {
            return Err(Error::invalid(
                "use a local resource handle inside the same stack and stage",
            ));
        }
        let key = (stack.clone(), stage.clone());
        let value = match &reference.source {
            Source::Output(name) => {
                if let std::collections::btree_map::Entry::Vacant(slot) = exports.entry(key.clone())
                {
                    slot.insert(state.outputs(stack, stage).await?);
                }
                let output = exports[&key]
                    .as_ref()
                    .and_then(|values| values.get(name))
                    .ok_or_else(|| {
                        Error::invalid(format!("{stack}/{stage} has no output named {name:?}"))
                    })?;
                output.as_plain().ok_or_else(|| Error::invalid(
                    format!("{stack}/{stage} output {name:?} contains a secret that cannot be recovered from a fingerprint")
                ))?
            }
            Source::Resource { id, kind } => {
                if let Some(reason) = invalid_id(id) {
                    return Err(Error::invalid(reason));
                }
                if let std::collections::btree_map::Entry::Vacant(slot) = rows.entry(key.clone()) {
                    slot.insert(state.list(stack, stage).await?);
                }
                let row = rows[&key]
                    .iter()
                    .find(|row| row.id() == *id)
                    .ok_or_else(|| {
                        Error::invalid(format!("{stack}/{stage} has no resource {id:?}"))
                    })?;
                if row.kind() != *kind || row.status() != Status::Live {
                    return Err(Error::invalid(format!(
                        "{stack}/{stage}/{id} must be a live {kind}, found {} ({:?})",
                        row.kind(),
                        row.status()
                    )));
                }
                if row.current().encrypted_attrs().is_some() {
                    return Err(Error::invalid(format!(
                        "{stack}/{stage}/{id} contains generated secrets. Export individual public outputs instead"
                    )));
                }
                row.current()
                    .attrs()
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| {
                        Error::invalid(format!("{stack}/{stage}/{id} has no attributes"))
                    })?
            }
        };
        imports.insert(reference, value);
    }
    Ok(imports)
}
