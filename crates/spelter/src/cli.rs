//! The command line every spelter program has.

use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{Parser, Subcommand};
use futures::future::BoxFuture;
use serde_json::Value;
use spelter_core::{Error, Result};
use spelter_engine::{Action, Amendment, Approver, Event, Paint, Plan, Reporter, wording};

use crate::stack::{App, Options};

/// Text that only a binary with the command line in it contains.
///
/// A function's code is built without the deployer. The build that makes
/// it looks for this text in what it built, and refuses a binary that has
/// it: the flag that leaves the deployer out did not reach the compiler.
pub const DEPLOYER: &str = "spelter: this binary can plan and deploy its stack";

#[derive(Parser)]
#[command(
    about = "Deploy this stack with spelter",
    after_help = DEPLOYER,
    disable_help_subcommand = true
)]
struct Cli {
    /// The stage to target. Defaults to $SPELTER_STAGE, then dev_$USER for dev or --local, otherwise live_$USER.
    #[arg(long, global = true, value_name = "NAME")]
    stage: Option<String>,

    /// Default declarations to local providers and use dev_$USER as the fallback stage.
    #[arg(long, global = true)]
    local: bool,

    /// Select a linked state store for this invocation.
    #[arg(long, global = true, value_name = "NAME")]
    backend: Option<String>,

    /// Select a provider profile for this invocation.
    #[arg(long, global = true, value_name = "NAME")]
    profile: Option<String>,

