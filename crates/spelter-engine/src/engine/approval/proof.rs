//! Project public approval records into the shared Lean checker.
use std::{path::Path, process::Command};

use serde_json::Value;
use spelter_core::{Error, Result};

use super::{AuthorizedEffect, Permissions, Receipt, SavedPlan};

impl AuthorizedEffect {
    fn projection(&self) -> Value {
        serde_json::json!({
            "stack": self.stack, "stage": self.stage, "id":self.id,
            "kind":self.kind, "action":self.action, "localProvider":self.provider.local,
            "configuration":self.provider.name, "version":self.version, "destination":self.destination,
            "target":self.target, "generation":self.instance, "inputs":self.inputs,
            "permissions":self.permissions, "deleteFirst":self.delete_first,
        })
    }
}

pub(super) fn prove(
    reviewed: &str,
    claimed: &str,
    approved: &[AuthorizedEffect],
    previous: &[AuthorizedEffect],
    requested: &[AuthorizedEffect],
    receipt: bool,
) -> Result<()> {
    run_checker(serde_json::json!({
        "receipt":receipt,
        "previous":previous.iter().map(AuthorizedEffect::projection).collect::<Vec<_>>(),
        "authorization":{
            "reviewed":reviewed,"claimed":claimed,
            "approved":approved.iter().map(AuthorizedEffect::projection).collect::<Vec<_>>(),
            "requested":requested.iter().map(AuthorizedEffect::projection).collect::<Vec<_>>(),
        }
    }))
}

mod policy;

const CHECKER: &str = include_str!("../../../proof/Approval.lean");
const TOOLCHAIN: &str = include_str!("../../../proof/lean-toolchain");

fn lean(home: &Path) -> Command {
    let mut lean = Command::new("lean");
    lean.current_dir(home).env_clear();
    for key in ["PATH", "HOME", "ELAN_HOME", "SYSTEMROOT"] {
        if let Some(value) = std::env::var_os(key) {
            lean.env(key, value);
        }
    }
    lean.env("ELAN_TOOLCHAIN", TOOLCHAIN.trim());
    lean
}

/// Run the pinned checker with data only. Never load a proof or import path
/// supplied in the saved plan, project directory or caller's Lean environment.
fn run_checker(payload: Value) -> Result<()> {
    use std::{io::Write, process::Stdio};
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("Approval.lean"), CHECKER)?;
    let unavailable = || {
        Error::invalid(format!(
            "cannot run the approval checker. Install {} and put lean on PATH",
            TOOLCHAIN.trim()
        ))
    };
    let mut child = lean(home.path())
        .args(["--run", "Approval.lean"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| unavailable())?;
    let sent = child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&payload)?);
    let output = child.wait_with_output()?;
    sent.map_err(|_| unavailable())?;
    match (output.status.code(), output.stdout.as_slice()) {
        (Some(0), b"verified\n") => Ok(()),
        (Some(1), b"") => Err(Error::conflict("the Lean checker refused the request")),
        _ => Err(unavailable()),
    }
}

impl SavedPlan {
    /// Run the executable Lean policy on the actual candidate operations.
    pub fn prove(&self, effects: &[AuthorizedEffect]) -> Result<()> {
        prove(
            self.digest(),
            self.digest(),
            &self.effects(),
            &[],
            effects,
            false,
        )
    }
    /// Independently check both links, from review to locked preflight and
    /// from preflight to the provider calls recorded in the receipt.
    pub fn prove_receipt(&self, receipt: &Receipt) -> Result<()> {
        prove(
            self.digest(),
            &receipt.approval,
            &self.effects(),
            &receipt.previous,
            &receipt.requested,
            false,
        )?;
        prove(
            self.digest(),
            &receipt.approval,
            &receipt.requested,
            &[],
            &receipt.effects,
            true,
        )
    }
}

impl Permissions {
    /// Independently check the permission allowlist with the bundled Lean
    /// checker. This is separate from verifying the effects in an approval.
    pub fn prove(&self, permitted: &Self) -> Result<()> {
        run_checker(serde_json::json!({
            "policy": {
                "permitted": permitted.projection()?,
                "requested": self.projection()?,
            }
        }))
    }

    fn projection(&self) -> Result<Value> {
        use serde_json::json;
        use std::collections::BTreeSet;

        use crate::inspection::canonical_statement;
        let imports = |uses: &BTreeSet<crate::ImportUse>| {
            uses.iter()
                .map(|r| Ok(json!({"name": canonical_statement(&serde_json::to_value(&r.reference)?), "pointer": r.pointer})))
                .collect::<Result<Vec<_>>>()
        };
        let mut resources = Vec::new();
        for (id, p) in &self.resources {
            let access = &p.access;
            let additional = access
                .additional
                .as_ref()
                .filter(|v| !v.is_null())
                .map(canonical_statement);
            let mut bindings = Vec::new();
            for (field, statement) in &access.bindings {
                bindings.push(json!({"field": field, "statement": canonical_statement(statement)}));
            }
            resources.push(json!({
                "subject": {
                    "id": id, "kind": p.kind, "lookup": p.lookup, "localProvider": p.provider.local,
                    "configuration": p.provider.name, "version": p.version,
                    "destination": p.destination, "target": p.target, "additional": additional,
                },
                "bindings": bindings,
                "secrets": access.secrets,
                "imports": imports(&p.imports)?,
            }));
        }
        Ok(json!({
            "format": self.format, "stack": self.stack, "stage": self.stage,
            "resolved": self.resolved, "resources": resources,
            "secretOutputs": self.secret_outputs,
            "importedOutputs": imports(&self.imported_outputs)?,
        }))
    }
}
