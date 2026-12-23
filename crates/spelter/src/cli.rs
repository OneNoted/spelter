mod inspect;
mod list;
mod logs;

use crate::{Receipt, SavedPlan};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{CommandFactory, Parser};
use futures::future::BoxFuture;
use serde_json::Value;
pub use spelter_cli::DEPLOYER;
use spelter_cli::{AuthCommand, Cli, Command, SelectionArgs, StateCommand};
use spelter_core::{Error, Result};
use spelter_engine::{
    Action, Amendment, ApprovePlanned, Approver, Event, More, Paint, Plan, Reporter, Silent,
    wording,
};

use crate::stack::{App, Options};

fn select(options: &mut Options, selection: SelectionArgs) {
    options.include = selection.include;
    options.exclude = selection.exclude;
}

struct Console {
    paint: Paint,
    told: Mutex<Vec<String>>,
}

impl Reporter for Console {
    fn event(&self, event: Event<'_>) {
        if let Err(error) = write_report(|out| self.render(out, event)) {
            diagnostic(format_args!("Could not show deployment progress. {error}"));
        }
    }
}

impl Console {
    fn tell(&self) -> Result<()> {
        let told = std::mem::take(&mut *self.told.lock().unwrap());
        write_report(|out| told.iter().try_for_each(|line| writeln!(out, "{line}")))
    }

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
                tells,
            } => {
                if action == Action::Noop {
                    return Ok(());
                }
                if let Some(tells) = tells {
                    self.told.lock().unwrap().push(tells.to_owned());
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

fn ask(question: &str) -> bool {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        diagnostic(format_args!(
            "{question} There is no terminal to ask on. Pass --yes to go ahead without asking."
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

struct Terminal<'a> {
    stack: &'a str,
    color: bool,
    yes: bool,
    json: bool,
    question: &'static str,
    declined: AtomicBool,
}

impl Approver for Terminal<'_> {
    fn plan<'a>(&'a self, plan: &'a Plan) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if self.json {
                if plan.first_key {
                    eprintln!("{}", Plan::FIRST_KEY);
                }
                return self.yes;
            }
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
            if self.json
                || !display_plan(|out| {
                    writeln!(out, "\n{}\n", amended(&amendment))?;
                    writeln!(
                        out,
                        "{}",
                        amendment.now.render_with(self.color, crate::advice::rust)
                    )
                })
            {
                return false;
            }
            if self.yes {
                return false;
            }
            let approved = ask("Go on?");
            self.declined.store(!approved, Ordering::SeqCst);
            approved
        })
    }
}

fn cancelled<T>(terminal: &Terminal<'_>, result: Result<T>) -> Result<Option<T>> {
    match result {
        Err(_) if terminal.declined.load(Ordering::SeqCst) => {
            write_report(|out| writeln!(out, "Cancelled. Nothing more was changed."))?;
            Ok(None)
        }
        other => other.map(Some),
    }
}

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
    if let Some(stage) = &options.stage
        && stage != &document.stage
    {
        return Err(Error::invalid(format!(
            "saved plan is for {}/{}. You selected {}/{stage}. Review that stage with cargo spelter plan --stage {stage}",
            document.stack,
            document.stage,
            app.name()
        )));
    }
    if document.stack != app.name()
        || (options.local && document.resources.iter().any(|r| !r.provider.local))
    {
        return Err(Error::invalid(
            "saved plan does not match this stack or mode",
        ));
    }
    Ok(saved)
}

fn diagnostic(message: std::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{message}");
}