    /// Read stage and secret values from this file instead of .env.
    #[arg(long, global = true, value_name = "FILE")]
    env_file: Option<std::path::PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build artifacts without accessing state or provider credentials.
    Build {
        /// Save a portable release in a new directory.
        #[arg(long, value_name = "DIRECTORY")]
        out: Option<std::path::PathBuf>,
    },
    /// Run the stack or a command with local provider services.
    Dev {
        /// Serve this function on the chosen port. Defaults to the first public HTTP function.
        function: Option<String>,
        /// Choose a service when more than one provider supports dev.
        #[arg(long)]
        provider: Option<String>,
        /// Build local Worker configurations and print their paths as JSON.
        #[arg(long, conflicts_with_all = ["command", "port"])]
        prepare: bool,
        /// Loopback port for HTTP, or 0 to choose a free port.
        #[arg(long, conflicts_with = "command")]
        port: Option<u16>,
        /// Run this command in the local environment, for example -- cargo test.
        #[arg(last = true, num_args=1.., conflicts_with = "function")]
        command: Vec<std::ffi::OsString>,
    },
    /// Show linked resource types, commands and state stores as JSON.
    Providers,
    /// Run a linked provider command without evaluating the stack.
    Provider {
        provider: String,
        command: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List visible objects of this resource type, including unmanaged objects.
    List { kind: String },
    /// Show the plan, ask for approval, then do what it shows.
    Deploy {
        /// Approve the displayed plan. Stop if a resource later needs a larger change.
        #[arg(long, short)]
        yes: bool,
        /// Show the plan and stop.
        #[arg(long)]
        dry_run: bool,
        /// Take over resources that exist but were not created by this stack.
        #[arg(long)]
        adopt: bool,
        /// Rerun deploy actions even when their inputs have not changed.
        #[arg(long)]
        force: bool,
    },
    /// Show what a deploy would change.
    Plan {
        /// Print a machine-readable plan, with secrets redacted.
        #[arg(long)]
        json: bool,
        /// Include unchanged actions in the planned runs.
        #[arg(long)]
        force: bool,
        /// Plan adoption of existing objects.
        #[arg(long)]
        adopt: bool,
    },
    /// Check for changes outside Spelter using last deployed state.
    Drift {
        /// Restore missing or changed objects from deployed inputs.
        #[arg(long, visible_alias = "yes", short = 'y')]
        repair: bool,
        /// Print a machine-readable report.
        #[arg(long)]
        json: bool,
    },
    /// Delete every resource of the stage.
    Destroy {
        /// Delete without asking.
        #[arg(long, short)]
        yes: bool,
    },
    /// Print the outputs of the last deploy as JSON.
    Outputs,
    /// Print the stack document: what this program declares, as data.
    Document,
    /// Inspect what spelter has recorded.
    State {
        #[command(subcommand)]
        command: StateCommand,
    },
}

#[derive(Subcommand)]
enum StateCommand {
    /// List linked state stores without opening them.
    Backends,
    /// Transfer this stage to another backend after verifying its contents.
    Migrate {
        /// Move from this backend into the store configured by the stack.
        #[arg(long, required_unless_present = "to", conflicts_with_all = ["to","backend"])]
        from: Option<String>,
        /// Move the current store's state into this backend.
        #[arg(long, required_unless_present = "from")]
        to: Option<String>,
        #[arg(long, short)]
        yes: bool,
    },
    /// Release a remote stage lock after confirming its owner stopped.
    Unlock {
        /// The exact lock ID reported by the backend.
        owner: String,
        #[arg(long, short)]
        yes: bool,
    },
    /// Forget a resource in state and leave the cloud object in place.
    #[command(visible_alias = "rm")]
    Delete {
        id: String,
        #[arg(long, short)]
        yes: bool,
    },
    /// Print a portable stage snapshot as JSON.
    Export,
    /// Restore a trusted snapshot into an empty stage with the same name.
    Import {
        file: std::path::PathBuf,
        #[arg(long, short)]
        yes: bool,
    },
    /// List the resources of the stage.
    #[command(visible_alias = "ls")]
    List,
    /// Print one resource's record as JSON.
    #[command(visible_aliases = ["read","cat"])]
    Show {
        /// The ID of the resource.
        id: String,
    },
    /// List the stages that have state.
    Stages,
}

/// Prints progress lines to the terminal.
struct Console {
    paint: Paint,
}

impl Reporter for Console {
    fn event(&self, event: Event<'_>) {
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
                    return;
                }
                let mark = match action {
                    Action::Delete | Action::Forget => paint.red("✗"),
                    _ => paint.green("✓"),
                };
                println!(
                    "{mark} {} {} {}",
                    label(id, kind),
                    paint.action(action, action.done()),
                    paint.dim(&format!("{:.1}s", elapsed.as_secs_f64())),
                );
            }
            Event::Waiting { id, reason } => {
                println!(
                    "{} {} {}",
                    paint.dim("…"),
                    paint.bold(id),
                    paint.dim(&format!("waiting: {reason}"))
                );
            }
            Event::Failed { id, kind, error } => {
                println!(
                    "{} {} {}",
                    paint.red("!"),
                    label(id, kind),
                    paint.red("failed")
                );
                for line in error.lines() {
                    println!("    {line}");
                }
            }
            Event::Skipped { id, kind, because } => {
                println!(
                    "{} {} {}",
                    paint.dim("○"),
                    label(id, kind),
                    paint.dim(&format!("skipped: {because} did not deploy")),
                );
            }
        }
    }
}

