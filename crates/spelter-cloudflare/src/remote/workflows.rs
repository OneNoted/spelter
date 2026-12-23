use std::collections::BTreeMap;

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{Error, Inside, Result};

use super::Cloudflare;
use crate::workflows::named;

// A workflow that is gone answers 404, which the live account sent with this code.
// https://developers.cloudflare.com/api/resources/workflows/methods/delete/
const GONE: u64 = 10200;

const LIVE: [&str; 6] = [
    "queued",
    "running",
    "paused",
    "waiting",
    "waitingForPause",
    "rollingBack",
];

/// A workflow as Cloudflare lists it.
#[derive(Clone, Deserialize)]
pub(crate) struct Listed {
    name: String,
    class_name: String,
    script_name: String,
}

impl Cloudflare {
    /// The workflows on Cloudflare that run in `script`. A workflow of
    /// `declared` whose name Cloudflare gives another script is refused.
    pub(crate) async fn workflows_of(
        &self,
        script: &str,
        declared: &[String],
    ) -> Result<Vec<Listed>> {
        let api = self.api().await?;
        let path = format!("/accounts/{}/workflows", self.account_id()?);
        let mut listed: Vec<Listed> = Vec::new();
        for page in 1.. {
            let request = api.request(Method::GET, &path);
            let request =
                request.query(&[("per_page", "100".to_owned()), ("page", page.to_string())]);
            let (more, info): (Vec<Listed>, Value) = api.send_listing(request).await?;
            let short = more.len() < 100;
            listed.extend(more);
            let total = info["total_count"].as_u64();
            if short || total.is_none_or(|total| listed.len() as u64 >= total) {
                break;
            }
        }
        for workflow in declared {
            let named = named(script, workflow);
            if let Some(held) = (listed.iter()).find(|l| l.name == named && l.script_name != script)
            {
                return Err(Error::conflict(format!(
                    "Cloudflare has a workflow {named} that runs in the Worker {}, so the workflow {workflow} of this Worker cannot take its name: give it another NAME",
                    held.script_name
                )));
            }
        }
        listed.retain(|l| l.script_name == script);
        Ok(listed)
    }

    /// What a deploy of `declared` does to the workflows of `script`: notes
    /// for the plan, and the instances of each workflow it deletes.
    pub(crate) async fn workflow_changes(
        &self,
        script: &str,
        declared: &[String],
    ) -> Result<(Vec<String>, Vec<Inside>)> {
        let listed = self.workflows_of(script, declared).await?;
        let made: Vec<String> = (declared.iter())
            .filter(|w| !listed.iter().any(|l| l.name == named(script, w)))
            .map(|w| format!("makes the workflow {w}"))
            .collect();
        let gone = undeclared(script, declared, listed);
        let objects = self.instances(&gone).await?;
        let counted = |l: &&Listed| {
            let end = format!("/{}", l.name);
            objects.iter().any(|object| object.address.ends_with(&end))
        };
        let deleted = gone.iter().filter(|l| !counted(l)).map(|l| {
            let workflow = match l.name == named(script, &l.class_name) {
                true => l.class_name.clone(),
                false => format!("{}, which runs the class {},", l.name, l.class_name),
            };
            format!("deletes the workflow {workflow} and its instances")
        });
        let notes = made.into_iter().chain(deleted).collect();
        Ok((notes, objects))
    }

    /// Deletes the workflows of `script` that `declared` does not name.
    pub(crate) async fn delete_undeclared(&self, script: &str, declared: &[String]) -> Result<()> {
        let listed = self.workflows_of(script, declared).await?;
        let gone = undeclared(script, declared, listed);
        if gone.is_empty() {
            return Ok(());
        }
        let api = self.api().await?;
        for workflow in gone {
            let path = self.workflow_path(&workflow.name)?;
            let _gone = api
                .send_or_refused(api.request(Method::DELETE, &path), GONE)
                .await?;
        }
        Ok(())
    }

    /// After an upload, so that the class is in the code Cloudflare runs.
    /// Registering again changes nothing.
    pub(crate) async fn register_workflows(
        &self,
        script: &str,
        workflows: &[String],
    ) -> Result<()> {
        if workflows.is_empty() {
            return Ok(());
        }
        let api = self.api().await?;
        for workflow in workflows {
            let path = self.workflow_path(&named(script, workflow))?;
            let body = json!({"class_name": workflow, "script_name": script});
            let _: Value = api
                .send(api.request(Method::PUT, &path).json(&body))
                .await?;
        }
        Ok(())
    }

    /// What deleting each workflow takes: its instances, running or finished
    /// and kept until their retention ends, counted by state.
    pub(crate) async fn instances(&self, workflows: &[Listed]) -> Result<Vec<Inside>> {
        #[derive(Deserialize)]
        struct Instance {
            status: String,
        }
        if workflows.is_empty() {
            return Ok(Vec::new());
        }
        let api = self.api().await?;
        let mut taken = Vec::new();
        for workflow in workflows {
            let path = self.workflow_path(&workflow.name)?;
            let mut states: BTreeMap<String, usize> = BTreeMap::new();
            let mut cursor: Option<String> = None;
            loop {
                let mut request = api.request(Method::GET, &format!("{path}/instances"));
                request = request.query(&[("per_page", "100")]);
                if let Some(cursor) = &cursor {
                    request = request.query(&[("cursor", cursor)]);
                }
                let (page, info): (Vec<Instance>, Value) = api.send_listing(request).await?;
                for instance in &page {
                    *states.entry(instance.status.clone()).or_default() += 1;
                }
                match info["cursor"].as_str().filter(|next| !next.is_empty()) {
                    Some(next) if !page.is_empty() && cursor.as_deref() != Some(next) => {
                        cursor = Some(next.to_owned());
                    }
                    _ => break,
                }
            }
            if let Some(loses) = counted(&states) {
                taken.push(Inside {
                    loses: Some(loses),
                    kind: Some("Workflow".to_owned()),
                    ..Inside::at(path.trim_start_matches("/accounts/"))
                });
            }
        }
        Ok(taken)
    }

    fn workflow_path(&self, named: &str) -> Result<String> {
        Ok(format!(
            "/accounts/{}/workflows/{named}",
            self.account_id()?
        ))
    }
}

fn undeclared(script: &str, declared: &[String], listed: Vec<Listed>) -> Vec<Listed> {
    let declared: Vec<String> = declared.iter().map(|w| named(script, w)).collect();
    listed
        .into_iter()
        .filter(|l| !declared.contains(&l.name))
        .collect()
}

fn counted(states: &BTreeMap<String, usize>) -> Option<String> {
    let total: usize = states.values().sum();
    if total == 0 {
        return None;
    }
    let mut parts: Vec<String> = (LIVE.iter())
        .filter_map(|state| states.get(*state).map(|n| format!("{n} {state}")))
        .collect();
    let finished: usize = (states.iter())
        .filter(|(state, _)| !LIVE.contains(&state.as_str()))
        .map(|(_, n)| n)
        .sum();
    if finished > 0 {
        parts.push(format!(
            "{finished} finished and kept until their retention ends"
        ));
    }
    let instances = if total == 1 { "instance" } else { "instances" };
    Some(format!("its {total} {instances}: {}", parts.join(", ")))
}
