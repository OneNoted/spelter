//! CLI discovery uses the same definitions as parsing and --help.
use std::collections::{BTreeMap, BTreeSet};

use clap::{Arg, ArgAction, Command};
use serde_json::{Map, Value, json};

/// Build the machine-readable view from the same definitions used by Clap.
pub fn describe(mut command: Command) -> Value {
    command.build();
    entry(&command, true)
}

fn entry(command: &Command, root: bool) -> Value {
    let label = |arg: &Arg| match arg.get_long() {
        Some(name) => format!("--{name}"),
        None => arg.get_id().to_string(),
    };
    // Clap records each constraint on the argument that declared it. Show
    // both ends so an editor can disable conflicts in either order.
    let mut conflicts = BTreeMap::<_, BTreeSet<_>>::new();
    for arg in command.get_arguments() {
        for other in command.get_arg_conflicts_with(arg) {
            conflicts
                .entry(arg.get_id())
                .or_default()
                .insert(label(other));
            conflicts
                .entry(other.get_id())
                .or_default()
                .insert(label(arg));
        }
    }
    let mut options = Map::new();
    let mut arguments = Vec::new();
    for arg in command.get_arguments() {
        if arg.is_hide_set() || (!root && arg.is_global_set()) {
            continue;
        }
        let mut info = json!({
            "help": arg.get_help().map(ToString::to_string),
            "required": arg.is_required_set(),
            "repeatable": matches!(arg.get_action(), ArgAction::Append | ArgAction::Count),
            "takes_value": arg.get_action().takes_values(),
        });
        if let Some(excluded) = conflicts.get(arg.get_id()) {
            info["conflicts"] = json!(excluded);
        }
        let choices = arg.get_possible_values();
        if !choices.is_empty() {
            info["choices"] = json!(
                choices
                    .iter()
                    .filter(|v| !v.is_hide_set())
                    .map(|v| v.get_name())
                    .collect::<Vec<_>>()
            );
        }
        if arg.get_action().takes_values()
            && let Some(names) = arg.get_value_names()
        {
            info["value_names"] = json!(names.iter().map(|name| name.as_str()).collect::<Vec<_>>());
        }
        if let Some(long) = arg.get_long() {
            if let Some(short) = arg.get_short() {
                info["short"] = json!(format!("-{short}"));
            }
            if let Some(aliases) = arg.get_visible_aliases() {
                info["aliases"] = json!(
                    aliases
                        .iter()
                        .map(|name| format!("--{name}"))
                        .collect::<Vec<_>>()
                );
            }
            options.insert(format!("--{long}"), info);
        } else {
            info["name"] = json!(arg.get_id().as_str());
            info["after_separator"] = json!(arg.is_last_set());
            arguments.push(info);
        }
    }
    let commands: Map<_, _> = command
        .get_subcommands()
        .filter(|cmd| !cmd.is_hide_set())
        .map(|cmd| (cmd.get_name().to_owned(), entry(cmd, false)))
        .collect();
    json!({
        "help": command.get_about().map(ToString::to_string),
        "aliases": command.get_visible_aliases().collect::<Vec<_>>(),
        "options": options,
        "arguments": arguments,
        "commands": commands,
    })
}
