//! The only input to Lean is a projection of pinned data and the engine's
//! locked plan. Never pass application code, variable values or credentials.
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{Arc, OnceLock},
};

use serde::Serialize;
use serde_json::{Value, json};
use spelter::{Amendment, Approver, Error, Plan, Result};
use spelter_core::BoxFuture;
use spelter_worker::Binding;

use super::{
    super::{ScriptAttrs, Service, WorkerScriptProps},
    Site,
};
use crate::contract::Contract;

pub(super) const CHECKER: &str = include_str!("../../../proof/Worker.lean");
const TOOLCHAIN: &str = include_str!("../../../proof/lean-toolchain");

#[derive(Serialize)]
pub(super) struct Evidence {
    required: Contract,
    declared: Contract,
    variables: Vec<String>,
    resources: Vec<String>,
}

impl Evidence {
    pub fn new(site: &Site, (required, declared): (Contract, Contract)) -> Self {
        let mut variables = Vec::new();
        let mut resources = Vec::new();
        for (name, value) in &site.bindings {
            match value {
                Binding::PlainText { .. } => variables.push(name.clone()),
                _ => resources.push(name.clone()),
            }
        }
        Self {
            required,
            declared,
            variables,
            resources,
        }
    }

    pub fn verify(&self) -> Result<()> {
        match check("release", &serde_json::to_vec(self)?)? {
            Decision::Verified => Ok(()),
            _ => Err(Error::invalid("unexpected Lean release decision")),
        }
    }
}

enum Decision {
    Verified,
    Unchanged,
    Update,
    Upload,
}

fn check(mode: &str, data: &[u8]) -> Result<Decision> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("Worker.lean"), CHECKER)?;
    let mut lean = Command::new("lean");
    lean.current_dir(dir.path()).env_clear();
    for key in ["PATH", "HOME", "ELAN_HOME", "SYSTEMROOT"] {
        if let Some(value) = std::env::var_os(key) {
            lean.env(key, value);
        }
    }
    let unavailable = || {
        Error::msg(format!(
            "cannot run the Worker policy. Install {} and put lean on PATH",
            TOOLCHAIN.trim()
        ))
    };
    let mut child = lean
        .env("ELAN_TOOLCHAIN", TOOLCHAIN.trim())
        .args(["--run", "Worker.lean", mode])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| unavailable())?;
    let sent = child.stdin.take().unwrap().write_all(data);
    let output = child.wait_with_output()?;
    sent.map_err(|_| unavailable())?;
    match (output.status.code(), output.stdout.as_slice()) {
        (Some(0), b"verified\n") => Ok(Decision::Verified),
        (Some(0), b"unchanged\n") => Ok(Decision::Unchanged),
        (Some(0), b"update\n") => Ok(Decision::Update),
        (Some(0), b"upload\n") => Ok(Decision::Upload),
        (Some(1), b"") => Err(Error::conflict(format!(
            "the Lean policy refused this production Worker {mode}"
        ))),
        _ => Err(unavailable()),
    }
}

/// Only an approved update can create this value. The provider reuses the
/// exact locked review to check the concrete operation before uploading.
pub(in crate::remote) struct Permit(Value);

impl Permit {
    pub(in crate::remote) async fn check_upload(
        &self,
        service: &Service,
        props: &WorkerScriptProps,
        digest: &str,
        live: &ScriptAttrs,
    ) -> Result<()> {
        let data = serde_json::to_vec(&json!({
            "review": self.0,
            "target": service.path(),
            "digest": digest,
            "variables": props.vars.keys().collect::<Vec<_>>(),
            "resources": props.resources.keys().collect::<Vec<_>>(),
            "activeVersion": live.version.is_some(),
            "workersDev": live.workers_dev,
            "previewUrls": live.preview_urls,
        }))?;
        match tokio::task::spawn_blocking(move || check("upload", &data)).await?? {
            Decision::Upload => Ok(()),
            _ => Err(Error::invalid("expected a Lean upload decision")),
        }
    }
}

pub(super) struct UpdateSite {
    pub account: String,
    pub stack: String,
    pub domain: String,
    pub release: Evidence,
    pub digest: String,
    pub permit: Arc<OnceLock<Permit>>,
    pub failure: OnceLock<Error>,
}

impl UpdateSite {
    fn review(&self, plan: &Plan) -> Value {
        let changes: Vec<_> = plan
            .changes
            .iter()
            .map(|c| {
                let properties: Vec<_> = c
                    .props
                    .iter()
                    .map(|p| p.path.split('.').next().unwrap_or_default())
                    .collect();
                json!({
                    "id": c.id, "kind": c.kind, "target": c.target, "action": c.action,
                    "conditional": c.conditional, "renamed": c.renamed_from.is_some(),
                    "leftovers": c.leftovers, "removals": c.removals.len(),
                    "lifecycle": c.protect.is_some() || c.retain.is_some(),
                    "grants": c.grants.len(), "properties": properties,
                })
            })
            .collect();
        json!({
            "target": { "stack": self.stack, "account": self.account, "domain": self.domain },
            "release": &self.release,
            "expectedDigest": &self.digest,
            "plan": { "stack": plan.stack, "stage": plan.stage, "changes": changes },
        })
    }

    async fn approve(&self, plan: &Plan) -> Result<()> {
        let review = self.review(plan);
        let data = serde_json::to_vec(&review)?;
        let decision = tokio::task::spawn_blocking(move || check("plan", &data)).await??;
        match decision {
            Decision::Unchanged => Ok(()),
            Decision::Update => self
                .permit
                .set(Permit(review))
                .map_err(|_| Error::conflict("Worker update was already approved")),
            Decision::Verified | Decision::Upload => {
                Err(Error::invalid("expected a Lean plan decision"))
            }
        }
    }
}

impl Approver for UpdateSite {
    fn plan<'a>(&'a self, plan: &'a Plan) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if let Err(error) = self.approve(plan).await {
                let _ = self.failure.set(error);
                return false;
            }
            true
        })
    }

    fn amendment<'a>(&'a self, _: Amendment<'a>) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}
