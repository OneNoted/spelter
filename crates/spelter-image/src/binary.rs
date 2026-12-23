use std::{path::PathBuf, process::Stdio};

use serde_json::Value;
use spelter::{CargoWorkspace, Error, Result, bail};
use tokio::process::Command;

use crate::Architecture;

/// How one binary of a workspace is compiled for an image.
pub struct Binary<'a> {
    pub name: &'a str,
    /// The package that has it, or `None` for the only one that does.
    pub package: Option<&'a str>,
    pub architecture: Architecture,
    pub release: bool,
    pub default_features: bool,
    pub features: &'a [String],
    pub linker: Option<&'a str>,
    pub c_compiler: Option<&'a str>,
    /// Under Cargo's target directory, for what this build leaves there.
    pub directory: &'a str,
}

impl Binary<'_> {
    /// The `cargo build` that makes it, with its messages on standard output.
    pub fn command(&self, workspace: &CargoWorkspace) -> Result<Command> {
        let package = match self.package {
            Some(name) => name.to_owned(),
            None => workspace.package_for_binary(self.name)?,
        };
        let target = self.architecture.target();
        let mut cargo = Command::new("cargo");
        workspace.runtime_build(cargo.as_std_mut());
        let dir = workspace.target_directory().join(self.directory);
        spelter::cargo_output_directory(cargo.as_std_mut(), &dir);
        cargo
            .args(["build", "--locked", "--bin", self.name])
            .args(["--package", &package, "--target", target])
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        if self.release {
            cargo.arg("--release");
        } else {
            cargo.args([
                "--config",
                "profile.dev.debug=0",
                "--config",
                "profile.dev.strip=\"debuginfo\"",
            ]);
        }
        let variable = format!(
            "CARGO_TARGET_{}_LINKER",
            target.to_ascii_uppercase().replace('-', "_")
        );
        if let Some(linker) = linker(self.linker, std::env::var_os(&variable).is_some()) {
            cargo.env(variable, linker);
        }
        if !self.default_features {
            cargo.arg("--no-default-features");
        }
        for feature in self.features {
            cargo.args(["--features", feature]);
        }
        if let Some(compiler) = self.c_compiler {
            cargo.env(format!("CC_{}", target.replace('-', "_")), compiler);
        }
        Ok(cargo)
    }

    /// Compiles it, showing Cargo's progress, and gives the executable.
    /// `choose` says how to select a C compiler and a linker, for the error
    /// that asks for them.
    pub async fn build(&self, choose: &str) -> Result<Vec<u8>> {
        static ALONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let workspace = CargoWorkspace::discover(std::process::Command::new("cargo")).await?;
        let (name, target) = (self.name, self.architecture.target());
        let mut cargo = self.command(&workspace)?;
        let json = std::env::args_os()
            .skip(1)
            .take_while(|arg| arg != "--")
            .any(|arg| arg == "--json");
        cargo
            .arg("--message-format=json-render-diagnostics")
            .stderr(Stdio::piped());
        if json {
            cargo.arg("--quiet");
        }
        if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
            cargo.arg("--color=always");
        }
        let _alone = ALONE.lock().await;
        let mut child = cargo.spawn()?;
        let stderr = child.stderr.take().unwrap();
        let (output, missing) = tokio::join!(child.wait_with_output(), relay(stderr));
        let output = output?;
        if !output.status.success() {
            if let Some(missing) = missing? {
                bail!(
                    "building {name} for {target} needs a C toolchain for that target, and {missing}. Install one, such as a musl cross gcc, and select it with {choose}. {UNFLAGGED}"
                );
            }
            bail!("building {name} for {target} failed");
        }
        let path = executable(&output.stdout, name)
            .ok_or_else(|| Error::invalid("cargo did not report a Rust executable"))?;
        Ok(tokio::fs::read(path).await?)
    }
}

/// Why an executable might still carry the deployer.
pub const UNFLAGGED: &str = "If the program has no C dependencies of its own, `--cfg spelter_function` may not reach the compiler, and then the image would carry the deployer, which does. cargo takes compiler flags from one place only: if you set `target.<triple>.rustflags` for the image's target, add the flag there";

/// Refuses what cannot run alone in an image: another architecture, a dynamic
/// executable, or one that carries the deployer.
pub fn inspect(bytes: &[u8], architecture: Architecture) -> Result<()> {
    let field = |at: usize, len: usize| -> Option<u64> {
        let bytes = bytes.get(at..at.checked_add(len)?)?;
        Some(bytes.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b)))
    };
    let elf64_lsb = bytes.starts_with(b"\x7fELF\x02\x01");
    let machine = match architecture {
        Architecture::Amd64 => 62,
        Architecture::Arm64 => 183,
    };
    if !elf64_lsb || field(18, 2) != Some(machine) {
        bail!(
            "the Rust executable does not target Linux {}",
            architecture.name()
        );
    }
    const PT_INTERP: u64 = 3;
    let (phoff, size, count) = (field(32, 8), field(54, 2), field(56, 2));
    let (Some(phoff), Some(size), Some(count)) = (phoff, size, count) else {
        bail!("the Rust executable has no program headers");
    };
    let interpreted = (0..count).any(|i| {
        let at = i
            .checked_mul(size)
            .and_then(|offset| offset.checked_add(phoff));
        let at = at.and_then(|at| usize::try_from(at).ok());
        at.and_then(|at| field(at, 4)) == Some(PT_INTERP)
    });
    if !matches!(field(16, 2), Some(2 | 3)) || field(24, 8).is_none_or(|e| e == 0) || interpreted {
        bail!("the image requires a statically linked Linux executable");
    }
    if memchr::memmem::find(bytes, spelter::DEPLOYER.as_bytes()).is_some() {
        bail!("the Rust executable was built with the deployer inside it. {UNFLAGGED}");
    }
    Ok(())
}

