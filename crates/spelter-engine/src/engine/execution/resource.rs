//! Resolve late inputs and reconcile one declared resource.

use super::super::{
    Amendment, Approver, Engine, Event, action_result, can_settle, naming_id, plain_attrs, wording,
};
use super::Rows;
use crate::graph::Reservation;
use crate::plan::{Action, Change, Decided};
use crate::resolve::{Attrs, Resolver, complete_inputs};
use crate::seal::{seal_inputs, settled_inputs};
use spelter_core::{
    Apply, Attempt, Data, Document, Error, Identity, Prior, Provider, Resource, Result, Status,
    Transition,
};
use std::time::Instant;

impl Engine<'_> {
    fn started(&self, resource: &Resource, action: Action) -> Instant {
        self.reporter.event(Event::Started {
            id: &resource.id,
            kind: &resource.kind,
            action,
        });
        Instant::now()
    }

    fn finished(&self, resource: &Resource, action: Action, since: Instant) {
        self.reporter.event(Event::Finished {
            id: &resource.id,
            kind: &resource.kind,
            action,
            elapsed: since.elapsed(),
        });
    }

    /// Bring one declared resource to its desired state and record it.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn apply_resource(
        &self,
        document: &Document,
        resource: &Resource,
        rows: &Rows<'_>,
        resolver: &Resolver<'_>,
        attrs: &Attrs,
        planned: &Change,
        decided: &Decided,
        approver: &dyn Approver,
        reservation: Option<&Reservation>,
    ) -> Result<(Action, Data)> {
        let partial = if let Some(before) = rows.repair {
            let sealed = crate::drift::rewire(&before[&resource.id], before, &rows.rows.borrow())?;
            crate::drift::recover(&sealed, &resource.id, self.options.advise)?
        } else {
            resolver.inputs(&resource.inputs, attrs).await?
        };
        let inputs = complete_inputs(&partial).ok_or_else(|| {
            Error::msg(format!(
                "the inputs of {} depend on a value that is still unknown after everything it depends on was deployed",
                resource.id
            ))
        })?;
        let row = rows.get(&resource.id);
        let bound = match (&decided.expect, &row) {
            (None, Some(row)) => row.current().instance(),
            _ => &decided.instance,
        };
        let veiled = seal_inputs(&partial, self.runtime, &resource.id, bound)?;
        let sealed = settled_inputs(&veiled).ok_or_else(|| {
            Error::msg("spelter bug: resolved inputs still hold an unknown value")
        })?;
        let upstream: Vec<String> = rows.repair.map_or_else(
            || resource.upstream().into_iter().collect(),
            |before| before[&resource.id].current().upstream().to_owned(),
        );
        let identity = |instance| Identity {
            stack: &document.stack,
            stage: &document.stage,
            id: &resource.id,
            instance,
            naming_id: naming_id(row.as_ref(), instance),
        };
        if rows.guard.is_some() && decided.expect.as_ref() != Some(&sealed) {
            return Err(Error::conflict(
                "actual inputs differ from the approved inputs",
            ));
        }
        if rows.repair.is_none()
            && reservation.is_some()
            && decided.expect.as_ref() != Some(&sealed)
        {
            return Err(Error::conflict(
                "the inputs of a binding cycle changed after planning. Plan again",
            ));
        }
        if resource.kind == spelter_core::ACTION {
            let cached = row
                .as_ref()
                .filter(|row| row.status() == Status::Live && row.current().inputs() == &sealed);
            if let Some(row) = cached
                && (planned.action == Action::Noop || planned.conditional)
                && self
                    .program
                    .action_valid(&resource.id, action_result(row)?)?
            {
                if row.current().upstream() != upstream {
                    rows.record(
                        &resource.id,
                        Transition::Record {
                            recorded: rows.recorded(resource),
                            inputs: sealed,
                            upstream,
                            on_removal: spelter_core::OnRemoval::Retain,
                            protect: false,
                        },
                    )
                    .await?;
                }
                return Ok((Action::Noop, Data::from(action_result(row)?.clone())));
            }
            if planned.action == Action::Noop {
                let now = Change {
                    action: Action::Run,
                    ..planned.clone()
                };
                if !approver.amendment(Amendment { planned, now: &now }).await {
                    return Err(Error::conflict(
                        "the action's input changed since planning. Plan again",
                    ));
                }
            }
            let since = self.started(resource, Action::Run);
            let generation = Attempt {
                secret_inputs: resource.secret_inputs(),
                instance: decided.instance.clone(),
                naming_id: None,
                provider: resource.provider.clone(),
                destination: None,
                version: self
                    .providers
                    .select(&resource.kind, &resource.provider)
                    .map_or(0, Provider::version),
                inputs: sealed.clone(),
                attrs: None,
                upstream: upstream.clone(),
            };
            let intent = self.intent(Action::Run, resource, row.as_ref(), generation, false);
            rows.record(&resource.id, intent).await?;
            let input = inputs
                .props
                .get("input")
                .ok_or_else(|| Error::invalid("missing action input"))?
                .clone();
            let result = plain_attrs(
                &resource.kind,
                self.program.action(&resource.id, input).await?,
            )?;
            rows.record(
                &resource.id,
                Transition::Confirm {
                    recorded: rows.recorded(resource),
                    access: None,
                    inputs: sealed,
                    encrypted_attrs: None,
                    attrs: serde_json::json!({"result":result}),
                    upstream,
                    on_removal: spelter_core::OnRemoval::Retain,
                    protect: false,
                },
            )
            .await?;
            self.finished(resource, Action::Run, since);
            return Ok((Action::Run, Data::from(result)));
        }
        let provider = self.checked_provider(resource)?;
        if resource.lookup {
            let attrs = self
                .lookup(provider, identity(&decided.instance), &sealed.props)
                .await?;
            return Ok((Action::Read, Data::from(attrs)));
        }
        let confirm = |attrs: &Data,
                       encrypted_attrs,
                       instance,
                       sealed: &spelter_core::Inputs<spelter_core::Seal>|
         -> Result<Transition> {
            let recorded = rows.recorded(resource);
            let target = provider.physical_key(identity(instance), &sealed.props)?;
            let access = crate::inspection::inspect(
                provider,
                sealed,
                &target,
                recorded.destination.as_deref(),
            )
            .access;
            Ok(Transition::Confirm {
                recorded,
                access,
                encrypted_attrs,
                inputs: sealed.clone(),
                attrs: match attrs.redacted() {
                    serde_json::Value::Null => serde_json::json!({}),
                    attrs => attrs,
                },
                upstream: upstream.clone(),
                on_removal: resource.on_removal,
                protect: resource.protect,
            })
        };

        // An unknown input can resolve to a replacement. Decide that before
        // checking the target, including when the plan expected an update.
        let (action, delete_first, instance) = if let Some(before) = rows.repair {
            let old = &before[&resource.id];
            let current = identity(old.current().instance());
            let key = provider.physical_key(current, &sealed.props)?;
            if key != provider.physical_key(current, &old.current().inputs().props)? {
                return Err(Error::conflict("repair needs a replacement. Run deploy"));
            }
            if old.current().access().is_some() {
                let access = crate::inspection::inspect(
                    provider,
                    &sealed,
                    &key,
                    old.current().destination(),
                )
                .access;
                if !crate::inspection::same_statement(access.as_ref(), old.current().access()) {
                    return Err(Error::conflict(
                        "repair needs different permissions. Review a new plan",
                    ));
                }
            }
            let action = if &sealed != old.current().inputs() {
                let drift = if planned.action == Action::Create {
                    crate::Drift::Missing
                } else {
                    crate::Drift::Changed
                };
                self.repair_action(current, old, resource, &veiled, drift)
                    .await?
            } else {
                planned.action
            };
            (action, false, decided.instance.clone())
        } else if let Some(row) = &row
            && can_settle(row, resource)
            && decided.expect.as_ref() != Some(&sealed)
        {
            let current = identity(row.current().instance());
            let settled = self
                .settle(
                    current,
                    provider,
                    row,
                    &veiled,
                    resource,
                    (planned.action == Action::Create).then_some(crate::Drift::Missing),
                )
                .await?;
            if settled.action == Action::Replace && (row.protect() || resource.protect) {
                return Err(self.protected("replace"));
            }
            if settled.action == Action::Replace
                && planned.action != Action::Replace
                && self.options.selection.is_some()
            {
                return Err(Error::conflict(
                    "a late replacement needs a new plan to check unselected consumers",
                ));
            }
            let instance = match (settled.action, planned.action) {
                (Action::Replace, Action::Replace) => decided.instance.clone(),
                (Action::Replace, _) => self.runtime.random_hex(16)?,
                _ => row.current().instance().to_owned(),
            };
            let earlier_delete = settled.delete_first && !decided.delete_first;
            if settled.action.weight() > planned.action.weight() || earlier_delete {
                // Rebuild the disclosure from resolved inputs. In particular,
                // two replacements can differ in which object disappears first.
                let candidate = Identity {
                    instance: &instance,
                    naming_id: naming_id(Some(row), &instance),
                    ..current
                };
                let key = provider.physical_key(candidate, &sealed.props)?;
                let description = crate::inspection::inspect(
                    provider,
                    &sealed,
                    &key,
                    planned.destination.as_deref(),
                );
                let access = crate::AccessChange::compare(
                    Some(crate::inspection::previous_access(
                        row.current(),
                        Some(resource),
                    )),
                    Some(crate::AccessReport::new(resource, &sealed, &description)),
                    false,
                    settled.action == Action::Replace,
                );
                let mut now = Change {
                    target: (key != instance).then_some(key),
                    action: settled.action,
                    conditional: false,
                    props: settled.diff.props,
                    grants: settled.diff.grants,
                    access,
                    removals: rows.claims.borrow().removals(
                        row,
                        Some(&instance),
                        resource.on_removal.retains(),
                        settled.delete_first,
                    ),
                    ..planned.clone()
                };
                now.describe_generation(provider);
                let amendment = Amendment { planned, now: &now };
                if !approver.amendment(amendment).await {
                    if earlier_delete {
                        return Err(Error::conflict(
                            "stopped before changing it: it must delete before replacement. Deploy again to review this order",
                        ));
                    }
                    return Err(Error::conflict(format!(
                        "stopped before changing it: it needs {}, and the plan showed {}. Deploy again to see the new plan",
                        wording(settled.action),
                        wording(planned.action)
                    )));
                }
            }
            (settled.action, settled.delete_first, instance)
        } else {
            (
                planned.action,
                decided.delete_first,
                decided.instance.clone(),
            )
        };

        if matches!(action, Action::Create | Action::Adopt | Action::Replace) {
            // A name can resolve late, or be taken after plan approval.
            // Recheck before writing the row or running a delete-first step.
            // Taken before the call: the rows change while it waits.
            let generations = super::super::generations(rows.rows.borrow().values(), document);
            let target = self
                .target(
                    provider,
                    identity(&instance),
                    resource,
                    &sealed.props,
                    row.as_ref(),
                    delete_first,
                    &generations,
                    None,
                )
                .await?;
            if super::super::keeps_credentials(provider) && target.instance != instance {
                return Err(Error::conflict(
                    "the credential to retire changed after planning. Run cargo spelter plan again",
                ));
            }
            let key = provider.physical_key(identity(&target.instance), &sealed.props)?;
            rows.claims.borrow_mut().claim(
                &resource.kind,
                &resource.provider,
                key.clone(),
                &resource.id,
            )?;
            let action = match (&row, &target.observed) {
                (None, Some(_)) => Action::Adopt,
                (None, None) => Action::Create,
                _ => action,
            };
            let adopting = target.observed.as_ref().is_some_and(|obj| !obj.is_ours());
            if decided.adoption.is_some() && !adopting {
                return Err(Error::conflict("the adoption target changed. Plan again"));
            }
            if adopting && rows.repair.is_some() {
                let kept = target.observed.as_ref().is_some_and(|found| {
                    matches!(found.holder, spelter_core::Holder::Generation(_))
                });
                return Err(Error::conflict(format!(
                    "its recorded object is gone and another is in its place, and a repair takes over nothing; {}",
                    (self.options.advise)(&crate::Advice::Adopt { kept })
                )));
            }
            if rows.guard.is_some()
                && (action != planned.action
                    || target.instance != decided.instance
                    || delete_first != decided.delete_first
                    || adopting)
            {
                return Err(Error::conflict("target changed between approval and apply"));
            }
            if adopting && !planned.adopting {
                let now = Change {
                    action,
                    adopting,
                    conditional: false,
                    target: (key != target.instance).then(|| key.clone()),
                    ..planned.clone()
                };
                if !approver.amendment(Amendment { planned, now: &now }).await {
                    return Err(Error::conflict(
                        "stopped before taking ownership of an existing target. Deploy again to review the adoption",
                    ));
                }
            }
            // What a write that lands on an object already there takes
            // with it, asked again just before it is made: only what the
            // plan showed may go.
            if (action != Action::Replace || !decided.delete_first)
                && (target.observed.is_some() || decided.takes.recheck || !decided.takes.is_empty())
            {
                crate::with_pass(0, async {
                    let again = self
                        .patiently(&resource.id, || {
                            provider.plan(spelter_core::PlanRequest {
                                identity: identity(&target.instance),
                                adopting,
                                protected: resource.protect,
                                prior: None,
                                inputs: &veiled,
                                differences: &[],
                            })
                        })
                        .await?;
                    rows.ask_again(
                        provider,
                        (&resource.id, &target.instance),
                        (&format!("writing {key}"), &key),
                        &again.takes,
                        planned.destination.as_deref(),
                        false,
                    )
                    .await
                })
                .await?;
            }
            let sealed = self
                .runtime
                .rebind(&resource.id, sealed, bound, &target.instance)?;
            let since = self.started(resource, action);
            let generation = Attempt {
                secret_inputs: resource.secret_inputs(),
                instance: target.instance.clone(),
                naming_id: naming_id(row.as_ref(), &target.instance).map(str::to_owned),
                provider: resource.provider.clone(),
                destination: planned.destination.clone(),
                version: provider.version(),
                inputs: sealed.clone(),
                // An explicit adoption can fail before the provider has taken
                // ownership. Do not treat that observation as a confirmed object.
                attrs: target
                    .observed
                    .as_ref()
                    .filter(|found| found.is_ours())
                    .map(|found| found.attrs.clone()),
                upstream: upstream.clone(),
            };
            let transition = self.intent(action, resource, row.as_ref(), generation, delete_first);
            rows.record(&resource.id, transition).await?;
            self.delete_first(rows, &resource.id).await?;
            let reported = self
                .patiently(&resource.id, || {
                    rows.dispatch(
                        provider,
                        resource,
                        action,
                        delete_first,
                        &sealed,
                        Apply {
                            sealed: &sealed,
                            adopting,
                            protected: resource.protect,
                            previous: None,
                            identity: identity(&target.instance),
                            inputs: &inputs,
                            prior: None,
                            attrs: decided
                                .adoption
                                .as_ref()
                                .or_else(|| target.observed.as_ref().map(|found| &found.attrs)),
                        },
                    )
                })
                .await?;
            if let Some(reserved) = reservation {
                reserved.check(&resource.id, &reported.redacted())?;
            }
            let encrypted = self.runtime.encrypt(
                identity(&target.instance),
                &reported,
                provider.generates_secrets(),
            )?;
            rows.record(
                &resource.id,
                confirm(&reported, encrypted, &target.instance, &sealed)?,
            )
            .await?;
            self.finished(resource, action, since);
            return Ok((action, reported));
        }

        let row = row
            .as_ref()
            .ok_or_else(|| Error::msg("spelter bug: missing row for an existing resource"))?;
        let sealed = self
            .runtime
            .rebind(&resource.id, sealed, bound, row.current().instance())?;
        match action {
            Action::Update => {
                // What the update takes with it, asked again just before it
                // is made: only what the plan showed may go.
                if let Some(attrs) = row.current().attrs() {
                    let difference = crate::plan::diff(row.current().inputs(), &veiled);
                    let own = planned
                        .target
                        .as_deref()
                        .unwrap_or(row.current().instance());
                    crate::with_pass(0, async {
                        let again = self
                            .patiently(&resource.id, || {
                                provider.plan(spelter_core::PlanRequest {
                                    identity: identity(row.current().instance()),
                                    adopting: false,
                                    protected: row.protect() || resource.protect,
                                    prior: Some(Prior {
                                        inputs: row.current().inputs(),
                                        attrs,
                                    }),
                                    inputs: &veiled,
                                    differences: &difference.differences,
                                })
                            })
                            .await?;
                        rows.ask_again(
                            provider,
                            (&resource.id, row.current().instance()),
                            (&format!("updating {own}"), own),
                            &again.takes,
                            planned.destination.as_deref(),
                            false,
                        )
                        .await
                    })
                    .await?;
                }
                let since = self.started(resource, Action::Update);
                // The row keeps the last confirmed inputs and attributes
                // until the update is confirmed, so a failure is compared
                // against them next time.
                rows.record(
                    &resource.id,
                    Transition::Update {
                        protect: resource.protect,
                        upstream: upstream.clone(),
                    },
                )
                .await?;
                let previous = row
                    .current()
                    .encrypted_attrs()
                    .map(|_| {
                        self.runtime
                            .restore(identity(row.current().instance()), row.current())
                    })
                    .transpose()?;
                let prior = row.current().attrs().map(|attrs| Prior {
                    inputs: row.current().inputs(),
                    attrs,
                });
                if let Some(previous) = prior
                    && provider.observation() != spelter_core::Observation::StateOnly
                {
                    let current = crate::with_pass(
                        0,
                        self.patiently(&resource.id, || {
                            provider.observe(spelter_core::Observe {
                                identity: identity(row.current().instance()),
                                props: &previous.inputs.props,
                                attrs: Some(previous.attrs),
                            })
                        }),
                    )
                    .await?;
                    if !current.is_some_and(|object| object.is_ours()) {
                        return Err(Error::conflict(
                            "the update lost its target or ownership. Plan again",
                        ));
                    }
                }
                let reported = self
                    .patiently(&resource.id, || {
                        rows.dispatch(
                            provider,
                            resource,
                            action,
                            false,
                            &sealed,
                            Apply {
                                sealed: &sealed,
                                adopting: false,
                                protected: row.protect() || resource.protect,
                                previous: previous.as_ref(),
                                identity: identity(row.current().instance()),
                                inputs: &inputs,
                                prior,
                                attrs: row.current().attrs(),
                            },
                        )
                    })
                    .await?;
                if let Some(reserved) = reservation {
                    reserved.check(&resource.id, &reported.redacted())?;
                }
                let encrypted = self.runtime.encrypt(
                    identity(row.current().instance()),
                    &reported,
                    provider.generates_secrets(),
                )?;
                rows.record(
                    &resource.id,
                    confirm(&reported, encrypted, row.current().instance(), &sealed)?,
                )
                .await?;
                self.finished(resource, Action::Update, since);
                Ok((Action::Update, reported))
            }
            _ => {
                let reported = self
                    .runtime
                    .restore(identity(row.current().instance()), row.current())?;
                let recorded = row.current().inputs() == &sealed
                    && row.current().upstream() == upstream
                    && row.on_removal() == resource.on_removal
                    && row.protect() == resource.protect
                    && row.current().destination() == planned.destination.as_deref()
                    && row.links() == rows.links[&resource.id];
                if !recorded {
                    rows.record(
                        &resource.id,
                        Transition::Record {
                            recorded: rows.recorded(resource),
                            inputs: sealed,
                            upstream,
                            on_removal: resource.on_removal,
                            protect: resource.protect,
                        },
                    )
                    .await?;
                }
                Ok((Action::Noop, reported))
            }
        }
    }
}
