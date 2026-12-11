//! The command line every spelter program has.

use std::io::{IsTerminal, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde_json::Value;

use crate::engine::{Event, Reporter};
use crate::error::{Error, Result};
use crate::output::redact;
use crate::plan::{Action, Paint, Plan};
use crate::provider::ProviderSet;
use crate::stack::{App, Options};

#[derive(Parser)]
#[command(
    about = "Deploy this stack with spelter",
    disable_help_subcommand = true
)]
struct Cli {
    /// The stage to target. Defaults to $SPELTER_STAGE, then dev_$USER.
    #[arg(long, global = true, value_name = "NAME")]
    stage: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show the plan, ask for approval, then apply it.
    Deploy {
        /// Apply without asking.
        #[arg(long, short)]
        yes: bool,
        /// Show the plan and stop.
        #[arg(long)]
        dry_run: bool,
        /// Take over resources that exist but were not created by this stack.
        #[arg(long)]
        adopt: bool,
    },
    /// Show what a deploy would change.
    Plan,
    /// Delete every resource of the stage.
    Destroy {
        /// Delete without asking.
        #[arg(long, short)]
        yes: bool,
    },
    /// Print the outputs of the last deploy as JSON.
    Outputs,
    /// Inspect what spelter has recorded.
    State {
        #[command(subcommand)]
        command: StateCommand,
    },
}

#[derive(Subcommand)]
enum StateCommand {
    /// List the resources of the stage.
    List,
    /// Print one resource's record as JSON.
    Show {
        /// The fully qualified name of the resource.
        fqn: String,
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
        let label = |fqn: &str, resource_type: &str| {
            format!(
                "{} {}",
                paint.bold(fqn),
                paint.dim(&format!("({resource_type})"))
            )
        };
        match event {
            Event::Started { .. } => {}
            Event::Finished {
                fqn,
                resource_type,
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
                    label(fqn, resource_type),
                    paint.action(action, action.done()),
                    paint.dim(&format!("{:.1}s", elapsed.as_secs_f64())),
                );
            }
            Event::Failed {
                fqn,
                resource_type,
                error,
            } => {
                println!(
                    "{} {} {}",
                    paint.red("!"),
                    label(fqn, resource_type),
                    paint.red("failed")
                );
                for line in error.lines() {
                    println!("    {line}");
                }
            }
            Event::Skipped {
                fqn,
                resource_type,
                because,
            } => {
                println!(
                    "{} {} {}",
                    paint.dim("○"),
                    label(fqn, resource_type),
                    paint.dim(&format!("skipped: {because} did not deploy")),
                );
            }
        }
    }
}

/// Ask for approval. Without a terminal there is nobody to ask, so the
/// caller must have passed `--yes`.
fn approve(question: &str, yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(Error::msg(
            "cannot approve this operation without terminal input; pass --yes to continue",
        ));
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&redact(value))?);
    Ok(())
}

fn print_plan<P: ProviderSet>(app: &App<P>, plan: &Plan, color: bool) {
    let paint = Paint { color };
    println!(
        "{} {}",
        paint.bold(app.name()),
        paint.dim(&format!("stage {}", plan.stage))
    );
    print!("{}", plan.render(color));
    println!();
}

async fn execute<P: ProviderSet>(app: &App<P>, cli: Cli, color: bool) -> Result<ExitCode> {
    let console = Console {
        paint: Paint { color },
    };
    let mut options = Options {
        stage: cli.stage,
        adopt: false,
    };
    match cli.command {
        Command::Plan => {
            let plan = app.plan(&options).await?;
            print_plan(app, &plan, color);
        }
        Command::Deploy {
            yes,
            dry_run,
            adopt,
        } => {
            options.adopt = adopt;
            let plan = app.plan(&options).await?;
            print_plan(app, &plan, color);
            if dry_run {
                return Ok(ExitCode::SUCCESS);
            }
            if !plan.is_noop() && !approve("Proceed?", yes)? {
                println!("Cancelled. Nothing was changed.");
                return Ok(ExitCode::FAILURE);
            }
            let deployment = app.deploy_with(&options, &console).await?;
            if !deployment.outputs.is_null() {
                print_json(&deployment.outputs)?;
            }
        }
        Command::Destroy { yes } => {
            let plan = app.plan_destroy(&options).await?;
            print_plan(app, &plan, color);
            if plan.changes.is_empty() {
                return Ok(ExitCode::SUCCESS);
            }
            if !approve("Delete these resources?", yes)? {
                println!("Cancelled. Nothing was changed.");
                return Ok(ExitCode::FAILURE);
            }
            app.destroy_with(&options, &console).await?;
        }
        Command::Outputs => match app.outputs(&options).await? {
            Some(outputs) => print_json(&outputs)?,
            None => {
                return Err(Error::msg(format!(
                    "stage {} has not been deployed",
                    app.stage(&options)?
                )));
            }
        },
        Command::State { command } => match command {
            StateCommand::List => {
                for resource in app.resources(&options).await? {
                    println!(
                        "{}\t{}\t{:?}",
                        resource.fqn, resource.resource_type, resource.status
                    );
                }
            }
            StateCommand::Show { fqn } => {
                let resources = app.resources(&options).await?;
                let resource = resources
                    .iter()
                    .find(|resource| resource.fqn == fqn)
                    .ok_or_else(|| Error::msg(format!("no resource named {fqn:?} in state")))?;
                print_json(&serde_json::to_value(resource)?)?;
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
pub(crate) async fn run<P: ProviderSet>(app: &App<P>) -> ExitCode {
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
