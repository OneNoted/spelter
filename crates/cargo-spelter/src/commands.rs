//! Parse launcher commands here. Only the application's own SDK parses an
//! executable stack command, even when it uses a different Spelter version.
use std::io::{self, Write};
use std::{ffi::OsString, process::ExitCode};

use clap::{CommandFactory, Parser, Subcommand};

use crate::{doctor, scaffold};

#[derive(Parser)]
#[command(bin_name = "cargo spelter", disable_help_subcommand = true)]
enum Tool {
    /// Type-check the stack, and its Worker build when it declares Workers, without running it.
    Check {
        /// Also check the WebAssembly build of a stack that does not depend on spelter-cloudflare.
        #[arg(long)]
        worker: bool,
        /// Print checked targets as JSON and compiler diagnostics on stderr.
        #[arg(long)]
        json: bool,
    },
    /// Check local tools without building a project or contacting a provider.
    Doctor {
        target: Option<doctor::Target>,
        #[arg(long)]
        json: bool,
    },
    /// Create an independent Cargo project.
    New {
        #[command(subcommand)]
        template: scaffold::Template,
    },
    /// Build and run tests/conformance.rs. A run with zero passing tests fails.
    TestProvider(scaffold::TestProvider),
}

fn report(error: clap::Error) -> io::Result<Option<ExitCode>> {
    if !error.use_stderr() {
        error.print()?;
        return Ok(Some(ExitCode::SUCCESS));
    }
    if super::machine_output() {
        return Err(io::Error::other(
            error.render().to_string().trim().to_owned(),
        ));
    }
    error.print()?;
    Ok(Some(ExitCode::FAILURE))
}

pub fn dispatch(args: &[OsString]) -> io::Result<Option<ExitCode>> {
    let argv = std::iter::once(OsString::from("cargo spelter")).chain(args.iter().cloned());
    if args
        .first()
        .and_then(|a| a.to_str())
        .is_some_and(Tool::has_subcommand)
    {
        let result = match Tool::try_parse_from(argv) {
            Ok(Tool::Check { worker, json }) => super::check(worker, json)?,
            Ok(Tool::Doctor { target, json }) => doctor::run(target, json)?,
            Ok(Tool::New { template }) => scaffold::new(template)?,
            Ok(Tool::TestProvider(test)) => scaffold::test(test)?,
            Err(error) => return report(error),
        };
        return Ok(Some(result));
    }

    // Avoid even constructing the parser during normal builds. A flag
    // following -- is for the child process, never the launcher.
    let discovery = args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "commands" || a == "--help" || a == "-h");
    if !discovery && !args.is_empty() {
        return Ok(None);
    }
    let mut cli = Tool::augment_subcommands(spelter_cli::Cli::command())
        .bin_name("cargo spelter")
        .about("Manage a Rust infrastructure stack")
        .version(env!("CARGO_PKG_VERSION"))
        .after_help("Help describes the installed Spelter SDK. Stack commands run your project's own binary.\nStart a project with cargo spelter new worker my-app --ai.");
    if args.is_empty() {
        cli.print_help()?;
        return Ok(Some(ExitCode::SUCCESS));
    }
    match cli.try_get_matches_from_mut(argv) {
        Ok(matches) if matches.subcommand_name() == Some("commands") => {
            let mut catalog = spelter_cli::describe(cli);
            catalog["sdk_version"] = env!("CARGO_PKG_VERSION").into();
            if let Some(entries) = catalog["commands"].as_object_mut() {
                for (name, entry) in entries {
                    if Tool::has_subcommand(name) {
                        entry["launcher"] = true.into();
                    }
                }
            }
            if let Err(error) = writeln!(io::stdout().lock(), "{catalog:#}")
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
            Ok(Some(ExitCode::SUCCESS))
        }
        Err(error) if !error.use_stderr() || args.first().is_some_and(|a| a == "commands") => {
            report(error)
        }
        _ => Ok(None),
    }
}