fn amended(amendment: &Amendment<'_>) -> String {
    let id = &amendment.now.id;
    match amendment.more {
        More::Adopts => format!(
            "{id} would take over an object that already exists, which the plan did not show."
        ),
        More::DeletesFirst => format!("{id} now needs deletion before replacement."),
        More::Action => format!(
            "{id} needs {}, and the plan showed {}. A value it depends on was not known until now.",
            wording(amendment.now.action),
            wording(amendment.planned.action),
        ),
        More::Inputs => format!(
            "{id} would be given other values than the plan showed. A value it depends on turned out different."
        ),
        More::Target => {
            format!("{id} would now be written to another target than the plan showed.")
        }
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
                    command: Some(StateCommand::Backends)
                }
        )
    {
        app.use_backend(catalog.connect(name).await?);
    }
    let console = Console {
        paint: Paint { color },
        told: Mutex::default(),
    };
    let mut options = Options {
        stage: cli.stage,
        local: cli.local,
        ..Options::default()
    };
    let terminal = |yes, json, question| Terminal {
        stack: app.name(),
        color,
        yes,
        json,
        question,
        declined: AtomicBool::new(false),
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
            let reporter: &dyn Reporter = if json { &Silent } else { &console };
            let applied = app.apply_saved_with(&saved, &expect, proof, reporter).await;
            if applied.is_err() {
                let _ = console.tell();
            }
            let (deployment, record) = applied?;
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
                console.tell()?;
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
            let terminal = terminal(yes, json, "Proceed?");
            if json && !yes {
                return Err(Error::invalid("deploy --json requires --yes or --dry-run"));
            }
            let reporter: &dyn Reporter = if json { &Silent } else { &console };
            let interrupt = tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    let message = "Deploy stopped. Repeat the same deploy command to finish.";
                    if json {
                        failure("interrupted", message, []);
                    } else {
                        diagnostic(format_args!("{message}"));
                    }
                    std::process::exit(130);
                }
            });
            let result = app.deploy_with(&options, reporter, &terminal).await;
            interrupt.abort();
            if result.is_err() {
                let _ = console.tell();
            }
            let Some(deployment) = cancelled(&terminal, result)? else {
                return Ok(ExitCode::FAILURE);
            };
            if json {
                deployment_json(app, &options, deployment)?;
                return Ok(ExitCode::SUCCESS);
            }
            let outputs = deployment.outputs.redacted();
            if outputs
                .as_object()
                .is_some_and(|outputs| !outputs.is_empty())
            {
                print_json(&outputs)?;
            }
            console.tell()?;
        }
        Command::Drift { repair, json } => {
            let restore = async || {
                let terminal = terminal(repair, json, "Restore these?");
                let reporter: &dyn Reporter = if json { &Silent } else { &console };
                let result = app.repair_with(&options, reporter, &terminal).await;
                cancelled(&terminal, result)
            };
            let mut report = match repair {
                true => restore()
                    .await?
                    .ok_or_else(|| Error::msg("nothing was restored"))?,
                false => app.drift(&options).await?,
            };
            let mut asks = !repair && !json && std::io::stdin().is_terminal();
            loop {
                if json {
                    print_json(&serde_json::to_value(&report)?)?;
                } else {
                    write_report(|out| {
                        for (id, status) in &report.resources {
                            writeln!(out, "{id}\t{status:?}")?;
                        }
                        for (id, sentence) in report.sentences() {
                            writeln!(out, "! {id}: {sentence}")?;
                        }
                        Ok(())
                    })?;
                }
                let stopped = |drift: &crate::Drift| *drift == crate::Drift::Interrupted;
                asks &= report.repairs() && !report.resources.values().any(stopped);
                if std::mem::take(&mut asks)
                    && let Some(repaired) = restore().await?
                {
                    report = repaired;
                } else {
                    return Ok(ExitCode::from(report.exit_code()));
                }
            }
        }
        Command::Destroy { yes, json } => {
            let stage = app.stage(&options)?;
            if !app.stages().await?.contains(&stage) {
                return Err(Error::invalid(format!(
                    "stage {stage} has no state. Run cargo spelter state stages"
                )));
            }
            if json {
                let result = app.destroy_with(&options, &Silent, &ApprovePlanned).await?;
                deployment_json(app, &options, result)?;
                return Ok(ExitCode::SUCCESS);
            }
            let terminal = terminal(yes, json, "Delete these resources?");
            let result = app.destroy_with(&options, &console, &terminal).await;
            if cancelled(&terminal, result)?.is_none() {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Outputs => match app.outputs(&options).await? {
            Some(outputs) => print_json(&serde_json::to_value(&outputs)?)?,
            None => {
                return Err(Error::msg(format!(
                    "stage {} has no recorded outputs. Run cargo spelter state stages",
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
                let backend = to.map_or_else(String::new, |name| format!(" --backend {name}"));
                write_report(|out| {
                    writeln!(
                        out,
                        "Migration complete for {}/{stage}. Run cargo spelter{backend} plan --stage {stage}",
                        app.name()
                    )
                })?;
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
                    .confirm_forget(&options, &id, |question| {
                        if yes {
                            diagnostic(format_args!("{question}"));
                            true
                        } else {
                            ask(question)
                        }
                    })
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

pub(crate) async fn run(app: &mut App) -> ExitCode {
    let json = spelter_cli::machine_output();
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
            assert!(stdout.contains("passphrase") && stdout.contains("wrapped_at"));
            assert!(stdout.contains(Plan::FIRST_KEY), "{stdout}");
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
        let mut original = stack()
            .state_passphrase::<Original>()
            .program(|_| async { Ok(()) });
        stack()
            .program(|cx| async move {
                cx.action("Once", 0, |n: i32| async move { Ok(n) });
                Ok(())
            })
            .deploy(&opts)
            .await?;
        let deploy = Cli::parse_from(["app", "deploy", "--stage", "unit", "--yes"]);
        let _ = execute(&mut original, deploy, false).await?;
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
        let _ = execute(&mut metadata, command(&[]), false).await?;
        let (source, wrapped) = metadata.state_protection(&opts).await?.unwrap();
        assert_eq!(source, "passphrase");
        assert!(wrapped > 0);
        let _ = execute(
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
        let _ = execute(&mut next, command(&["rotate-key", "--yes"]), false).await?;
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
            json: false,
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
                    now: &now,
                    more: More::Action,
                })
                .await
        );
        assert!(!terminal.declined.load(Ordering::SeqCst));
        let says = |planned, now, more| amended(&Amendment { planned, now, more });
        assert_eq!(
            says(&planned, &now, More::Action),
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
            says(&created, &adopting, More::Adopts),
            "Site would take over an object that already exists, which the plan did not show."
        );
        let replaced = spelter_engine::Change {
            action: Action::Replace,
            ..planned.clone()
        };
        assert_eq!(
            says(&replaced, &replaced, More::DeletesFirst),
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
            says(&adopted, &replacing, More::Action),
            "Site needs a replacement, and the plan showed an adoption. A value it depends on was not known until now."
        );
        assert_eq!(
            says(&planned, &planned, More::Inputs),
            "Site would be given other values than the plan showed. A value it depends on turned out different."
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
