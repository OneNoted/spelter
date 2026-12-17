//! Check a project-owned Lean file separately from saved-plan verification.
use std::{fmt::Write, fs, path::Path};

use super::{CHECKER, Permissions, TOOLCHAIN, lean};
use serde_json::Value;
use spelter_core::{Error, Result};

const GRANTS: &str = include_str!("../../../../proof/Grants.lean");
const REPORT: &str = include_str!("../../../../proof/Report.lean");

impl Permissions {
    /// Export the same lossless projection used by the approval checker.
    pub fn lean_module(&self) -> Result<String> {
        // The inner JSON has no raw control characters. Quoting it once more
        // escapes every backslash and quote for Lean's string literal parser.
        let literal = serde_json::to_string(&self.projection()?.to_string())?;
        Ok(format!(
            "import Report\n\ndef stack : Spelter.Stack := permissions% {literal}\n"
        ))
    }

    /// The policy is executable Lean code. Only call this with a trusted file.
    /// No other files (including local .olean files) travel with it.
    pub fn check_theorems(&self, file: &Path) -> Result<String> {
        let policy = fs::read_to_string(file)
            .map_err(|e| Error::invalid(format!("cannot read {}: {e}", file.display())))?;
        let home = tempfile::tempdir()?;
        let mut diagnostics = String::new();
        for (name, source) in [
            ("Approval", CHECKER),
            ("Grants", GRANTS),
            ("Report", REPORT),
            ("Spelter", &self.lean_module()?),
            ("Policy", &policy),
        ] {
            let path = format!("{name}.lean");
            fs::write(home.path().join(&path), source)?;
            let mut command = lean(home.path());
            command.env("LEAN_PATH", home.path());
            if name == "Policy" {
                command.args(["--json", "-DwarningAsError=true"]);
            } else {
                command.arg("-o").arg(format!("{name}.olean"));
            }
            let output = command.arg(path).output().map_err(|e| {
                Error::invalid(format!(
                    "cannot run Lean ({e}). Install {} and put lean on PATH",
                    TOOLCHAIN.trim()
                ))
            })?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            if name == "Policy" {
                for line in stdout.lines() {
                    let _ = writeln!(diagnostics, "{}", diagnostic(file, &policy, line));
                }
            } else {
                diagnostics.push_str(&stdout);
            }
            diagnostics.push_str(&String::from_utf8_lossy(&output.stderr));
            if !output.status.success() {
                return Err(Error::conflict(format!(
                    "Lean rejected {name}\n{diagnostics}"
                )));
            }
        }
        Ok(diagnostics)
    }
}

// Lean reports a failed tactic's position but normally omits the enclosing
// declaration. Include its name so the same failure is searchable in CI.
fn diagnostic(file: &Path, policy: &str, line: &str) -> String {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return line.to_owned();
    };
    let Some(data) = message["data"].as_str() else {
        return line.to_owned();
    };
    let number = message["pos"]["line"].as_u64().unwrap_or_default() as usize;
    let column = message["pos"]["column"].as_u64().unwrap_or_default();
    let mut name = None;
    for s in policy.lines().take(number) {
        let mut words = s.split_whitespace();
        while let Some(word) = words.next() {
            match word {
                "theorem" | "lemma" => {
                    name = words.next().map(|w| w.trim_end_matches(':'));
                    break;
                }
                "def" | "example" | "end" | "--" => break,
                _ => {}
            }
        }
    }
    let label = name.map(|n| format!("{n}: ")).unwrap_or_default();
    format!("{}:{number}:{column}: {label}{data}", file.display())
}
