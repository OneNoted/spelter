//! Rebuild both sides of the binding contract. A new native stack prepares
//! the local configs and exits. Wrangler keeps serving during compilation.
use super::{local_dir, local_server, state};
use crate::local::worker_config;
use spelter::{CargoWorkspace, Error, Result, Row, StateArchive, StateStore};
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
        let archive = StateArchive {
            rows: Row::index(source.list(stack, stage).await?)?,
            outputs: source.outputs(stack, stage).await?,
            ..StateArchive::empty(stack, stage)
        };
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
        let mut server = local_server(&paths, port, home).spawn()?;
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

    /// What Wrangler has now, to put back with [`Session::restore`].
    fn served(&self) -> Result<Vec<Vec<u8>>> {
        Ok(self
            .files
            .iter()
            .map(|file| std::fs::read(file.path()))
            .collect::<std::io::Result<_>>()?)
    }

    /// Hand Wrangler back what [`Session::served`] read.
    fn restore(&mut self, served: Vec<Vec<u8>>) -> Result<()> {
        for (file, mut bytes) in self.files.iter_mut().zip(served).rev() {
            let now = std::fs::read(file.path())?;
            if now.trim_ascii_end() == bytes.trim_ascii_end() {
                continue;
            }
            bytes.resize(bytes.len().max(now.len()), b' ');
            file.rewind()?;
            file.write_all(&bytes)?;
        }
        Ok(())
    }

    /// Hand Wrangler the configs that differ from what it has. True if
    /// any did.
    fn reload(&mut self, configs: &[String]) -> Result<bool> {
        let updates = configs
            .iter()
            .map(std::fs::read)
            .collect::<std::io::Result<Vec<_>>>()?;
        let mut changed = false;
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
            changed = true;
        }
        Ok(changed)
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
    // The module Wrangler is serving and the stack binary that prepared it.
    // A fixture-only edit skips Rust and prepares with both again. Any other
    // edit builds both sides. The module is usually ready first, and where
    // the edit looks like one to handler code alone, it is served as soon
    // as the program as last built accepts it.
    let mut last_module = module_dir_from_configs(&configs);
    let mut snapshot = super::edits::Snapshot::capture(workspace.package_roots());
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
        let mut command = Command::from(tool(exe.as_os_str()));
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
            .env("SPELTER_DIR", &root)
            .env_remove(crate::build::PREBUILT_WASM)
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some(module) = module {
            command.env(crate::build::PREBUILT_MODULE, module);
        } else {
            command.env_remove(crate::build::PREBUILT_MODULE);
        }
        for key in [
            "CARGO_PROFILE_DEV_DEBUG",
            "CARGO_INCREMENTAL",
            "SPELTER_AI_FIXTURES",
        ] {
            if let Some(value) = env::var_os(key) {
                command.env(key, value);
            }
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
                    // Whether this edit's module is already being served.
                    let mut served_early = false;
                    let fixtures_only = !changed.is_empty()
                        && changed.iter().all(|path| fixture_files.contains(path));
                    let next = if fixtures_only
                        && let (Some(exe), Some(module)) = (&last_exe, &last_module)
                        && module.join("index.js").is_file()
                    {
                        let mut cmd = prepare_exe(exe, Some(module));
                        prepare(&mut cmd).await
                    } else {
                        // Compile the native stack binary and the Wasm
                        // module side by side. Nothing here reads the
                        // source to guess what an edit touched: the built
                        // module is checked against a built program.
                        let build_tool = |name: &std::ffi::OsStr| {
                            let mut command = tool(name);
                            for key in ["CARGO_PROFILE_DEV_DEBUG", "CARGO_INCREMENTAL"] {
                                if let Some(value) = env::var_os(key) {
                                    command.env(key, value);
                                }
                            }
                            command
                        };
                        // A reload is all or nothing: a request must never
                        // meet new handlers with the settings of the program
                        // before the edit. So the module, though usually
                        // ready first, is served early only where the edit
                        // looks like one to handler code alone, and only if
                        // the program as last built accepts it: every
                        // binding the new handlers ask for is then one that
                        // program declares.
                        //
                        // The source is read once, here, before either
                        // build starts. The guess compares it with the
                        // source of the last build that succeeded, and if
                        // the files have moved on by the time a build
                        // ends, nothing of this round is served: the edit
                        // that moved them is already waiting its turn.
                        let source = super::edits::Snapshot::capture(workspace.package_roots());
                        let unmoved = || {
                            super::edits::Snapshot::capture(workspace.package_roots()) == source
                        };
                        let handlers_only = snapshot.is_handler_only_to(&source, &changed);
                        // Set once the native build has failed: nothing of
                        // the edit is served after that.
                        let native_failed = std::cell::Cell::new(false);
                        let (built, before) = {
                            // The module, and what was being served before
                            // it if it was served early: put back if the
                            // edit turns out not to build.
                            let early = async {
                                let module =
                                    crate::build::build_local_module(&workspace, reloads.path())
                                        .await?;
                                let mut before = None;
                                if handlers_only
                                    && !native_failed.get()
                                    && let Some(exe) = &last_exe
                                {
                                    let mut cmd = prepare_exe(exe, Some(&module.path));
                                    cmd.stderr(Stdio::null());
                                    if let Ok(configs) = prepare(&mut cmd).await
                                        && session.same_workers(&configs)
                                        && !native_failed.get()
                                        && unmoved()
                                    {
                                        let served = session.served()?;
                                        session.reload(&configs)?;
                                        before = Some(served);
                                    }
                                }
                                Ok::<_, crate::build::Unbuilt>((module, before))
                            };
                            let native = workspace.compile_stack(build_tool);
                            tokio::pin!(native, early);
                            // Both builds read the same source, so a mistake
                            // in it is one in both. The native build prints
                            // as it goes. What the module's build found is
                            // printed only if the native build found
                            // nothing, so each error is shown once.
                            let outcome = tokio::select! {
                                exe = &mut native => match exe {
                                    Ok(exe) => match early.await {
                                        Ok((module, before)) => (Ok((exe, module)), before),
                                        Err(unbuilt) => {
                                            eprint!("{}", unbuilt.said);
                                            (Err(unbuilt.error), None)
                                        }
                                    },
                                    Err(error) => {
                                        native_failed.set(true);
                                        // Let the module's build end, so
                                        // that what it may already have
                                        // served is known and put back.
                                        let before = early.await.ok().and_then(|(_, before)| before);
                                        (Err(error), before)
                                    }
                                },
                                module = &mut early => match module {
                                    Ok((module, before)) => {
                                        (native.await.map(|exe| (exe, module)), before)
                                    }
                                    Err(unbuilt) => match native.await {
                                        Ok(_) => {
                                            eprint!("{}", unbuilt.said);
                                            (Err(unbuilt.error), None)
                                        }
                                        Err(error) => (Err(error), None),
                                    },
                                },
                            };
                            outcome
                        };
                        // The program as it is now has the last word. The
                        // guess above reads source text and can be wrong;
                        // what this says replaces what was served wherever
                        // the two differ.
                        let prepared = match built {
                            // The two builds may have read different
                            // source. Serve neither; the next round has
                            // the edit that came in between.
                            Ok(_) if !unmoved() => Err(Error::msg(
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
                                    snapshot = source;
                                }
                                prepared
                            }
                            Err(error) => Err(error),
                        };
                        match (&prepared, before) {
                            (Ok(_), Some(_)) => served_early = true,
                            // The edit does not build, or its program is
                            // refused, though its handlers were served: an
                            // edit is taken whole or not at all.
                            (Err(_), Some(served)) => {
                                session.restore(served)?;
                                eprintln!(
                                    "Went back to the last version that built: this edit's handlers were being served, and its program does not build."
                                );
                            }
                            (_, None) => {}
                        }
                        prepared
                    };
                    let next = match next {
                        Ok(next) => next,
                        Err(error) => {
                            eprintln!("Local build failed.\n{error}");
                            continue;
                        }
                    };
                    if session.same_workers(&next) {
                        if session.reload(&next)? && served_early {
                            eprintln!(
                                "That edit changed the stack program too; reloaded again with what it now declares."
                            );
                        }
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
