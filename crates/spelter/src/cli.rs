//! The command line every spelter program has.

mod inspect;
mod list;
mod logs;

use crate::{Receipt, SavedPlan};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{CommandFactory, Parser};
use futures::future::BoxFuture;
use serde_json::Value;
pub use spelter_cli::DEPLOYER;
use spelter_cli::{AuthCommand, Cli, Command, SelectionArgs, StateCommand};
use spelter_core::{Error, Result};
use spelter_engine::{
    Action, Amendment, ApprovePlanned, Approver, Event, Paint, Plan, Reporter, Silent, wording,
};

use crate::stack::{App, Options};

fn select(options: &mut Options, selection: SelectionArgs) {
    options.include = selection.include;
    options.exclude = selection.exclude;
}

/// Prints progress lines to the terminal.
struct Console {
    paint: Paint,
}

impl Reporter for Console {
    fn event(&self, event: Event<'_>) {
        // Once approved, losing a progress reader must not interrupt a write.
        if let Err(error) = write_report(|out| self.render(out, event)) {
            diagnostic(format_args!("Could not show deployment progress. {error}"));
        }
    }
}

impl Console {
    fn render(&self, out: &mut dyn Write, event: Event<'_>) -> io::Result<()> {
        let paint = &self.paint;
        let label = |id: &str, kind: &str| {
            format!("{} {}", paint.bold(id), paint.dim(&format!("({kind})")))
        };
        match event {
            Event::Started { .. } => {}
            Event::Finished {
                id,
                kind,
                action,
                elapsed,
            } => {
                if action == Action::Noop {
                    return Ok(());
                }
                let mark = paint.green("✓");
                writeln!(
                    out,
                    "{mark} {} {} {}",
                    label(id, kind),
                    paint.action(action, action.done()),
                    paint.dim(&format!("{:.1}s", elapsed.as_secs_f64())),
                )?;
            }
            Event::Waiting { id, reason } => {
                writeln!(
                    out,
                    "{} {} {}",
                    paint.dim("…"),
                    paint.bold(id),
                    paint.dim(&format!("waiting: {reason}"))
                )?;
            }
            Event::Failed { id, kind, error } => {
                writeln!(
                    out,
                    "{} {} {}",
                    paint.red("!"),
                    label(id, kind),
                    paint.red("failed")
                )?;
                for line in error.lines() {
                    writeln!(out, "    {line}")?;
                }
            }
            Event::Skipped { id, kind, because } => {
                writeln!(
                    out,
                    "{} {} {}",
                    paint.dim("○"),
                    label(id, kind),
                    paint.dim(&format!("skipped: {because} did not deploy")),
                )?;
            }
        }
        Ok(())
    }
}

/// Ask a yes-or-no question. Without a terminal there is nobody to ask, so
/// the answer is no and the reason is printed.
fn ask(question: &str) -> bool {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        diagnostic(format_args!(
            "There is no terminal to ask on. Pass --yes to go ahead without asking."
        ));
        return false;
    }
    if write_stdout(|out| write!(out, "{question} [y/N] ")).is_err() {
        return false;
    }
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Shows the plan, asks, and remembers a refusal.
struct Terminal<'a> {
    stack: &'a str,
    color: bool,
    yes: bool,
    question: &'static str,
    declined: AtomicBool,
}

impl Approver for Terminal<'_> {
    fn plan<'a>(&'a self, plan: &'a Plan) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if !display_plan(|out| write_plan(out, self.stack, plan, self.color)) {
                return false;
            }
            if plan.is_noop() || self.yes {
                return true;
            }
            let approved = ask(self.question);
            self.declined.store(!approved, Ordering::SeqCst);
            approved
        })
    }

    fn amendment<'a>(&'a self, amendment: Amendment<'a>) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if !display_plan(|out| {
                writeln!(out, "\n{}\n", amended(&amendment))?;
                writeln!(
                    out,
                    "{}",
                    amendment.now.render_with(self.color, crate::advice::rust)
                )
            }) {
                return false;
            }
            if self.yes {
                // Noninteractive approval covers the original plan only.
                // Propagate the engine's conflict so the caller sees a failure.
                return false;
            }
            let approved = ask("Go on?");
            self.declined.store(!approved, Ordering::SeqCst);
            approved
        })
    }
}

/// Preflight a private, same-directory destination before effects begin.
/// Only publish a complete recording, without replacing an existing file.
struct Recording<'a> {
    path: &'a Path,
    file: tempfile::NamedTempFile,
}