/// The executable `binary` in what `cargo build --message-format=json` prints.
pub fn executable(output: &[u8], binary: &str) -> Option<PathBuf> {
    output
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact" && message["target"]["name"] == binary
        })
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
}

fn linker(chosen: Option<&str>, in_environment: bool) -> Option<&str> {
    match chosen {
        Some(linker) => Some(linker),
        None if in_environment => None,
        None => Some("rust-lld"),
    }
}

async fn relay(stderr: tokio::process::ChildStderr) -> Result<Option<String>> {
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let mut missing = None;
    while let Some(line) = lines.next_line().await? {
        eprintln!("{line}");
        if missing.is_none() {
            missing = missing_toolchain(&line);
        }
    }
    Ok(missing)
}

fn missing_toolchain(line: &str) -> Option<String> {
    // cc-rs reports a missing C compiler by its program name.
    // https://docs.rs/cc/1.14.0/src/cc/command_helpers.rs.html#658
    if let Some(rest) = line.split("failed to find tool \"").nth(1) {
        let tool = rest.split('"').next().unwrap_or_default();
        return Some(format!("the C compiler {tool} is not installed"));
    }
    // rustc quotes the missing linker in backticks.
    // https://github.com/rust-lang/rust/blob/1.96.0/compiler/rustc_codegen_ssa/src/errors.rs#L501-L506
    if let Some(rest) = line.split("linker `").nth(1)
        && let Some((linker, tail)) = rest.split_once('`')
        && tail.trim_start().starts_with("not found")
    {
        return Some(format!("the linker {linker} is not installed"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elf(extra: &[u8]) -> Vec<u8> {
        let mut elf = vec![0; 64 + 56];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[16] = 2; // an executable https://github.com/golang/go/blob/go1.25.0/src/debug/elf/elf.go#L177
        elf[18] = 62; // x86-64 https://github.com/golang/go/blob/go1.25.0/src/debug/elf/elf.go#L247
        elf[24] = 0x40; // its entry point https://github.com/golang/go/blob/go1.25.0/src/debug/elf/elf.go#L3497
        elf[32] = 64; // program headers right after this header https://github.com/golang/go/blob/go1.25.0/src/debug/elf/elf.go#L3498
        elf[54] = 56;
        elf[56] = 1;
        elf[64] = 1; // a loadable segment https://github.com/golang/go/blob/go1.25.0/src/debug/elf/elf.go#L758
        elf.extend_from_slice(extra);
        elf
    }

    #[test]
    fn an_executable_must_be_static_for_its_architecture_and_carry_no_deployer() {
        inspect(&elf(b"handlers"), Architecture::Amd64).unwrap();
        let error = inspect(&elf(b"handlers"), Architecture::Arm64).unwrap_err();
        assert!(error.to_string().contains("does not target"), "{error}");
        let mut dynamic = elf(b"");
        dynamic[64] = 3; // an interpreter https://github.com/golang/go/blob/go1.25.0/src/debug/elf/elf.go#L760
        let error = inspect(&dynamic, Architecture::Amd64).unwrap_err();
        assert!(error.to_string().contains("statically linked"), "{error}");
        let deployer = elf(spelter::DEPLOYER.as_bytes());
        let error = inspect(&deployer, Architecture::Amd64)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("deployer inside it") && error.contains("spelter_function"),
            "{error}"
        );
    }

    #[test]
    fn the_bundled_linker_is_the_default_unless_one_was_chosen() {
        assert_eq!(linker(None, false), Some("rust-lld"));
        assert_eq!(linker(None, true), None);
        assert_eq!(linker(Some("cc"), true), Some("cc"));
        assert_eq!(
            linker(Some("x86_64-linux-musl-gcc"), false),
            Some("x86_64-linux-musl-gcc")
        );
    }

    #[test]
    fn a_missing_musl_toolchain_is_named() {
        let cc = r#"  error occurred in cc-rs: failed to find tool "x86_64-linux-musl-gcc": No such file or directory (os error 2)"#;
        assert_eq!(
            missing_toolchain(cc).unwrap(),
            "the C compiler x86_64-linux-musl-gcc is not installed"
        );
        let linker = "error: linker `aarch64-linux-musl-gcc` not found";
        assert_eq!(
            missing_toolchain(linker).unwrap(),
            "the linker aarch64-linux-musl-gcc is not installed"
        );
        assert_eq!(
            missing_toolchain("error[E0425]: cannot find value `x`"),
            None
        );
    }
}
