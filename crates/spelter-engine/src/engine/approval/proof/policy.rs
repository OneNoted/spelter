//! Check a project-owned Lean file separately from saved-plan verification.
use std::{fmt::Write, fs, path::Path};

use super::{CHECKER, Permissions, lean, unavailable};
use crate::Advice;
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
        self.check_theorems_with(file, Advice::plain)
    }

    /// [`Permissions::check_theorems`], with what to do in the words of
    /// `advise`.
    pub fn check_theorems_with(
        &self,
        file: &Path,
        advise: fn(&Advice) -> String,
    ) -> Result<String> {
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
            let output = command
                .arg(path)
                .output()
                .map_err(|_| unavailable("the policy's theorems", advise))?;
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
    let mut tokens = policy.lines().take(number).flat_map(|line| {
        let code = line.split_once("--").map_or(line, |(code, _)| code);
        code.split_whitespace()
    });
    while let Some(token) = tokens.next() {
        match token {
            "theorem" | "lemma" => name = tokens.next().map(|n| n.trim_end_matches(':')),
            "def" | "example" | "end" | "namespace" | "section" => name = None,
            _ if token.starts_with('#') => name = None,
            _ => {}
        }
    }
    let label = name.map(|n| format!("{n}: ")).unwrap_or_default();
    format!("{}:{number}:{column}: {label}{data}", file.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_identify_the_enclosing_theorem_but_not_a_later_command() {
        let source = "theorem first : True := by decide\nprivate theorem\n  second : False := by\n  decide -- theorem nope\n#eval unknown";
        let error = |line: usize| {
            diagnostic(
                Path::new("review.lean"),
                source,
                &serde_json::json!({"pos":{"line":line,"column":2},"data":"failed"}).to_string(),
            )
        };
        assert_eq!(error(4), "review.lean:4:2: second: failed");
        assert_eq!(error(5), "review.lean:5:2: failed");
    }
}
