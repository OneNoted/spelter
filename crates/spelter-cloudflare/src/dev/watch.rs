//! Rebuild both sides of the binding contract. A new native stack prepares
//! the local configs and exits. Wrangler keeps serving during compilation.
use super::{local_dir, local_server, state};
use crate::local::worker_config;
use spelter::{CargoWorkspace, Error, Result, StateArchive, StateStore};
use std::env;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tempfile::NamedTempFile;
use tokio::process::Child;
use tokio::process::Command;

async fn prepare(command: &mut Command) -> Result<Vec<String>> {
    let output = command
        .stdout(Stdio::piped())
        .spawn()?
        .wait_with_output()
        .await?;
    if !output.status.success() {
        return Err(Error::msg(format!(
            "local build exited with {}",
            output.status
        )));
    }
    let configs: Vec<String> = serde_json::from_slice(&output.stdout)?;
    if configs.is_empty() {
        return Err(Error::invalid("the refreshed stack has no Workers"));
    }
    Ok(configs)
}

fn module_dir_from_configs(configs: &[String]) -> Option<PathBuf> {
    let bytes = std::fs::read(configs.first()?).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let main = Path::new(value["main"].as_str()?);
    if main.file_name().is_some_and(|name| name == "index.js") {
        return main.parent().map(Path::to_path_buf);
    }
    let source = std::fs::read_to_string(main).ok()?;
    let (_, rest) = source.split_once("from \"")?;
    let (target, _) = rest.split_once('"')?;
    let target = Path::new(target);
    target
        .file_name()
        .is_some_and(|name| name == "index.js")
        .then(|| target.parent().map(Path::to_path_buf))
        .flatten()
}

// The parent directory is the physical Worker name. Preserve it across the
// persistent stage and the private copy used to build a live session.
fn worker_name(path: &Path) -> Option<&std::ffi::OsStr> {
    path.parent().and_then(Path::file_name)
}

fn config_at(root: &Path, config: &str) -> Result<PathBuf> {
    let name = worker_name(Path::new(config))
        .ok_or_else(|| Error::invalid("missing Worker name in local configuration path"))?;
    let path = worker_config(root, name);
    std::fs::create_dir_all(path.parent().unwrap())?;
    Ok(path)
}

// Keep reloads from publishing temporary module paths into a prepared stage.
// Seed the session with the existing identities so local bindings, including
// KV and D1, still refer to the same data after the first edit.
async fn fork_stage(stack: &str, stage: &str, configs: &[String], root: &Path) -> Result<()> {
    let source = state(&local_dir());
    let destination = state(root);
    let lock = source.lock(stack, stage).await?;
    lock.run(async |_| {
        let archive = StateArchive::read(&source, stack, stage).await?;
        for config in configs {
            std::fs::copy(config, config_at(root, config)?)?;
        }
        let lock = destination.lock(stack, stage).await?;
        lock.run(async |writer| writer.restore(&archive).await)
            .await
    })
    .await
}

// The provider atomically replaces its configs, which can detach Wrangler's
// watcher. Give each dev session stable files next to the originals so local
// storage persists and Wrangler only sees fully validated builds.
struct Session {
    files: Vec<NamedTempFile>,
    server: Child,
}

impl Session {
    fn start(configs: &[String], port: u16, home: &Path) -> Result<Self> {
        let root = std::path::absolute(local_dir())?;
        let files = configs
            .iter()
            .map(|config| {
                let path = config_at(&root, config)?;
                let mut file = tempfile::Builder::new()
                    .prefix("dev-")
                    .suffix(".json")
                    .tempfile_in(path.parent().unwrap())?;
                file.write_all(&std::fs::read(config)?)?;
                Ok(file)
            })
            .collect::<Result<Vec<_>>>()?;
        let paths: Vec<_> = files
            .iter()
            .map(|file| file.path().to_string_lossy().into_owned())
            .collect();
        let mut server = local_server(&paths, port, home)?;
        drop(super::relay::relay(
            &mut server,
            super::relay::schedules(configs),
        ));
        Ok(Self { files, server })
    }

    fn same_workers(&self, configs: &[String]) -> bool {
        self.files
            .iter()
            .map(|f| worker_name(f.path()))
            .eq(configs.iter().map(|p| worker_name(Path::new(p))))
    }

    fn reload(&mut self, configs: &[String]) -> Result<()> {
        let updates = configs
            .iter()
            .map(std::fs::read)
            .collect::<std::io::Result<Vec<_>>>()?;
        for (file, mut bytes) in self.files.iter_mut().zip(updates).rev() {
            let previous = std::fs::read(file.path())?;
            if previous.trim_ascii_end() == bytes.trim_ascii_end() {
                continue;
            }
            // Pad a shorter JSON document so the watcher never reads a
            // truncated file or the tail of the previous configuration.
            bytes.resize(bytes.len().max(previous.len()), b' ');
            file.rewind()?;
            file.write_all(&bytes)?;
        }
        Ok(())
    }
}

