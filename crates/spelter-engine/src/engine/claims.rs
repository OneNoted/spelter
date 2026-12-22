use super::{Engine, naming_id};
use crate::plan::Decided;
use spelter_core::{Document, Error, Identity, Provider, Result, Row};
use std::collections::BTreeMap;

type Address = (String, Option<String>, String);

#[derive(Default, PartialEq, Eq)]
pub(crate) struct Claims {
    owners: BTreeMap<Address, (String, spelter_core::ProviderConfig)>,
    destinations: BTreeMap<(String, spelter_core::ProviderConfig), Option<String>>,
    generations: BTreeMap<(String, String), String>,
    pub(super) planned: BTreeMap<String, String>,
}

impl Claims {
    async fn resolve(
        &mut self,
        kind: &str,
        config: &spelter_core::ProviderConfig,
        provider: &dyn Provider,
    ) -> Result<()> {
        if let std::collections::btree_map::Entry::Vacant(slot) =
            self.destinations.entry((kind.to_owned(), config.clone()))
        {
            slot.insert(provider.destination().await?);
        }
        Ok(())
    }

    pub(super) fn destination(
        &self,
        kind: &str,
        config: &spelter_core::ProviderConfig,
    ) -> Option<String> {
        self.destinations
            .get(&(kind.to_owned(), config.clone()))
            .cloned()
            .flatten()
    }

    pub(super) fn claim(
        &mut self,
        kind: &str,
        config: &spelter_core::ProviderConfig,
        key: String,
        id: &str,
    ) -> Result<()> {
        let destination = self.destination(kind, config);
        let (owner, previous) = self
            .owners
            .entry((kind.to_owned(), destination, key))
            .or_insert_with(|| (id.to_owned(), config.clone()));
        if owner != id || previous != config {
            return Err(Error::conflict(format!(
                "{owner} and {id} claim the same physical object of type {kind}"
            )));
        }
        Ok(())
    }

    fn claim_both(
        &mut self,
        kind: &str,
        config: &spelter_core::ProviderConfig,
        (key, claimed): (String, String),
        id: &str,
    ) -> Result<()> {
        if claimed != key {
            let shared = claimed.clone();
            (self.claim(kind, config, claimed, id))
                .map_err(|error| Error::conflict(format!("{error}: {shared}")))?;
        }
        self.claim(kind, config, key, id)
    }

    pub(super) fn address(&self, row: &Row, instance: &str) -> Option<String> {
        self.generations
            .get(&(row.id().to_owned(), instance.to_owned()))
            .cloned()
    }

    pub(super) fn removal(
        &self,
        row: &Row,
        (instance, provider, destination): (&str, &spelter_core::ProviderConfig, Option<&str>),
        disposition: crate::Disposition,
    ) -> crate::Removal {
        crate::Removal {
            instance: instance.to_owned(),
            disposition,
            target: self.address(row, instance),
            provider: provider.clone(),
            destination: destination
                .map(str::to_owned)
                .or_else(|| self.destination(row.kind(), provider)),
        }
    }

    pub(super) fn removals(
        &self,
        row: &Row,
        successor: Option<&str>,
        retain: bool,
        delete_first: bool,
    ) -> Vec<crate::Removal> {
        let current = row.current();
        let old = row.retired().iter().map(|g| {
            (
                (g.instance(), g.provider(), g.destination()),
                g.delete_first(),
            )
        });
        old.chain(std::iter::once((
            (
                current.instance(),
                current.provider(),
                current.destination(),
            ),
            delete_first,
        )))
        .filter(|((instance, ..), _)| Some(*instance) != successor)
        .map(|(generation, first)| {
            let disposition = if retain {
                crate::Disposition::Retain
            } else if first && successor.is_some() {
                crate::Disposition::BeforeReplacement
            } else {
                crate::Disposition::AfterDeployment
            };
            self.removal(row, generation, disposition)
        })
        .collect()
    }

    pub(crate) async fn collect(
        engine: &Engine<'_>,
        doc: &Document,
        rows: &BTreeMap<String, Row>,
        decisions: &[Decided],
    ) -> Result<Self> {
        let mut claims = Self::default();
        let kinds = engine.options.selection.as_ref().map(|s| s.kinds());
        for row in rows.values() {
            let other = kinds.as_ref().is_some_and(|k| !k.contains(row.kind()));
            let cur = row.current();
            let generations = std::iter::once((
                cur.provider(),
                cur.instance(),
                cur.naming_id(),
                &cur.inputs().props,
            ))
            .chain(
                row.retired()
                    .iter()
                    .map(|old| (old.provider(), old.instance(), old.naming_id(), old.props())),
            );
            for (config, instance, original, props) in generations {
                let Some(provider) = engine.providers.select(row.kind(), config) else {
                    if kinds.is_some() && !other && row.kind() != spelter_core::ACTION {
                        return Err(Error::conflict(format!(
                            "cannot rule out an ownership conflict with {}. Restore its provider configuration for {} before a partial deployment",
                            row.id(),
                            row.kind()
                        )));
                    }
                    continue;
                };
                if !other {
                    claims.resolve(row.kind(), config, provider).await?;
                }
                let identity = Identity {
                    stack: &doc.stack,
                    stage: &doc.stage,
                    id: row.id(),
                    instance,
                    naming_id: original,
                };
                let key = provider.physical_key(identity, props)?;
                if key != instance {
                    claims
                        .generations
                        .insert((row.id().to_owned(), instance.to_owned()), key.clone());
                }
                if !other {
                    let claimed = provider.claim(identity, props)?;
                    claims.claim_both(row.kind(), config, (key, claimed), row.id())?;
                }
            }
        }
        for (resource, decision) in doc.resources.iter().zip(decisions) {
            if resource.kind == spelter_core::ACTION {
                continue;
            }
            let provider = engine.provider(&resource.kind, &resource.provider)?;
            claims
                .resolve(&resource.kind, &resource.provider, provider)
                .await?;
            let Some(inputs) = &decision.expect else {
                continue;
            };
            let identity = Identity {
                stack: &doc.stack,
                stage: &doc.stage,
                id: &resource.id,
                instance: &decision.instance,
                naming_id: naming_id(rows.get(&resource.id), &decision.instance),
            };
            let key = provider.physical_key(identity, &inputs.props)?;
            if key != identity.instance {
                claims.planned.insert(resource.id.clone(), key.clone());
            }
            if !resource.lookup {
                let claimed = provider.claim(identity, &inputs.props)?;
                let (kind, config) = (&resource.kind, &resource.provider);
                claims.claim_both(kind, config, (key, claimed), &resource.id)?;
            }
        }
        Ok(claims)
    }
}
