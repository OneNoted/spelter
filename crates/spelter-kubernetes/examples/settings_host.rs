//! A deliberately narrow executor experiment. Install this executable and its
//! policy in a separate trusted environment. The project supplies only stdin.
//! No application crate, launcher, Cargo project or plugins are loaded here.
use std::io::{self, Read};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;
use spelter::{Action, App, Document, Error, LocalState, Options, Result, SavedPlan, Stack, bail};
use spelter_kubernetes::{Kubernetes, Namespace};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    context: String,
    kubeconfig: PathBuf,
    state: PathBuf,
    stage: String,
}

impl Policy {
    fn host(&self) -> App {
        Stack::new("settings")
            .provide(Kubernetes::from_kubeconfig(&self.kubeconfig, &self.context))
            .state(LocalState::new(&self.state))
            .program(|_| async { Err::<(), _>(Error::invalid("authoring is disabled")) })
    }

    /// The one free variable is a line of public text. Reconstruct the
    /// entire permitted document using trusted code, including every flag,
    /// output, expression, resource identity and provider selection.
    async fn accept(&self, document: &Document) -> Result<()> {
        document.check_closed()?;
        let props = document
            .resource("page")
            .and_then(|r| r.inputs.props.as_plain())
            .ok_or_else(|| Error::invalid("a literal page ConfigMap is required"))?;
        let title = props["manifest"]["data"]["title"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
            .ok_or_else(|| Error::invalid("expected a short public title"))?
            .to_owned();
        let template = Stack::new("settings").program(move |cx| {
            let title = title.clone();
            async move {
                Namespace::existing(&cx, "publishing").config_map("page", [("title", title)])?;
                Ok(())
            }
        });
        let expected = template
            .closed_document(&Options::stage(&self.stage))
            .await?;
        if document.write() != expected.write() {
            bail!("request is outside the permitted ConfigMap");
        }
        Ok(())
    }

    /// Explicitly exclude unrelated cleanup and replacements. A stage may
    /// have older state even when its incoming declaration is restricted.
    fn authorize(&self, plan: &SavedPlan) -> Result<()> {
        let [change] = plan.changes() else {
            bail!("expected a single change");
        };
        if change.id != "page"
            || change.kind != "Kubernetes.Object"
            || change.target.as_deref() != Some("core/ConfigMap/publishing/page")
            || change.destination.is_none()
            || change.leftovers != 0
            || !change.removals.is_empty()
            || change.renamed_from.is_some()
            || change.protect.is_some()
            || change.on_removal.is_some()
            || !matches!(
                change.action,
                Action::Create | Action::Update | Action::Noop
            )
            || plan.effects().len() != usize::from(change.action != Action::Noop)
        {
            bail!("only a create or update of the page ConfigMap is permitted");
        }
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let usage = || {
        Error::invalid("expected plan POLICY < request.json or apply POLICY SHA256 < approval.json")
    };
    let policy: Policy = serde_json::from_slice(&std::fs::read(args.get(1).ok_or_else(usage)?)?)?;
    if !policy.kubeconfig.is_absolute() || !policy.state.is_absolute() {
        bail!("policy paths must be absolute");
    }
    const LIMIT: u64 = 256 * 1024;
    let mut bytes = vec![];
    io::stdin().take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        bail!("request too large");
    }
    let input: Value = serde_json::from_slice(&bytes)?;
    let host = policy.host();
    match args.as_slice() {
        [cmd, _] if cmd == "plan" => {
            let document = Document::read(&input)?;
            if document.write() != input {
                bail!("unexpected document fields");
            }
            policy.accept(&document).await?;
            let (_, saved) = host
                .review_document(document, &Options::stage(&policy.stage))
                .await?;
            policy.authorize(&saved)?;
            saved.prove(&saved.effects())?;
            serde_json::to_writer_pretty(io::stdout(), &saved)?;
        }
        [cmd, _, digest] if cmd == "apply" => {
            let saved = SavedPlan::read(input)?;
            saved.expect(digest)?;
            policy.accept(&saved.document()?).await?;
            policy.authorize(&saved)?;
            let (_, receipt) = host.apply_saved(&saved, digest, true).await?;
            serde_json::to_writer_pretty(io::stdout(), &receipt)?;
        }
        _ => return Err(usage()),
    }
    Ok(())
}