pub(super) async fn serve(
    configs: Vec<String>,
    stack: &str,
    stage: &str,
    function: Option<String>,
    port: u16,
) -> Result<()> {
    let tool = |name: &std::ffi::OsStr| {
        let mut command = std::process::Command::new(name);
        spelter::tool_environment(&mut command);
        command
    };
    let workspace = CargoWorkspace::discover(tool("cargo".as_ref())).await?;
    // Keep every revision Wrangler could still be reading until the listener
    // stops. A session owns only its own reloads, never a saved release.
    let cache = workspace.target_directory().join("spelter/workers");
    std::fs::create_dir_all(&cache)?;
    let reloads = tempfile::Builder::new()
        .prefix("reload-")
        .tempdir_in(cache)?;
    let root = reloads.path().join("local");
    fork_stage(stack, stage, &configs, &root).await?;
    let mut fixture_files: Vec<PathBuf> = match env::var_os("SPELTER_AI_FIXTURES") {
        Some(file) => vec![file.into()],
        None => workspace
            .package_roots()
            .map(|dir| dir.join("ai.fixtures.json"))
            .collect(),
    };
    let mut edits = workspace.changes_with_files(fixture_files.clone())?;
    for path in &mut fixture_files {
        if let Ok(abs) = std::path::absolute(&*path)
            && let Some((parent, name)) = abs.parent().zip(abs.file_name())
            && let Ok(canon) = parent.canonicalize()
        {
            *path = canon.join(name);
        }
    }
    let mut last_module = module_dir_from_configs(&configs);
    // Cargo replaces the stack binary while this session may still run the
    // one before it, so the session keeps its own name for each build.
    let mut builds = 0u32;
    let mut keep = |exe: &Path| -> PathBuf {
        builds += 1;
        let kept = reloads.path().join(format!("stack-{builds}"));
        match std::fs::hard_link(exe, &kept).or_else(|_| std::fs::copy(exe, &kept).map(drop)) {
            Ok(()) => kept,
            Err(_) => exe.to_path_buf(),
        }
    };
    let mut last_exe = env::current_exe().ok().map(|exe| keep(&exe));
    let prepare_exe = |exe: &Path, module: Option<&Path>| {
        let mut command = Command::new(exe);
        command
            .args([
                "dev",
                "--stage",
                stage,
                "--provider",
                "cloudflare",
                "--prepare",
            ])
            .args(function.as_deref())
            .env(super::RELOAD_DIR, reloads.path())
            .env("SPELTER_DIR", local_dir())
            .env_remove(crate::build::PREBUILT_WASM)
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some(module) = module {
            command.env(crate::build::PREBUILT_MODULE, module);
        } else {
            command.env_remove(crate::build::PREBUILT_MODULE);
        }
        command
    };

    let home = tempfile::tempdir()?;
    let port = if port == 0 {
        std::net::TcpListener::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port()
    } else {
        port
    };
    let mut session = Session::start(&configs, port, home.path())?;
    let run = async {
        loop {
            tokio::select! {
                result = session.server.wait() => return super::status(result?),
                Some(changed) = edits.changed_paths() => {
                    eprintln!("Rebuilding local Workers…");
                    let fixtures_only = !changed.is_empty()
                        && changed.iter().all(|path| fixture_files.contains(path));
                    let next = if fixtures_only
                        && let (Some(exe), Some(module)) = (&last_exe, &last_module)
                        && module.join("index.js").is_file()
                    {
                        let mut cmd = prepare_exe(exe, Some(module));
                        prepare(&mut cmd).await
                    } else {
                        let build_tool = |name: &std::ffi::OsStr| {
                            let mut command = std::process::Command::new(name);
                            spelter::cargo_environment(&mut command);
                            command
                        };
                        let mut native = std::pin::pin!(workspace.compile_stack(build_tool));
                        let mut module = std::pin::pin!(crate::build::build_local_module(
                            &workspace,
                            reloads.path()
                        ));
                        let built = tokio::select! {
                            res = &mut native => match res {
                                Ok(exe) => match module.await {
                                    Ok(module) => Ok((exe, module)),
                                    Err(unbuilt) => {
                                        eprint!("{}", unbuilt.said);
                                        Err(unbuilt.error)
                                    }
                                },
                                Err(error) => Err(error),
                            },
                            res = &mut module => match res {
                                Ok(module) => native.await.map(|exe| (exe, module)),
                                Err(unbuilt) => {
                                    eprint!("{}", unbuilt.said);
                                    Err(unbuilt.error)
                                }
                            },
                        };
                        match built {
                            Err(error) => Err(error),
                            Ok(_) if edits.has_pending() => Err(Error::msg(
                                "the source changed while it was being built; building it again",
                            )),
                            Ok((exe, module)) => {
                                let exe = keep(&exe);
                                let mut cmd = prepare_exe(&exe, Some(&module.path));
                                let prepared = prepare(&mut cmd).await;
                                if prepared.is_ok() {
                                    if let Some(old) = last_exe.replace(exe)
                                        && old.starts_with(reloads.path())
                                    {
                                        let _ = std::fs::remove_file(old);
                                    }
                                    last_module = Some(module.path);
                                }
                                prepared
                            }
                        }
                    };
                    let next = match next {
                        Ok(next) => next,
                        Err(error) => {
                            eprintln!("Local build failed.\n{error}");
                            continue;
                        }
                    };
                    if session.same_workers(&next) {
                        session.reload(&next)?;
                    } else {
                        // Wrangler takes the ordered set of Workers at startup.
                        super::stop(&mut session.server).await?;
                        session = Session::start(&next, port, home.path())?;
                    }
                }
            }
        }
    };
    let result = tokio::select! {
        result = run => result,
        signal = spelter::shutdown_signal() => signal,
    };
    super::stop(&mut session.server).await?;
    result
}
