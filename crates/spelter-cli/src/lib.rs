//! The application and cargo-spelter share one parser and command catalog.
//! This crate has no engine or provider dependencies, so the launcher can
//! answer help and discovery requests even when the application cannot build.
use std::path::PathBuf;

use clap::{Parser, Subcommand};

mod catalog;
mod list;
mod logs;

pub use catalog::describe;
pub use list::ListArgs;
pub use logs::LogArgs;

/// The function builder rejects binaries that still contain this CLI marker.
pub const DEPLOYER: &str = "spelter: this binary can plan and deploy its stack";

#[derive(Parser)]
#[command(
    about = "Deploy this stack with spelter",
    after_help = DEPLOYER,
    disable_help_subcommand = true
)]
pub struct Cli {
    /// The stage to target. Defaults to $SPELTER_STAGE, then dev_$USER for dev or --local, otherwise live_$USER.
    #[arg(long, global = true, value_name = "NAME")]
    pub stage: Option<String>,

    /// Default declarations to local providers and use dev_$USER as the fallback stage.
    #[arg(long, global = true)]
    pub local: bool,

    /// Select a linked state store for this invocation.
    #[arg(long, global = true, value_name = "NAME")]
    pub backend: Option<String>,

    /// Select a provider profile for this invocation.
    #[arg(long, global = true, value_name = "NAME")]
    pub profile: Option<String>,

    /// Read stage and secret values from this file instead of .env.
    #[arg(long, global = true, value_name = "FILE")]
    pub env_file: Option<std::path::PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Verify the default client's identity for this provider and profile.
    Status { provider: String },
    /// List the names of local profiles and the explicit selector, if any.
    Profiles { provider: String },
    /// Start the provider's native login. Only the native tool stores credentials.
    Login {
        provider: String,
        /// Explicit permissions to request, for example --scope account:read.
        #[arg(long = "scope", value_name = "SCOPE")]
        scopes: Vec<String>,
    },
}

