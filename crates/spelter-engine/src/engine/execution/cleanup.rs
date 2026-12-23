use super::super::{Engine, Event, Standing, approval};
use super::{Doomed, Gone, Rows};
use crate::plan::Action;
use futures_util::future::join_all;
use spelter_core::{
    Delete, DeleteReason, Error, ErrorKind, Identity, InputLink, Observe, Result, Retired, Row,
    Transition, Verdict,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

impl Engine<'_> {
    pub(super) async fn delete_first(&self, rows: &Rows<'_>, id: &str) -> Result<()> {
        loop {
            let Some(row) = rows.get(id) else {
                return Ok(());
            };
            let Some(old) = row.retired().iter().find(|old| old.delete_first()).cloned() else {
                return Ok(());
            };
            if !row.retain() {
                self.delete_retired(rows, &row, &old, DeleteReason::MakingWay, &[])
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

    async fn recheck_contents(
        &self,
        rows: &Rows<'_>,
        row: &Row,
        request: Delete<'_>,
    ) -> Result<()> {
        let old = request.identity.instance;
        let config = std::iter::once(row.current())
            .map(|current| {
                (
                    current.instance(),
                    current.provider(),
                    current.destination(),
                )
            })
            .chain(row.retired().iter().map(|retired| {
                (
                    retired.instance(),
                    retired.provider(),
                    retired.destination(),
                )
            }))
            .find(|(instance, ..)| *instance == old);
        let Some((_, config, destination)) = config else {
            return Ok(());
        };
        let provider = self.provider_of(row, config)?;
        let own = rows
            .claims
            .borrow()
            .address(row, old)
            .unwrap_or_else(|| old.to_owned());
        let place = destination
            .map(str::to_owned)
            .or_else(|| rows.claims.borrow().destination(row.kind(), config));
        let contents = self
            .patiently(row.id(), || provider.contents(request))
            .await?;
        rows.ask_again(
            provider,
            (row.id(), old),
            (&format!("deleting {own}"), &own),
            &contents,
            place.as_deref(),
            true,
        )
        .await
    }

    async fn delete_retired(
        &self,
        rows: &Rows<'_>,
        row: &Row,
        old: &Retired,
        reason: DeleteReason,
        circle: &[Identity<'_>],
    ) -> Result<()> {
        if rows.forgets(row, old.instance()) {
            return Ok(());
        }
        let before_replacement = reason == DeleteReason::MakingWay;
        let provider = self.provider_of(row, old.provider())?;
        let identity = Identity {
            stack: rows.stack,
            stage: rows.stage,
            id: row.id(),
            instance: old.instance(),
            naming_id: old.naming_id(),
        };
        let target = Observe {
            identity,
            props: old.props(),
            attrs: old.attrs(),
        };
        let observed = self
            .patiently(row.id(), || provider.observe(target))
            .await?;
        let generations = super::super::generations(rows.rows.borrow().values(), None);
        let standing = self.providers.standing(observed, target, &generations)?;
        let found = match &standing {
            Standing::Recorded(found)
            | Standing::Gone {
                occupant: Some(found),
            } => Some(found),
            Standing::Gone { occupant: None } => None,
        };
        let request = Delete {
            reason,
            identity,
            props: old.props(),
            attrs: old.attrs(),
            expected: found.map(|found| &found.evidence),
            circle,
        };
        match &standing {
            Standing::Recorded(found) if matches!(found.verdict, Verdict::Ours | Verdict::Made) => {
                self.recheck_contents(rows, row, request).await?;
            }
            Standing::Gone { occupant: None } => {}
            Standing::Gone { occupant: Some(_) } => {
                return Err(Error::conflict(format!(
                    "{}: its recorded object was replaced after the plan was made, so nothing is deleted. Plan again to forget it",
                    row.id()
                )));
            }
            Standing::Recorded(found) => {
                return Err(self.lost(row, reason == DeleteReason::Removed, Some(&found.verdict)));
            }
        }
        let removal = rows.claims.borrow().removal(
            row,
            (old.instance(), old.provider(), old.destination()),
            if before_replacement {
                crate::Disposition::BeforeReplacement
            } else {
                crate::Disposition::AfterDeployment
            },
        );
        let effect = approval::AuthorizedEffect::deleted(
            (rows.stack, rows.stage),
            (row.id(), row.kind()),
            &removal,
            &approval::Removed::of(provider, old)?,
        )?;
        rows.ledger.check(&effect)?;
        self.patiently(row.id(), || async {
            match provider.delete(request).await {
                Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            }
        })
        .await?;
        rows.ledger.record(effect);
        Ok(())
    }

    pub(super) async fn delete_all(
        &self,
        rows: &Rows<'_>,
        mut doomed: Vec<Doomed>,
        done: &mut Vec<(String, Action)>,
        failures: &mut Vec<Error>,
    ) {
        order_circles(&mut doomed, rows);
        let mut said = BTreeMap::<String, String>::new();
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
                            failed = true;
                            let (id, message) = (item.row.id(), error.to_string());
                            let first = said.get(&message);
                            let same = first.map(|first| format!("for the same reason as {first}"));
                            self.reporter.event(Event::Failed {
                                id,
                                kind: item.row.kind(),
                                error: same.as_ref().unwrap_or(&message),
                            });
                            failures.push(match same {
                                Some(same) => Error::msg(same).context(id),
                                None => {
                                    said.insert(message, id.to_owned());
                                    error.context(id)
                                }
                            });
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

    pub(super) fn early(
        &self,
        links: &[InputLink],
        upstream: &BTreeSet<String>,
        rows: &BTreeMap<String, Row>,
    ) -> BTreeSet<String> {
        let early = upstream.iter().filter(|id| {
            let Some(peer) = rows.get(*id) else {
                return false;
            };
            let config = peer.current().provider();
            let stable = crate::graph::foreknown(self.providers, peer.kind(), config);
            let mut links = (links.iter()).filter(|link| link.source.resource == **id);
            let foretold = |link: &InputLink| crate::graph::foretold(&stable, &link.source.path);
            links.next().is_some_and(foretold) && links.all(foretold)
        });
        early.cloned().collect()
    }

    async fn delete_one(&self, rows: &Rows<'_>, item: &Doomed) -> Result<Option<Action>> {
        let row = &item.row;
        let circle: Vec<Identity<'_>> = (item.circle.iter())
            .map(|gone| Identity {
                stack: rows.stack,
                stage: rows.stage,
                id: &gone.id,
                instance: &gone.instance,
                naming_id: gone.naming_id.as_deref(),
            })
            .collect();
        let since = Instant::now();
        let forgets = row.retain() || rows.forgets(row, row.current().instance());
        let removal = if forgets {
            Action::Forget
        } else {
            Action::Delete
        };
        if item.orphan && !row.retain() {
            self.reporter.event(Event::Started {
                id: row.id(),
                kind: row.kind(),
                action: removal,
            });
            rows.record(row.id(), Transition::Delete).await?;
        }
        for old in row.retired() {
            if !row.retain() {
                self.delete_retired(rows, row, old, DeleteReason::Replaced, &circle)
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
        if !forgets {
            let current = row.current().clone().retire(false);
            self.delete_retired(rows, row, &current, DeleteReason::Removed, &circle)
                .await?;
        }
        rows.record(row.id(), Transition::Forget).await?;
        self.reporter.event(Event::Finished {
            id: row.id(),
            kind: row.kind(),
            action: removal,
            elapsed: since.elapsed(),
            tells: None,
        });
        Ok(Some(removal))
    }
}

/// The generations of a row that this run deletes.
fn going(item: &Doomed, rows: &Rows<'_>) -> Vec<Gone> {
    let row = &item.row;
    let gone = |instance: &str, naming_id: Option<&str>| Gone {
        id: row.id().to_owned(),
        instance: instance.to_owned(),
        naming_id: naming_id.map(str::to_owned),
    };
    let current = item.orphan.then(|| row.current());
    let current = current.map(|now| (now.instance(), now.naming_id()));
    let retired = (row.retired().iter()).map(|old| (old.instance(), old.naming_id()));
    let all = current.into_iter().chain(retired);
    all.filter(|(instance, _)| !row.retain() && !rows.forgets(row, instance))
        .map(|(instance, naming_id)| gone(instance, naming_id))
        .collect()
}

/// Break each circle at the names known beforehand. Nothing of it goes before all
/// that needs one of its members.
fn order_circles(doomed: &mut [Doomed], rows: &Rows<'_>) {
    let ids: Vec<String> = doomed.iter().map(|item| item.row.id().to_owned()).collect();
    let mut edges = vec![vec![]; ids.len()];
    let mut reverse = vec![vec![]; ids.len()];
    for (i, item) in doomed.iter().enumerate() {
        for j in (0..ids.len()).filter(|&j| item.upstream.contains(&ids[j])) {
            edges[i].push(j);
            reverse[j].push(i);
        }
    }
    let (groups, component) = crate::graph::components(&edges, &reverse);
    for (i, item) in doomed.iter_mut().enumerate() {
        for &j in edges[i].iter().filter(|&&j| component[i] != component[j]) {
            let group = &groups[component[j]];
            item.upstream.extend(group.iter().map(|&k| ids[k].clone()));
        }
    }
    let going: Vec<Vec<Gone>> = doomed.iter().map(|item| going(item, rows)).collect();
    for (i, item) in doomed.iter_mut().enumerate() {
        let group = &groups[component[i]];
        if group.len() > 1 {
            item.circle = group.iter().flat_map(|&j| going[j].clone()).collect();
        }
        for j in (0..ids.len()).filter(|&j| component[i] == component[j]) {
            if item.early.contains(&ids[j]) {
                item.upstream.remove(&ids[j]);
            }
        }
    }
}

impl Rows<'_> {
    fn forgets(&self, row: &Row, instance: &str) -> bool {
        self.forgotten
            .contains(&(row.id().to_owned(), instance.to_owned()))
    }
}
