//! Recheck ownership and remove superseded or undeclared generations.

use super::super::{Engine, Event, approval};
use super::{Doomed, Rows};
use crate::plan::Action;
use futures_util::future::join_all;
use spelter_core::{
    Delete, DeleteReason, Error, ErrorKind, Identity, Observe, Result, Retired, Row, Transition,
};
use std::collections::BTreeSet;
use std::time::Instant;

impl Engine<'_> {
    /// Delete the replaced generations that cannot exist beside their
    /// replacement, before the replacement is created.
    pub(super) async fn delete_first(&self, rows: &Rows<'_>, id: &str) -> Result<()> {
        loop {
            let Some(row) = rows.get(id) else {
                return Ok(());
            };
            let Some(old) = row.retired().iter().find(|old| old.delete_first()).cloned() else {
                return Ok(());
            };
            if !row.retain() {
                self.delete_retired(rows, &row, &old, DeleteReason::MakingWay)
                    .await?;
            }
            rows.record(
                id,
                Transition::Drop {
                    instance: old.instance().to_owned(),
                },
            )
            .await?;
        }
    }

    /// Ask again what goes with a generation just before deleting it. What
    /// the plan did not show goes only after another review: an object
    /// can appear in a namespace between the plan and the deletion.
    async fn recheck_contents(
        &self,
        rows: &Rows<'_>,
        row: &Row,
        old: &Retired,
        reason: DeleteReason,
    ) -> Result<()> {
        let provider = self.provider_of(row, old.provider())?;
        let place = match old.destination() {
            Some(place) => Some(place.to_owned()),
            None => rows.claims.borrow().destination(row.kind(), old.provider()),
        };
        let own = rows
            .claims
            .borrow()
            .address(row, old.instance())
            .unwrap_or_else(|| old.instance().to_owned());
        let known: Vec<String> = rows
            .claims
            .borrow()
            .known(place.as_deref())
            .into_iter()
            .filter(|key| *key != own)
            .collect();
        let target = Observe {
            identity: Identity {
                stack: rows.stack,
                stage: rows.stage,
                id: row.id(),
                instance: old.instance(),
                naming_id: old.naming_id(),
            },
            props: old.props(),
            attrs: old.attrs(),
        };
        let contained = self
            .patiently(row.id(), || {
                provider.contents(spelter_core::Contents {
                    target,
                    reason: Some(reason),
                    known: &known,
                })
            })
            .await?;
        let shown = rows
            .shown
            .get(&(row.id().to_owned(), old.instance().to_owned()));
        let unseen: Vec<&str> = contained
            .objects
            .iter()
            .map(|inside| inside.address.as_str())
            .filter(|address| shown.is_none_or(|shown| !shown.contains(*address)))
            .collect();
        if !unseen.is_empty() {
            return Err(Error::conflict(format!(
                "deleting {own} would now also delete {}, which the plan did not show. Plan again",
                unseen.join(", ")
            )));
        }
        Ok(())
    }

    /// Delete one generation of a resource from the cloud. It is found
    /// from its identity and props; attributes are only a hint.
    async fn delete_retired(
        &self,
        rows: &Rows<'_>,
        row: &Row,
        old: &Retired,
        reason: DeleteReason,
    ) -> Result<()> {
        let before_replacement = reason == DeleteReason::MakingWay;
        let provider = self.provider_of(row, old.provider())?;
        let request = Delete {
            reason,
            identity: Identity {
                stack: rows.stack,
                stage: rows.stage,
                id: row.id(),
                instance: old.instance(),
                naming_id: old.naming_id(),
            },
            props: old.props(),
            attrs: old.attrs(),
        };
        // A confirmed object can change hands after deployment. A failed
        // attempt may only have reserved the name. An absent target can
        // still have partial side effects for the provider to clean up.
        let observed = self
            .patiently(row.id(), || {
                provider.observe(Observe {
                    identity: request.identity,
                    props: request.props,
                    attrs: request.attrs,
                })
            })
            .await?;
        if observed.as_ref().is_some_and(|found| !found.is_ours()) {
            if old.attrs().is_some() || rows.guard.is_some() {
                return Err(Error::conflict(format!(
                    "{} no longer owns its target. Resolve it before deletion",
                    row.id()
                )));
            }
            return Ok(());
        }
        if observed.is_some() {
            self.recheck_contents(rows, row, old, reason).await?;
        }
        self.patiently(row.id(), || async {
            let effect = if let Some(guard) = rows.guard {
                let effect = approval::AuthorizedEffect::delete(
                    provider,
                    provider.destination().await?,
                    request.identity,
                    row.kind(),
                    old,
                    before_replacement,
                )?;
                guard.check(&effect)?;
                Some((guard, effect))
            } else {
                None
            };
            match provider.delete(request).await {
                Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
                _ => {
                    if let Some((guard, effect)) = effect {
                        guard.record(effect);
                    }
                    Ok(())
                }
            }
        })
        .await
    }

    /// Delete everything in `doomed`, dependents before what they depend
    /// on, independent ones at the same time.
    pub(super) async fn delete_all(
        &self,
        rows: &Rows<'_>,
        mut doomed: Vec<Doomed>,
        done: &mut Vec<(String, Action)>,
        failures: &mut Vec<Error>,
    ) {
        while !doomed.is_empty() {
            let names: BTreeSet<String> =
                doomed.iter().map(|item| item.row.id().to_owned()).collect();
            let needed: BTreeSet<String> = doomed
                .iter()
                .flat_map(|item| item.upstream.iter())
                .filter(|name| names.contains(*name))
                .cloned()
                .collect();
            let (mut wave, rest): (Vec<Doomed>, Vec<Doomed>) = doomed
                .into_iter()
                .partition(|item| !needed.contains(item.row.id()));
            doomed = rest;
            if wave.is_empty() {
                // State records a dependency cycle. Order no longer helps.
                wave = std::mem::take(&mut doomed);
            }
            let mut failed = false;
            for batch in wave.chunks(self.options.concurrency.max(1)) {
                let results = join_all(batch.iter().map(|item| self.delete_one(rows, item))).await;
                for (item, result) in batch.iter().zip(results) {
                    match result {
                        Ok(Some(action)) => done.push((item.row.id().to_owned(), action)),
                        Ok(None) => {}
                        Err(error) => {
                            let message = error.to_string();
                            self.reporter.event(Event::Failed {
                                id: item.row.id(),
                                kind: item.row.kind(),
                                error: &message,
                            });
                            failures.push(error.context(item.row.id()));
                            failed = true;
                        }
                    }
                }
            }
            if failed {
                if !doomed.is_empty() {
                    failures.push(Error::msg(format!(
                        "{} more resource(s) were not deleted because a delete failed",
                        doomed.len()
                    )));
                }
                return;
            }
        }
    }

    /// Delete one doomed resource, or the replaced generations of a live
    /// one. Returns the action to report, if any.
    async fn delete_one(&self, rows: &Rows<'_>, item: &Doomed) -> Result<Option<Action>> {
        let row = &item.row;
        let since = Instant::now();
        if item.orphan && !row.retain() {
            self.reporter.event(Event::Started {
                id: row.id(),
                kind: row.kind(),
                action: Action::Delete,
            });
            rows.record(row.id(), Transition::Delete).await?;
        }
        for old in row.retired() {
            // Retained objects stay in the cloud; only the record goes.
            if !row.retain() {
                self.delete_retired(rows, row, old, DeleteReason::Replaced)
                    .await?;
            }
            rows.record(
                row.id(),
                Transition::Drop {
                    instance: old.instance().to_owned(),
                },
            )
            .await?;
        }
        if !item.orphan {
            return Ok(None);
        }
        let action = if row.retain() {
            Action::Forget
        } else {
            let current = row.current().clone().retire(false);
            self.delete_retired(rows, row, &current, DeleteReason::Removed)
                .await?;
            Action::Delete
        };
        rows.record(row.id(), Transition::Forget).await?;
        self.reporter.event(Event::Finished {
            id: row.id(),
            kind: row.kind(),
            action,
            elapsed: since.elapsed(),
        });
        Ok(Some(action))
    }
}
