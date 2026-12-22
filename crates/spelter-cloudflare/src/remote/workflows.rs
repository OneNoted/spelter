use std::collections::BTreeMap;

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{Inside, Result};

use super::Cloudflare;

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

impl Cloudflare {
    fn workflow_path(&self, script: &str, workflow: &str) -> Result<String> {
        let named = crate::workflows::named(script, workflow);
        Ok(format!(
            "/accounts/{}/workflows/{named}",
            self.account_id()?
        ))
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
            let path = self.workflow_path(script, workflow)?;
            let body = json!({"class_name": workflow, "script_name": script});
            let _: Value = api
                .send(api.request(Method::PUT, &path).json(&body))
                .await?;
        }
        Ok(())
    }

    /// Cloudflare deletes a workflow's instances with it, and keeps a workflow
    /// whose script is deleted, so a Worker deletes its own.
    pub(crate) async fn delete_workflows(&self, script: &str, workflows: &[&String]) -> Result<()> {
        if workflows.is_empty() {
            return Ok(());
        }
        let api = self.api().await?;
        for workflow in workflows {
            let path = self.workflow_path(script, workflow)?;
            let _gone = api
                .send_or_refused(api.request(Method::DELETE, &path), GONE)
                .await?;
        }
        Ok(())
    }

    /// What deleting each workflow takes: its instances, running or finished
    /// and kept until their retention ends, counted by state.
    pub(crate) async fn instances(
        &self,
        script: &str,
        workflows: &[&String],
    ) -> Result<Vec<Inside>> {
        #[derive(Deserialize)]
        struct Listed {
            status: String,
        }
        if workflows.is_empty() {
            return Ok(Vec::new());
        }
        let api = self.api().await?;
        let mut taken = Vec::new();
        for workflow in workflows {
            let path = self.workflow_path(script, workflow)?;
            if api
                .send_or_refused(api.request(Method::GET, &path), GONE)
                .await?
                .is_err()
            {
                continue;
            }
            let mut states: BTreeMap<String, usize> = BTreeMap::new();
            let mut cursor: Option<String> = None;
            loop {
                let mut request = api.request(Method::GET, &format!("{path}/instances"));
                request = request.query(&[("per_page", "100")]);
                if let Some(cursor) = &cursor {
                    request = request.query(&[("cursor", cursor)]);
                }
                let (page, info): (Vec<Listed>, Value) = api.send_listing(request).await?;
                for listed in &page {
                    *states.entry(listed.status.clone()).or_default() += 1;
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