#[derive(clap::Args)]
pub struct SelectionArgs {
    /// Select a path, unique name or glob. Plans and declarations include dependencies.
    #[arg(long, value_name = "PATTERN")]
    pub include: Vec<String>,
    /// Exclude matches. A required dependency cannot be excluded. Repeatable.
    #[arg(long, value_name = "PATTERN")]
    pub exclude: Vec<String>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Build artifacts without accessing state or provider credentials.
    Build {
        /// Save a portable release in a new directory.
        #[arg(long, value_name = "DIRECTORY")]
        out: Option<std::path::PathBuf>,
    },
    /// Run the stack or a command with local provider services.
    Dev {
        /// Select a Lambda, Worker or Kubernetes Service by name.
        #[arg(value_name = "NAME")]
        function: Option<String>,
        /// Choose a service when more than one provider supports dev.
        #[arg(long)]
        provider: Option<String>,
        /// Prepare local configuration without starting the development server.
        #[arg(long, conflicts_with_all = ["command", "port"])]
        prepare: bool,
        /// Loopback port for HTTP, or 0 to choose a free port.
        #[arg(long, conflicts_with = "command")]
        port: Option<u16>,
        /// Run this command in the local environment, for example -- cargo test.
        #[arg(last = true, num_args=1.., conflicts_with = "function")]
        command: Vec<std::ffi::OsString>,
    },
    /// Inspect or sign in with a linked provider without evaluating the stack.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Show linked resources, authentication, commands and state stores as JSON.
    Providers,
    /// Describe available commands and flags as JSON.
    Commands {
        /// Accepted for consistency. This command always returns JSON.
        #[arg(long, hide = true)]
        json: bool,
    },
    /// Fetch or tail application logs for resources recorded in this stage.
    Logs(LogArgs),
    /// Run a linked provider command without evaluating the stack.
    Provider {
        provider: String,
        command: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List visible objects of this resource type, including unmanaged objects.
    List(ListArgs),
    /// Show the plan, ask for approval, then do what it shows.
    Deploy {
        #[command(flatten)]
        selection: SelectionArgs,
        /// Approve the displayed plan. Stop if a resource later needs a larger change.
        #[arg(long, short)]
        yes: bool,
        /// Show the plan and stop.
        #[arg(long)]
        dry_run: bool,
        /// Print a redacted JSON result. Requires --yes or --dry-run.
        #[arg(long)]
        json: bool,
        /// Take over resources that exist but were not created by this stack.
        #[arg(long)]
        adopt: bool,
        /// Check live objects for drift and rerun deploy actions.
        #[arg(long)]
        force: bool,
    },
    /// Show what a deploy would change.
    Plan {
        #[command(flatten)]
        selection: SelectionArgs,
        #[arg(
            long,
            help = "Exit 2 for planned resource or state changes, including output resealing, 0 if unchanged, 1 on error"
        )]
        check: bool,
        /// Save an approval bound to this executable, state, inputs and targets.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        /// Review teardown of the whole stage without running the declaration.
        #[arg(long, conflicts_with_all = ["adopt", "include", "exclude"])]
        destroy: bool,
        /// Print a machine-readable plan, with secrets redacted.
        #[arg(long)]
        json: bool,
        /// Check live objects for drift and include unchanged actions.
        #[arg(long)]
        force: bool,
        /// Plan adoption of existing objects.
        #[arg(long)]
        adopt: bool,
    },
    /// Execute only reviewed effects. Supply the digest from the trusted review.
    Apply {
        file: PathBuf,
        #[arg(long, value_name = "SHA256")]
        expect: String,
        /// Require a resolved allowlist produced by permissions FILE --json.
        #[arg(long, value_name = "FILE")]
        policy: Option<PathBuf>,
        /// Have Lean verify the locked plan and completed effects.
        #[arg(long)]
        proof: bool,
        /// Write a machine-checkable record of successful logical operations.
        #[arg(long, value_name = "FILE")]
        receipt: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Check a declaration or an existing approval and optional receipt.
    Verify {
        file: Option<PathBuf>,
        #[arg(long, value_name = "SHA256", requires = "file")]
        expect: Option<String>,
        /// Require a resolved allowlist produced by permissions FILE --json.
        #[arg(long, value_name = "FILE")]
        policy: Option<PathBuf>,
        #[arg(long, value_name = "FILE", requires = "file")]
        receipt: Option<PathBuf>,
        #[arg(long)]
        proof: bool,
        #[arg(long)]
        json: bool,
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
        /// Print a JSON result without prompting.
        #[arg(long, requires = "yes")]
        json: bool,
    },
    /// Print the outputs of the last deploy as JSON.
    Outputs,
    /// Show resources, sources, artifacts and dependency edges.
    Graph {
        #[command(flatten)]
        selection: SelectionArgs,
        /// Inspect a saved plan without evaluating the program.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["include", "exclude"])]
        plan: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        /// Emit a Graphviz directed graph.
        #[arg(long, conflicts_with = "json")]
        dot: bool,
    },
    /// Explain a resource or scope, its dependencies and possible downstream effects.
    Explain {
        id: String,
        /// Follow consumers of one output attribute (dot-separated path).
        #[arg(long)]
        field: Option<String>,
        #[arg(long, value_name = "FILE")]
        plan: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect provider statements and binding grants. Supply a saved plan for a resolved allowlist.
    Permissions {
        #[command(flatten)]
        selection: SelectionArgs,
        #[arg(conflicts_with_all = ["include", "exclude"])]
        file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        /// Emit a Lean module defining the full permission report and grants.
        #[arg(long, conflicts_with = "json")]
        lean: bool,
    },
    /// Check a trusted Lean policy against the current declaration without deploying.
    Prove {
        #[arg(default_value = "spelter.lean")]
        file: PathBuf,
    },
    /// Print the stack document: what this program declares, as data.
    Document {
        /// Run builds and require a portable document free of callbacks.
        #[arg(long)]
        closed: bool,
        /// Save the document without overwriting an existing file.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Inspect what spelter has recorded.
    State {
        #[command(subcommand)]
        command: Option<StateCommand>,
    },
}

#[derive(Subcommand)]
pub enum StateCommand {
    #[command(about = "Print the SHA-256 digest of a trusted archive or the entire locked stage")]
    Digest {
        #[arg(
            help = "Trusted state export to hash offline. Omit to read the locked store, which cannot prove its history"
        )]
        file: Option<std::path::PathBuf>,
    },
    /// Protect a trusted stage with its first key source.
    Protect {
        #[arg(
            long,
            requires = "stage",
            help = "Digest from state digest FILE for this stage"
        )]
        digest: String,
        #[arg(long, short)]
        yes: bool,
    },
    /// Show which source wrapped the stage key and when.
    Protection,
    /// Wrap the current data key with the configured next source or a passphrase.
    Rewrap {
        /// Name of the environment variable containing the new passphrase.
        #[arg(long, value_name = "NAME")]
        passphrase_env: Option<String>,
        #[arg(long, short)]
        yes: bool,
    },
    /// Replace the stage data key and re-encrypt all private records.
    RotateKey {
        #[arg(long, short)]
        yes: bool,
    },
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
    List {
        #[command(flatten)]
        selection: SelectionArgs,
        /// Print resource summaries as a JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Print one resource's record as JSON.
    #[command(visible_aliases = ["read","cat"])]
    Show {
        /// The ID of the resource.
        id: String,
    },
    /// List the stages that have state.
    Stages {
        #[arg(long)]
        json: bool,
    },
}