impl<'a> Recording<'a> {
    fn new(path: &'a Path) -> Result<Self> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(_) => {
                return Err(Error::invalid(format!(
                    "{} already exists (choose a new file)",
                    path.display()
                )));
            }
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let file = tempfile::Builder::new()
            .prefix(".spelter-")
            .tempfile_in(parent)?;
        Ok(Self { path, file })
    }

    fn finish(mut self, value: &impl serde::Serialize) -> Result<()> {
        serde_json::to_writer_pretty(&mut self.file, value)?;
        self.file.as_file().sync_all()?;
        self.file.persist_noclobber(self.path).map_err(|e| {
            Error::msg(format!(
                "creating {} (choose a new file): {}",
                self.path.display(),
                e.error
            ))
        })?;
        Ok(())
    }
}

fn write_private(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    Recording::new(path)?.finish(value)
}

fn read_saved(path: &Path, app: &App, options: &Options) -> Result<SavedPlan> {
    let saved = SavedPlan::read(serde_json::from_slice(&std::fs::read(path)?)?)?;
    let document = saved.document()?;
    if document.stack != app.name()
        || options.stage.as_ref().is_some_and(|s| s != &document.stage)
        || (options.local && document.resources.iter().any(|r| !r.provider.local))
    {
        return Err(Error::invalid(
            "saved plan does not match this stack, stage or mode",
        ));
    }
    Ok(saved)
}

// stderr may share the same closed pipe as stdout. Never replace the
// command's exit status with a panic while reporting a failure.
fn diagnostic(message: std::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{message}");
}

fn amended(amendment: &Amendment<'_>) -> String {
    let id = &amendment.now.id;
    if amendment.now.adopting && !amendment.planned.adopting {
        format!("{id} would take over an object that already exists, which the plan did not show.")
    } else if amendment.planned.action == amendment.now.action {
        format!("{id} now needs deletion before replacement.")
    } else {
        format!(
            "{id} needs {}, and the plan showed {}. A value it depends on was not known until now.",
            wording(amendment.now.action),
            wording(amendment.planned.action),
        )
    }
}