/// Ask a yes-or-no question. Without a terminal there is nobody to ask, so
/// the answer is no and the reason is printed.
fn ask(question: &str) -> bool {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!("There is no terminal to ask on; pass --yes to go ahead without asking.");
        return false;
    }
    print!("{question} [y/N] ");
    if std::io::stdout().flush().is_err() {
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
            print_plan(self.stack, plan, self.color);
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
            println!(
                "\n{} needs {}, and the plan showed {}. A value it depends on was not known until now.\n",
                amendment.now.id,
                wording(amendment.now.action),
                wording(amendment.planned.action),
            );
            print!("{}", amendment.now.render(self.color));
            println!();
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

fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn print_plan(stack: &str, plan: &Plan, color: bool) {
    let paint = Paint { color };
    println!(
        "{} {}",
        paint.bold(stack),
        paint.dim(&format!("stage {}", plan.stage))
    );
    print!("{}", plan.render(color));
    println!();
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
                | Command::Provider { .. }
                | Command::List { .. }
                | Command::Build { .. }
                | Command::Document
                | Command::State {
                    command: StateCommand::Backends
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
            println!("Cancelled. Nothing more was changed.");
            Ok(None)
        }
        other => other.map(Some),
    };
    match cli.command {
        Command::Build { out } => app.build(&options, out.as_deref())?,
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
        Command::Provider {
            provider,
            command,
            args,
        } => {
            print_json(&catalog.invoke(&provider, &command, args).await?)?;
        }
        Command::List { kind } => print_json(&Value::Array(app.list_kind(&kind, &options).await?))?,
        Command::Plan { json, force, adopt } => {
            options.force = force;
            options.adopt = adopt;
            let plan = app.plan(&options).await?;
            if json {
                print_json(&serde_json::to_value(&plan)?)?;
            } else {
                print_plan(app.name(), &plan, color);
            }
        }
        Command::Deploy {
            yes,
            dry_run,
            adopt,
            force,
        } => {
            options.adopt = adopt;
            options.force = force;
            if dry_run {
                let plan = app.plan(&options).await?;
                print_plan(app.name(), &plan, color);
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
                    for (id, status) in &report.resources {
                        println!("{id}\t{status:?}");
                    }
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
        Command::Destroy { yes } => {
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
        Command::Document => print_json(&app.document(&options).await?.write())?,
        Command::State { command } => match command {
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
                let stage = app.stage(&options)?;
                if !yes
                    && !ask(&format!(
                        "Forget {id} in stage {stage} without deleting the cloud object?"
                    ))
                {
                    return Ok(ExitCode::FAILURE);
                }
                app.forget_state(&options, &id).await?;
            }
            StateCommand::Export => {
                print_json(&serde_json::to_value(app.export_state(&options).await?)?)?
            }
            StateCommand::Import { file, yes } => {
                let archive = serde_json::from_slice(&std::fs::read(file)?)?;
                if !yes && !ask("Trust this archive and restore its ownership records?") {
                    return Ok(ExitCode::FAILURE);
                }
                app.import_state(&options, &archive).await?;
            }
            StateCommand::List => {
                for row in app.resources(&options).await? {
                    println!("{}\t{}\t{:?}", row.id, row.kind, row.status);
                }
            }
            StateCommand::Show { id } => {
                let rows = app.resources(&options).await?;
                let row = rows
                    .iter()
                    .find(|row| row.id == id)
                    .ok_or_else(|| Error::msg(format!("no resource named {id:?} in state")))?;
                print_json(&serde_json::to_value(row)?)?;
            }
            StateCommand::Stages => {
                for stage in app.stages().await? {
                    println!("{stage}");
                }
            }
        },
    }
    Ok(ExitCode::SUCCESS)
}

/// Parse the command line and run it against `app`.
pub(crate) async fn run(app: &mut App) -> ExitCode {
    let cli = Cli::parse();
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    match execute(app, cli, color).await {
        Ok(code) => code,
        Err(error) => {
            let paint = Paint {
                color: std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
            };
            for (index, line) in error.to_string().lines().enumerate() {
                if index == 0 {
                    eprintln!("{} {line}", paint.red("error:"));
                } else {
                    eprintln!("       {line}");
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
    async fn yes_does_not_authorize_an_unplanned_replacement() {
        let terminal = Terminal {
            stack: "test",
            color: false,
            yes: true,
            question: "Proceed?",
            declined: AtomicBool::new(false),
        };
        let planned = spelter_engine::Change {
            id: "Site".into(),
            kind: "Test.Site".into(),
            target: None,
            action: Action::Update,
            conditional: true,
            renamed_from: None,
            leftovers: 0,
            props: vec![],
            grants: vec![],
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
