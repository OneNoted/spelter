//! Compare resolved requests with the reviewed policy. Keep the decision and
//! the explanation together so agents see exactly what apply enforces.

use std::{collections::BTreeMap, fmt};

use serde::{Serialize, Serializer, ser::SerializeStruct};
use spelter_core::{Error, ProviderConfig, Result, SecretUse};

use super::{AccessReport, ImportUse, Permission, Permissions, same_statement};

pub(super) const FORMAT: &str = "spelter.permissions.v1";

/// All reasons for refusal, grouped by the subject requesting access.
/// An absent resource has no violations. The stack list includes exports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyVerdict {
    pub stack: Vec<PolicyViolation>,
    pub resources: BTreeMap<String, Vec<PolicyViolation>>,
}

/// Provider statements are opaque. A difference identifies the field to
/// review, without echoing the contents of either statement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PolicyViolation {
    Format,
    Stack,
    Stage,
    Unresolved,
    MissingResource,
    MissingTarget,
    MissingVersion,
    Unreported,
    Kind,
    Lookup,
    Provider {
        approved: ProviderConfig,
        requested: ProviderConfig,
    },
    Version {
        approved: Option<u32>,
        requested: u32,
    },
    Destination {
        approved: Option<String>,
        requested: Option<String>,
    },
    Target {
        approved: Option<String>,
        requested: String,
    },
    ProviderAccess,
    Binding {
        field: String,
    },
    Secret(SecretUse),
    Import(ImportUse),
}

impl Permissions {
    /// Compare a resolved permission set to an explicit allowlist. Removing a
    /// resource or an entire binding is allowed. Within a provider statement
    /// only exact equality suffices.
    pub fn compare(&self, allowed: &Self) -> PolicyVerdict {
        use PolicyViolation::*;
        let mut verdict = PolicyVerdict::default();
        if self.format != FORMAT || allowed.format != FORMAT {
            verdict.stack.push(Format);
        }
        if self.stack != allowed.stack {
            verdict.stack.push(Stack);
        }
        if self.stage != allowed.stage {
            verdict.stack.push(Stage);
        }
        if !self.resolved || !allowed.resolved {
            verdict.stack.push(Unresolved);
        }
        verdict.stack.extend(
            self.imported_outputs
                .difference(&allowed.imported_outputs)
                .cloned()
                .map(Import),
        );
        verdict.stack.extend(
            self.secret_outputs
                .difference(&allowed.secret_outputs)
                .cloned()
                .map(Secret),
        );
        for (id, requested) in &self.resources {
            let violations = requested.violations(allowed.resources.get(id));
            if !violations.is_empty() {
                verdict.resources.insert(id.clone(), violations);
            }
        }
        verdict
    }

    /// Enforce exactly the same policy as [`Self::compare`].
    pub fn check(&self, allowed: &Self) -> Result<()> {
        self.compare(allowed).check()
    }
}

impl Permission {
    fn violations(&self, allowed: Option<&Self>) -> Vec<PolicyViolation> {
        use PolicyViolation::*;
        let mut issues = Vec::new();
        if self.target.as_ref().is_none_or(String::is_empty) {
            issues.push(MissingTarget);
        }
        if self.version.is_none() {
            issues.push(MissingVersion);
        }
        let Some(allowed) = allowed else {
            if !self.access.reported() {
                issues.push(Unreported);
            }
            issues.push(MissingResource);
            return issues;
        };
        if self.kind != allowed.kind {
            issues.push(Kind);
        }
        if self.lookup != allowed.lookup {
            issues.push(Lookup);
        }
        if self.provider != allowed.provider {
            issues.push(Provider {
                approved: allowed.provider.clone(),
                requested: self.provider.clone(),
            });
        }
        if let Some(requested) = self.version
            && self.version != allowed.version
        {
            issues.push(Version {
                approved: allowed.version,
                requested,
            });
        }
        if self.destination != allowed.destination {
            issues.push(Destination {
                approved: allowed.destination.clone(),
                requested: self.destination.clone(),
            });
        }
        if let Some(requested) = &self.target
            && !requested.is_empty()
            && self.target != allowed.target
        {
            issues.push(Target {
                approved: allowed.target.clone(),
                requested: requested.clone(),
            });
        }
        issues.extend(
            self.imports
                .difference(&allowed.imports)
                .cloned()
                .map(Import),
        );
        issues.extend(self.access.violations(&allowed.access));
        issues
    }
}

impl PartialEq for AccessReport {
    fn eq(&self, other: &Self) -> bool {
        self.secrets == other.secrets
            && self.bindings.len() == other.bindings.len()
            && self.changed_bindings(other).next().is_none()
            && same_statement(self.additional.as_ref(), other.additional.as_ref())
    }
}

