//! Environment passed to trusted compilers and build scripts. Keep deployment
//! credentials and application variables out of the default child environment.
//! This is hygiene, not a sandbox. Build code can still open files and sockets.

use std::{env, path::Path, process::Command};

/// Keep Cargo's outputs and freshness records in the same project-specific
/// directory. Cargo can consider a different checkout with the same package
/// name and older sources fresh if either of these is shared.
pub fn cargo_output_directory(command: &mut Command, directory: &Path) {
    command
        .env("CARGO_TARGET_DIR", directory)
        .env("CARGO_BUILD_BUILD_DIR", directory);
}

/// Start a tool with only the platform and Rust toolchain settings needed
/// by a basic build. Add any deliberate inputs after calling this function.
pub fn tool_environment(command: &mut Command) {
    command.env_clear();
    for key in [
        "PATH",
        "HOME",
        "USER",
        "TMPDIR",
        "TEMP",
        "TMP",
        "SYSTEMROOT",
        "USERPROFILE",
        "CARGO_HOME",
        "CARGO_BUILD_JOBS",
        "CARGO_NET_OFFLINE",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
    ] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
}

/// Like [`tool_environment`], also preserve Cargo's compiler, target, linker
/// and profile choices. Do not copy registry tokens or the caller's full env.
pub fn cargo_environment(command: &mut Command) {
    tool_environment(command);
    command.envs(env::vars_os().filter(|(name, _)| {
        let name = name.to_string_lossy();
        matches!(
            name.as_ref(),
            "RUSTFLAGS"
                | "RUSTC"
                | "RUSTC_WRAPPER"
                | "RUSTC_WORKSPACE_WRAPPER"
                | "CARGO_ENCODED_RUSTFLAGS"
                | "CARGO_INCREMENTAL"
                | "CARGO_HTTP_CAINFO"
                | "CARGO_TERM_COLOR"
                | "CARGO_BUILD_TARGET"
                | "CARGO_BUILD_RUSTFLAGS"
                | "CARGO_BUILD_BUILD_DIR"
                | "ZIG_GLOBAL_CACHE_DIR"
                | "ZIG_LOCAL_CACHE_DIR"
                | "CC"
                | "CXX"
                | "AR"
                | "CFLAGS"
                | "CXXFLAGS"
                | "SDKROOT"
                | "MACOSX_DEPLOYMENT_TARGET"
        ) || name.starts_with("CARGO_PROFILE_")
            || name.starts_with("CARGO_TARGET_")
    }));
}