fn display_plan(render: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> bool {
    if let Err(error) = write_stdout(render) {
        diagnostic(format_args!("Could not display the plan. {error}"));
        return false;
    }
    true
}

fn write_stdout(render: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> io::Result<()> {
    let mut out = io::stdout().lock();
    render(&mut out)?;
    out.flush()
}

/// A report reader such as `head` can finish early. Backups and approval
/// prompts require a complete write and use `write_stdout` directly.
fn write_report(render: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> Result<()> {
    match write_stdout(render) {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result.map_err(Into::into),
    }
}

fn print_json(value: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    write_report(|out| writeln!(out, "{text}"))
}

fn deployment_json(app: &App, options: &Options, deployment: crate::Deployment) -> Result<()> {
    let changes: Vec<_> = deployment
        .changes
        .iter()
        .map(|(id, action)| serde_json::json!({ "id": id, "action": action }))
        .collect();
    print_json(&serde_json::json!({
        "stack": app.name(),
        "stage": deployment.stage,
        "partial": options.filtered(),
        "changes": changes,
        "outputs": deployment.outputs.redacted()
    }))
}

fn write_plan(out: &mut dyn Write, stack: &str, plan: &Plan, color: bool) -> io::Result<()> {
    let paint = Paint { color };
    writeln!(
        out,
        "{} {}",
        paint.bold(stack),
        paint.dim(&format!("stage {}", plan.stage))
    )?;
    writeln!(out, "{}", plan.render_with(color, crate::advice::rust))
}

async fn execute(app: &mut App, cli: Cli, color: bool) -> Result<ExitCode> {
    if let Some(path) = &cli.env_file {
        crate::secret::set_file(path)?;
    }
    if matches!(cli.command, Command::Dev { .. })
        && (cli.backend.is_some() || cli.profile.is_some())
    {
        return Err(Error::invalid(
            "dev uses its own state and credentials. Omit --backend and --profile",
        ));
    }
    if let Some(name) = cli.profile {
        crate::contributions::set_profile(name)?;
    }
    let catalog = crate::contributions::Catalog::linked()?;
    if let Some(name) = cli.backend.as_deref()
        && !matches!(
            &cli.command,
            Command::Providers
                | Command::Commands { .. }
                | Command::Auth { .. }
                | Command::Provider { .. }
                | Command::List(_)
                | Command::Build { .. }
                | Command::Document { .. }
                | Command::Graph { .. }
                | Command::Explain { .. }
                | Command::Permissions { .. }
                | Command::Prove { .. }
                | Command::Verify { file: Some(_), .. }
                | Command::State {
                    command: Some(StateCommand::Backends | StateCommand::Digest { file: Some(_) })
                }
        )
    {
        app.use_backend(catalog.connect(name).await?);
    }
    let console = Console {
        paint: Paint { color },
    };
    let mut options = Options {
        stage: cli.stage,
        local: cli.local,
        ..Options::default()
    };
    let cancelled = |terminal: &Terminal<'_>, result: Result<crate::Deployment>| match result {
        Err(_) if terminal.declined.load(Ordering::SeqCst) => {
            write_report(|out| writeln!(out, "Cancelled. Nothing more was changed."))?;
            Ok(None)
        }
        other => other.map(Some),
    };
    match cli.command {
        Command::Build { out } => app.build(&options, out.as_deref()).await?,
        Command::Dev {
            function,
            provider,
            prepare,
            port,
            command,
        } => {
            let service = catalog.dev(provider.as_deref())?;
            options.local = true;
            let stage = app.stage(&options)?;
            let mut args = command.into_iter();
            let target = match args.next() {
                Some(program) => crate::DevTarget::Command {
                    program,
                    args: args.collect(),
                },
                None if prepare => crate::DevTarget::Prepare { function },
                None => crate::DevTarget::Stack {
                    function,
                    port: port.unwrap_or(8787),
                },
            };
            service(app, crate::Dev { stage, target }).await?;
        }
        Command::Providers => print_json(&catalog.describe())?,
        Command::Commands { .. } => print_json(&spelter_cli::describe(Cli::command()))?,
        Command::Logs(args) => logs::run(app, options, args).await?,
        Command::Auth {
            command: AuthCommand::Status { provider },
        } => print_json(&catalog.status(&provider).await?)?,
        Command::Auth {
            command: AuthCommand::Profiles { provider },
        } => print_json(&catalog.profiles(&provider)?)?,
        Command::Auth {
            command: AuthCommand::Login { provider, scopes },
        } => catalog.login(&provider, &scopes)?,
        Command::Provider {
            provider,
            command,
            args,
        } => {
            print_json(&catalog.invoke(&provider, &command, args).await?)?;
        }
        Command::List(args) => list::run(app, &options, args).await?,
        Command::Plan {
            selection,
            check,
            json,
            force,
            adopt,
            out,
            destroy,
        } => {
            select(&mut options, selection);
            options.force = force;
            options.adopt = adopt;
            let (plan, saved) = if let Some(path) = out {
                let (plan, saved) = if destroy {
                    app.review_destroy(&options).await?
                } else {
                    app.save_plan(&options).await?
                };
                write_private(&path, &saved)?;
                (plan, Some(saved))
            } else if destroy {
                (app.plan_destroy(&options).await?, None)
            } else {
                (app.plan(&options).await?, None)
            };
            if json {
                let mut value = serde_json::to_value(&plan)?;
                if let Some(saved) = saved {
                    value["approval"] = Value::String(saved.digest().into());
                    value["effects"] = serde_json::to_value(saved.effects())?;
                }
                print_json(&value)?;
            } else {
                write_report(|out| {
                    write_plan(out, app.name(), &plan, color)?;
                    if let Some(saved) = saved {
                        writeln!(out, "Review SHA-256 {}", saved.digest())?;
                    }
                    Ok(())
                })?;
            }
            if check && !plan.is_noop() {
                return Ok(ExitCode::from(2));
            }
        }
        Command::Apply {
            file,
            expect,
            policy,
            proof,
            receipt,
            json,
        } => {
            let saved = read_saved(&file, app, &options)?;
            saved.expect(&expect)?;
            inspect::check(&saved, policy.as_deref(), proof, json)?;
            let recording = receipt.as_deref().map(Recording::new).transpose()?;
            let (deployment, record) = app.apply_saved(&saved, &expect, proof).await?;
            if let Some(recording) = recording {
                recording
                    .finish(&record)
                    .map_err(|e| e.context("deployment finished but the receipt was not saved"))?;
            }
            if json {
                print_json(&serde_json::to_value(&record)?)?;
            } else {
                write_report(|out| {
                    writeln!(
                        out,
                        "Applied {} approved operation(s) on {}",
                        record.effects.len(),
                        deployment.stage
                    )?;
                    if !record.previous.is_empty() {
                        writeln!(
                            out,
                            "{} already confirmed by this approval",
                            record.previous.len()
                        )?;
                    }
                    Ok(())
                })?;
                if let Some(outputs) = deployment.outputs.as_plain()
                    && outputs.as_object().is_some_and(|v| !v.is_empty())
                {
                    print_json(&outputs)?;
                }
            }
        }
        Command::Verify {
            file,
            expect,
            policy,
            receipt,
            proof,
            json,
        } => {
            let saved = match &file {
                Some(path) => read_saved(path, app, &options)?,
                None => app.save_plan(&options).await?.1,
            };
            if let Some(expected) = expect.as_ref() {
                saved.expect(expected)?;
            }
            let verdict = inspect::check(&saved, policy.as_deref(), proof, json)?;
            let (observed, previous) = if let Some(path) = &receipt {
                let receipt: Receipt = serde_json::from_slice(&std::fs::read(path)?)?;
                saved.verify_receipt(&receipt)?;
                if proof {
                    saved.prove_receipt_with(&receipt, crate::advice::rust)?;
                }
                (Some(receipt.effects.len()), Some(receipt.previous.len()))
            } else {
                if proof {
                    saved.prove_with(&saved.effects(), crate::advice::rust)?;
                }
                (None, None)
            };
            let stage = saved.document()?.stage;
            let operations = saved.effects();
            if json {
                print_json(&serde_json::json!({
                    "approval": saved.digest(), "effects": operations.len(),
                    "operations": operations, "changes": saved.changes(),
                    "partial": saved.is_partial(),
                    "observed": observed, "previous": previous,
                    "proof": proof, "policy": policy.is_some(), "pinned": expect.is_some(),
                    "policy_verdict": verdict,
                    "stack": app.name(), "stage": stage, "state": saved.state()
                }))?;
            } else {
                write_report(|out| {
                    if receipt.is_none() {
                        write!(out, "{}", saved.render_with(color, crate::advice::rust))?;
                    }
                    writeln!(
                        out,
                        "Verified {} approved operation(s) for {} in {}",
                        operations.len(),
                        app.name(),
                        stage
                    )?;
                    writeln!(out, "Review SHA-256 {}", saved.digest())?;
                    if proof {
                        writeln!(out, "Lean verified the effect policy")?;
                        if policy.is_some() {
                            writeln!(out, "Lean verified the permission allowlist")?;
                        }
                    }
                    if let (Some(count), Some(done)) = (observed, previous) {
                        writeln!(
                            out,
                            "{count} reported operation(s) within approval, {done} previously confirmed"
                        )?;
                    }
                    Ok(())
                })?;
            }
        }
        Command::Deploy {
            selection,
            yes,
            dry_run,
            json,
            adopt,
            force,
        } => {
            select(&mut options, selection);
            options.adopt = adopt;
            options.force = force;
            if dry_run {
                let plan = app.plan(&options).await?;
                if json {
                    print_json(&serde_json::to_value(&plan)?)?;
                } else {
                    write_report(|out| write_plan(out, app.name(), &plan, color))?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            if json {
                if !yes {
                    return Err(Error::invalid("deploy --json requires --yes or --dry-run"));
                }
                let result = app.deploy_with(&options, &Silent, &ApprovePlanned).await?;
                deployment_json(app, &options, result)?;
                return Ok(ExitCode::SUCCESS);
            }
            let terminal = Terminal {
                stack: app.name(),
                color,
                yes,
                question: "Proceed?",
                declined: AtomicBool::new(false),
            };
            let result = app.deploy_with(&options, &console, &terminal).await;
            let Some(deployment) = cancelled(&terminal, result)? else {
                return Ok(ExitCode::FAILURE);
            };
            let outputs = deployment.outputs.redacted();
            if outputs
                .as_object()
                .is_some_and(|outputs| !outputs.is_empty())
            {
                print_json(&outputs)?;
            }
        }
        Command::Drift { repair, json } => {
            let mut report = if repair {
                app.repair(&options).await?
            } else {
                app.drift(&options).await?
            };
            loop {
                if json {
                    print_json(&serde_json::to_value(&report)?)?;
                } else {
                    write_report(|out| {
                        for (id, status) in &report.resources {
                            writeln!(out, "{id}\t{status:?}")?;
                        }
                        Ok(())
                    })?;
                }
                if !repair
                    && !json
                    && report.exit_code() == 2
                    && std::io::stdin().is_terminal()
                    && ask("Restore deployed inputs?")
                {
                    report = app.repair(&options).await?;
                } else {
                    return Ok(ExitCode::from(report.exit_code()));
                }
            }
        }
        Command::Destroy { yes, json } => {
            if json {
                let result = app.destroy_with(&options, &Silent, &ApprovePlanned).await?;
                deployment_json(app, &options, result)?;
                return Ok(ExitCode::SUCCESS);
            }
            let terminal = Terminal {
                stack: app.name(),
                color,
                yes,
                question: "Delete these resources?",
                declined: AtomicBool::new(false),
            };
            let result = app.destroy_with(&options, &console, &terminal).await;
            if cancelled(&terminal, result)?.is_none() {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Outputs => match app.outputs(&options).await? {
            Some(outputs) => print_json(&serde_json::to_value(&outputs)?)?,
            None => {
                return Err(Error::msg(format!(
                    "stage {} has not been deployed",
                    app.stage(&options)?
                )));
            }
        },
        Command::Graph {
            selection,
            plan,
            json,
            dot,
        } => {
            select(&mut options, selection);
            inspect::graph(
                &inspect::load(app, &options, plan.as_deref()).await?,
                json,
                dot,
            )?
        }
        Command::Explain {
            id,
            field,
            plan,
            json,
        } => inspect::explain(
            &inspect::load(app, &options, plan.as_deref()).await?,
            &id,
            field,
            json,
        )?,
        Command::Permissions {
            selection,
            file,
            json,
            lean,
        } => {
            select(&mut options, selection);
            let graph = inspect::load(app, &options, file.as_deref()).await?;
            if lean {
                let module = graph.permissions().lean_module()?;
                write_report(|out| out.write_all(module.as_bytes()))?;
            } else {
                inspect::permissions(&graph, json)?;
            }
        }
        Command::Prove { file } => {
            let permissions = app.graph(&options).await?.permissions();
            let report = permissions.check_theorems_with(&file, crate::advice::rust)?;
            write_report(|out| {
                write!(out, "{report}")?;
                writeln!(
                    out,
                    "Checked {} for {}/{}",
                    file.display(),
                    permissions.stack,
                    permissions.stage
                )
            })?;
        }
        Command::Document { closed, out } => {
            let document = if closed {
                app.closed_document(&options).await?
            } else {
                app.document(&options).await?
            };
            match out {
                Some(path) => write_private(&path, &document.write())?,
                None => print_json(&document.write())?,
            }
        }
        Command::State { command } => match command.unwrap_or(StateCommand::Protection) {
            StateCommand::Digest { file } => {
                let digest = if let Some(file) = file {
                    let archive: crate::StateArchive =
                        serde_json::from_slice(&std::fs::read(file)?)?;
                    archive.check(app.name(), &app.stage(&options)?)?;
                    archive.digest()?
                } else {
                    eprintln!(
                        "Warning: a digest of the current store proves nothing about its history. Prefer state digest FILE on an independent, trusted export."
                    );
                    app.state_digest(&options).await?
                };
                write_stdout(|out| writeln!(out, "{digest}"))?;
            }
            StateCommand::Protect { digest, yes } => {
                let stage = app.stage(&options)?;
                if !yes
                    && !ask(&format!(
                        "Convert the snapshot of {stage} with digest {digest}? Continue only if the digest came from a trusted, never-protected copy. The next deploy will resend secrets."
                    ))
                {
                    return Ok(ExitCode::FAILURE);
                }
                app.protect_state(&options, &digest).await?;
            }
            StateCommand::Protection => {
                let info = app.state_protection(&options).await?;
                let metadata = match info {
                    Some((source, time)) => {
                        let wrapped_at = jiff::Timestamp::from_second(time.try_into()?)?;
                        serde_json::json!({"source":source,"wrapped_at":wrapped_at.to_string()})
                    }
                    None => Value::Null,
                };
                print_json(&metadata)?;
            }
            StateCommand::Rewrap {
                passphrase_env,
                yes,
            } => {
                let stage = app.stage(&options)?;
                if !yes
                    && !ask(&format!(
                        "Rewrap stage {stage}? Future deploys need the new source."
                    ))
                {
                    return Ok(ExitCode::FAILURE);
                }
                app.rewrap_configured(&options, passphrase_env).await?;
            }
            StateCommand::RotateKey { yes } => {
                let stage = app.stage(&options)?;
                if !yes
                    && !ask(&format!(
                        "Replace the data key and re-encrypt stage {stage}?"
                    ))
                {
                    return Ok(ExitCode::FAILURE);
                }
                app.rotate_state_key(&options).await?;
            }
            StateCommand::Backends => print_json(&serde_json::to_value(catalog.backends())?)?,
            StateCommand::Migrate { from, to, yes } => {
                let stage = app.stage(&options)?;
                let target = to.as_deref().unwrap_or("the stack's configured store");
                if !yes
                    && !ask(&format!(
                        "Move stage {stage} to {target} and remove its source state?"
                    ))
                {
                    return Ok(ExitCode::FAILURE);
                }
                let destination = match from {
                    Some(source) => app.use_backend(catalog.connect(&source).await?),
                    None => catalog.connect(target).await?,
                };
                app.migrate_state(&options, destination.as_ref()).await?;
            }
            StateCommand::Unlock { owner, yes } => {
                let stage = app.stage(&options)?;
                if !yes
                    && !ask(&format!(
                        "Confirm the process holding {stage} has stopped and release lock {owner}?"
                    ))
                {
                    return Ok(ExitCode::FAILURE);
                }
                app.unlock_state(&options, &owner).await?;
            }
            StateCommand::Delete { id, yes } => {
                if !app
                    .confirm_forget(&options, &id, |question| yes || ask(question))
                    .await?
                {
                    return Ok(ExitCode::FAILURE);
                }
            }
            StateCommand::Export => {
                let archive = serde_json::to_value(app.export_state(&options).await?)?;
                let text = serde_json::to_string_pretty(&archive)?;
                write_stdout(|out| writeln!(out, "{text}"))?;
            }
            StateCommand::Import { file, yes } => {
                let archive = serde_json::from_slice(&std::fs::read(file)?)?;
                if !yes && !ask("Trust this archive and restore its ownership records?") {
                    return Ok(ExitCode::FAILURE);
                }
                app.import_state(&options, &archive).await?;
            }
            StateCommand::List { selection, json } => {
                select(&mut options, selection);
                let rows = app.resources(&options).await?;
                if json {
                    print_json(&Value::Array(rows.into_iter().map(|row| serde_json::json!({
                        "id": row.id(), "kind": row.kind(), "status": row.status(),
                        "provider": row.current().provider(), "destination": row.current().destination(),
                        "protect": row.protect(), "on_removal": row.on_removal(), "retired": row.retired().len()
                    })).collect()))?;
                    return Ok(ExitCode::SUCCESS);
                }
                write_report(|out| {
                    for row in rows {
                        writeln!(out, "{}\t{}\t{:?}", row.id(), row.kind(), row.status())?;
                    }
                    Ok(())
                })?;
            }
            StateCommand::Show { id } => {
                let rows = app.resources(&options).await?;
                let row = rows
                    .iter()
                    .find(|row| row.id() == id)
                    .ok_or_else(|| Error::msg(format!("no resource named {id:?} in state")))?;
                print_json(&serde_json::to_value(row)?)?;
            }
            StateCommand::Stages { json } => {
                let stages = app.stages().await?;
                if json {
                    print_json(&serde_json::to_value(&stages)?)?;
                    return Ok(ExitCode::SUCCESS);
                }
                write_report(|out| {
                    for stage in stages {
                        writeln!(out, "{stage}")?;
                    }
                    Ok(())
                })?;
            }
        },
    }
    Ok(ExitCode::SUCCESS)
}

fn failure<'a>(
    kind: impl serde::Serialize,
    message: &str,
    context: impl IntoIterator<Item = &'a str>,
) {
    let error = serde_json::json!({"error": {
        "kind":kind,
        "message":message,
        "context":context.into_iter().collect::<Vec<_>>(),
    }});
    diagnostic(format_args!("{error}"));
}

/// Parse the command line and run it against `app`.
pub(crate) async fn run(app: &mut App) -> ExitCode {
    // Arguments after -- belong to the child command.
    let json = std::env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--json");
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) if !error.use_stderr() => {
            let _ = error.print();
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            if json {
                failure("usage", error.render().to_string().trim(), []);
            } else {
                let _ = error.print();
            }
            // Code 2 is reserved for a successful check that found changes.
            return ExitCode::FAILURE;
        }
    };
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    match execute(app, cli, color).await {
        Ok(code) => code,
        Err(error) if json => {
            failure(error.kind(), error.message(), error.contexts());
            ExitCode::FAILURE
        }
        Err(error) => {
            let paint = Paint {
                color: std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
            };
            for (index, line) in error.to_string().lines().enumerate() {
                if index == 0 {
                    diagnostic(format_args!("{} {line}", paint.red("error:")));
                } else {
                    diagnostic(format_args!("       {line}"));
                }
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plan_check_reports_output_only_resealing_until_applied() -> Result<()> {
        struct Token;
        impl crate::SecretSource for Token {
            const NAME: &'static str = "OUTPUT_TOKEN";
            fn read() -> Result<crate::Secret> {
                Ok(crate::Secret::new("output-only".into()))
            }
        }
        let state = crate::MemoryState::new();
        let opts = Options::stage("unit");
        let stack = || {
            crate::Stack::new("app")
                .state(state.clone())
                .provide_secret::<Token>()
        };
        let program = |_: crate::Scope| async {
            Ok(crate::outputs! { private: crate::Input::<crate::Secret>::named::<Token>() })
        };
        let plain = stack().program(program);
        plain.deploy(&opts).await?;
        let mut keyed = stack()
            .state_key(crate::Secret::new([2; 32]))
            .program(program);
        keyed
            .protect_state(&opts, &plain.state_digest(&opts).await?)
            .await?;
        let check = || Cli::parse_from(["app", "--stage", "unit", "plan", "--check"]);
        assert_eq!(
            execute(&mut keyed, check(), false).await?,
            ExitCode::from(2)
        );
        let (plan, saved) = keyed.save_plan(&opts).await?;
        assert!(plan.changes.is_empty());
        assert!(!plan.is_noop());
        for text in [plan.render(false), saved.render(false)] {
            assert!(
                text.contains("1 output(s) to reseal")
                    && text.contains("private")
                    && !text.contains("no changes"),
                "{text}"
            );
        }
        keyed.apply_saved(&saved, saved.digest(), false).await?;
        assert_eq!(
            execute(&mut keyed, check(), false).await?,
            ExitCode::SUCCESS
        );
        Ok(())
    }

    #[tokio::test]
    async fn state_commands_show_only_metadata_and_rotate_passphrases() -> Result<()> {
        const OLD: &str = "canary-original-passphrase";
        const NEW: &str = "canary-next-passphrase";
        const VAR: &str = "TEST_NEXT_STATE_PASSPHRASE";
        if std::env::var_os(VAR).is_none() {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "cli::tests::state_commands_show_only_metadata_and_rotate_passphrases",
                    "--nocapture",
                ])
                .env(VAR, NEW)
                .output()?;
            let stdout = String::from_utf8_lossy(&result.stdout);
            let stderr = String::from_utf8_lossy(&result.stderr);
            for text in [&stdout, &stderr] {
                for forbidden in [OLD, NEW, "payload", "ciphertext", "salt", "kdf"] {
                    assert!(!text.contains(forbidden));
                }
            }
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "{stdout} {stderr}"
            );
            assert!(stdout.contains(&crate::StateArchive::empty("app", "unit").digest()?));
            let archive: crate::StateArchive =
                serde_json::from_str(include_str!("../tests/fixtures/raw-337c41f.json"))?;
            assert!(stdout.contains(&archive.digest()?));
            let warning = "a digest of the current store proves nothing about its history";
            assert_eq!(stderr.matches(warning).count(), 1);
            assert!(!stdout.contains(warning));
            assert!(stdout.contains("passphrase") && stdout.contains("wrapped_at"));
            return Ok(());
        }
        struct Original;
        impl crate::SecretSource for Original {
            const NAME: &'static str = "original";
            fn read() -> Result<crate::Secret> {
                Ok(crate::Secret::new(OLD.into()))
            }
        }
        let state = crate::MemoryState::new();
        let opts = Options::stage("unit");
        let stack = || crate::Stack::new("app").state(state.clone());
        let digest = crate::StateArchive::empty("app", "unit").digest()?;
        let mut original = stack()
            .state_passphrase::<Original>()
            .program(|_| async { Ok(()) });
        execute(
            &mut original,
            Cli::parse_from(["app", "--stage", "unit", "state", "digest"]),
            false,
        )
        .await?;
        let mut offline = crate::Stack::new("vault")
            .program(|_| async { Err::<(), _>(Error::msg("ran the program")) });
        let file = |stage| {
            Cli::parse_from([
                "vault",
                "--stage",
                stage,
                "state",
                "digest",
                "tests/fixtures/raw-337c41f.json",
            ])
        };
        execute(&mut offline, file("unit"), false).await?;
        assert!(execute(&mut offline, file("wrong"), false).await.is_err());
        let help = Cli::try_parse_from(["app", "state", "digest", "--help"])
            .err()
            .unwrap()
            .to_string();
        assert!(help.contains("[FILE]") && help.contains("Trusted state export"));
        let protect = Cli::parse_from([
            "app", "state", "protect", "--stage", "unit", "--digest", &digest, "--yes",
        ]);
        assert!(
            Cli::try_parse_from(["app", "state", "protect", "--stage", "unit", "--yes"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["app", "state", "protect", "--digest", &digest, "--yes"]).is_err()
        );
        execute(&mut original, protect, false).await?;
        let before = original.export_state(&opts).await?;
        let kdf = &before.key.as_ref().unwrap().payload["kdf"];
        assert_eq!(kdf["algorithm"], "argon2id");
        assert_eq!(kdf["version"], 19);
        assert_eq!(kdf["memory_kib"], 65536);
        assert_eq!(kdf["passes"], 3);
        assert_eq!(kdf["lanes"], 4);
        assert_eq!(kdf["salt"].as_array().unwrap().len(), 16);
        let command = |args: &[&str]| {
            Cli::parse_from(
                ["app", "--stage", "unit", "state"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        let mut metadata = stack().program(|_| async { Ok(()) });
        execute(&mut metadata, command(&[]), false).await?;
        let (source, wrapped) = metadata.state_protection(&opts).await?.unwrap();
        assert_eq!(source, "passphrase");
        assert!(wrapped > 0);
        execute(
            &mut original,
            command(&["rewrap", "--yes", "--passphrase-env", VAR]),
            false,
        )
        .await?;
        assert!(original.plan(&opts).await.is_err());
        let mut next = stack()
            .state_passphrase_env(VAR)
            .program(|_| async { Ok(()) });
        let after = next.export_state(&opts).await?;
        assert_eq!(after.rows, before.rows);
        assert_ne!(before.key, after.key);
        assert_ne!(
            kdf["salt"],
            after.key.as_ref().unwrap().payload["kdf"]["salt"]
        );
        execute(&mut next, command(&["rotate-key", "--yes"]), false).await?;
        let rotated = next.export_state(&opts).await?;
        assert_ne!(rotated.key, after.key);
        for snapshot in [&before, &after, &rotated] {
            let shown = format!("{snapshot:?} {}", serde_json::to_string(snapshot)?);
            assert!(!shown.contains(OLD) && !shown.contains(NEW));
        }
        Ok(())
    }

    #[tokio::test]
    async fn yes_does_not_authorize_an_unplanned_replacement() {
        let terminal = Terminal {
            stack: "test",
            color: false,
            yes: true,
            question: "Proceed?",
            declined: AtomicBool::new(false),
        };
        let planned = spelter_engine::Change {
            lines: Vec::new(),
            after: Vec::new(),
            provider: Default::default(),
            destination: None,
            id: "Site".into(),
            kind: "Test.Site".into(),
            target: None,
            action: Action::Update,
            adopting: false,
            conditional: true,
            renamed_from: None,
            protect: None,
            on_removal: None,
            leftovers: 0,
            removals: vec![],
            props: vec![],
            grants: vec![],
            access: None,
        };
        let now = spelter_engine::Change {
            action: Action::Replace,
            conditional: false,
            ..planned.clone()
        };
        assert!(
            !terminal
                .amendment(Amendment {
                    planned: &planned,
                    now: &now
                })
                .await
        );
        assert!(!terminal.declined.load(Ordering::SeqCst));
        let says = |planned: &spelter_engine::Change, now: &spelter_engine::Change| {
            amended(&Amendment { planned, now })
        };
        assert_eq!(
            says(&planned, &now),
            "Site needs a replacement, and the plan showed an update. A value it depends on was not known until now."
        );
        let created = spelter_engine::Change {
            action: Action::Create,
            ..planned.clone()
        };
        let adopting = spelter_engine::Change {
            adopting: true,
            ..created.clone()
        };
        assert_eq!(
            says(&created, &adopting),
            "Site would take over an object that already exists, which the plan did not show."
        );
        let replaced = spelter_engine::Change {
            action: Action::Replace,
            ..planned.clone()
        };
        assert_eq!(
            says(&replaced, &replaced),
            "Site now needs deletion before replacement."
        );
        let adopted = spelter_engine::Change {
            action: Action::Adopt,
            adopting: true,
            ..planned.clone()
        };
        let replacing = spelter_engine::Change {
            action: Action::Replace,
            adopting: true,
            ..planned.clone()
        };
        assert_eq!(
            says(&adopted, &replacing),
            "Site needs a replacement, and the plan showed an adoption. A value it depends on was not known until now."
        );
    }

    #[test]
    fn dev_keeps_the_childs_flags_separate_from_the_parent() {
        let cli = Cli::try_parse_from([
            "app", "dev", "--stage", "pr_42", "--", "cargo", "test", "--", "--stage", "inside",
        ])
        .unwrap();
        assert_eq!(cli.stage.as_deref(), Some("pr_42"));
        let Command::Dev {
            function, command, ..
        } = cli.command
        else {
            panic!("expected dev")
        };
        assert!(function.is_none());
        assert_eq!(command, ["cargo", "test", "--", "--stage", "inside"]);
        assert!(Cli::try_parse_from(["app", "dev"]).is_ok());
        assert!(Cli::try_parse_from(["app", "dev", "--prepare", "Api"]).is_ok());
        for args in [
            &["app", "dev", "Api", "--", "cargo"][..],
            &["app", "dev", "--port", "80", "--", "cargo"],
            &["app", "dev", "--prepare", "--", "cargo"],
            &["app", "dev", "--prepare", "--port", "0"],
        ] {
            assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
        }
    }
}