impl AccessReport {
    fn reported(&self) -> bool {
        self.additional.as_ref().is_some_and(|v| !v.is_null())
    }

    fn changed_bindings<'a>(&'a self, allowed: &'a Self) -> impl Iterator<Item = &'a String> {
        self.bindings
            .iter()
            .filter(|(field, statement)| {
                !same_statement(allowed.bindings.get(*field), Some(*statement))
            })
            .map(|(field, _)| field)
    }

    pub(super) fn covered_by(&self, allowed: &Self) -> bool {
        self.violations(allowed).next().is_none()
    }

    fn violations<'a>(&'a self, allowed: &'a Self) -> impl Iterator<Item = PolicyViolation> + 'a {
        use PolicyViolation::*;
        let additional = if !self.reported() {
            Some(Unreported)
        } else if !same_statement(self.additional.as_ref(), allowed.additional.as_ref()) {
            Some(ProviderAccess)
        } else {
            None
        };
        let bindings = self
            .changed_bindings(allowed)
            .cloned()
            .map(|field| Binding { field });
        additional.into_iter().chain(bindings).chain(
            self.secrets
                .difference(&allowed.secrets)
                .cloned()
                .map(Secret),
        )
    }
}

impl PolicyVerdict {
    pub fn authorized(&self) -> bool {
        self.stack.is_empty() && self.resources.is_empty()
    }

    /// Convert a comparison to the same diagnostic as [`Permissions::check`].
    pub fn check(&self) -> Result<()> {
        self.check_with(crate::Advice::plain)
    }

    /// [`PolicyVerdict::check`], saying what to do in the words of
    /// `advise`.
    pub fn check_with(&self, advise: fn(&crate::Advice) -> String) -> Result<()> {
        if self.authorized() {
            return Ok(());
        }
        let mut invalid = false;
        let mut reasons = Vec::new();
        for (subject, issues) in std::iter::once(("stack", &self.stack)).chain(
            self.resources
                .iter()
                .map(|(id, issues)| (id.as_str(), issues)),
        ) {
            for issue in issues {
                use PolicyViolation::*;
                invalid |= matches!(
                    issue,
                    Format
                        | Stack
                        | Stage
                        | Unresolved
                        | MissingTarget
                        | MissingVersion
                        | Unreported
                );
                reasons.push(if *issue == Unresolved {
                    format!(
                        "{subject} {issue}. {}",
                        advise(&crate::Advice::ResolvedPolicies)
                    )
                } else {
                    format!("{subject} {issue}")
                });
            }
        }
        let message = reasons.join("\n");
        Err(if invalid {
            Error::invalid(message)
        } else {
            Error::conflict(message)
        })
    }
}

impl Serialize for PolicyVerdict {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut verdict = serializer.serialize_struct("PolicyVerdict", 4)?;
        verdict.serialize_field("format", "spelter.permission-check.v1")?;
        verdict.serialize_field("authorized", &self.authorized())?;
        verdict.serialize_field("stack", &self.stack)?;
        verdict.serialize_field("resources", &self.resources)?;
        verdict.end()
    }
}

impl fmt::Display for PolicyViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use PolicyViolation::*;
        match self {
            Format => f.write_str("requires the spelter.permissions.v1 policy format"),
            Stack => f.write_str("name differs from the approved stack"),
            Stage => f.write_str("stage differs from the approved stage"),
            Unresolved => f.write_str("requires resolved policies"),
            MissingResource => f.write_str("has no permission policy"),
            MissingTarget => f.write_str("has no resolved target"),
            MissingVersion => f.write_str("has no provider version"),
            Unreported => f.write_str("has no provider permission report"),
            Kind => f.write_str("changes the resource kind"),
            Lookup => f.write_str("changes whether the resource is read-only"),
            Provider { .. } => f.write_str("changes the provider configuration"),
            Version { requested, .. } => write!(f, "requests provider version {requested}"),
            Destination {
                requested: Some(address),
                ..
            } => write!(f, "changes the destination to {address:?}"),
            Destination {
                requested: None, ..
            } => f.write_str("omits the approved destination"),
            Target { requested, .. } => write!(f, "changes the target to {requested:?}"),
            ProviderAccess => f.write_str("changes provider permissions"),
            Binding { field } => write!(f, "requests unapproved permissions for binding {field:?}"),
            Secret(usage) => write!(
                f,
                "requests unapproved secret {:?} at {:?}",
                usage.name, usage.pointer
            ),
            Import(usage) => write!(
                f,
                "requests an unapproved import from {}/{} at {:?}",
                usage.reference.stack, usage.reference.stage, usage.pointer
            ),
        }
    }
}
