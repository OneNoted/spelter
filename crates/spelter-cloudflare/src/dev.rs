use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use spelter::{App, Dev, DevTarget, Error, LocalState, Result};
use tokio::process::{Child, Command};

use crate::Cloudflare;
use crate::d1::Migrations;
use crate::d1::migrations::{DIGESTS, Migration, NAMES, Ran};
use crate::local::root as local_dir;
use crate::worker::Worker;

mod relay;
mod watch;

pub(crate) const RELOAD_DIR: &str = "SPELTER_WORKER_RELOAD_DIR";

spelter::contribute!(spelter::Contribution {
    name: "cloudflare",
    dev: Some(|app, dev| Box::pin(serve(app, dev))),
    backends: &[],
    commands: &[],
});

spelter::contribute!(spelter::ProviderBuild {
    name: "cloudflare",
    build: |app, stage, out| Box::pin(build(app, stage, out)),
});

async fn build(app: &App, stage: &str, out: Option<&Path>) -> Result<bool> {
    let scratch = tempfile::tempdir()?;
    let store = LocalState::new(scratch.path().join("state"));
    let live = crate::local::ROOT
        .scope(
            scratch.path().to_path_buf(),
            crate::build::LOCAL.scope(false, app.deploy_dev(stage, Cloudflare::local(), &store)),
        )
        .await?;
    let workers = live.resources_of::<Worker<()>>()?;
    if workers.is_empty() {
        return Ok(false);
    }
    let module = tokio::task::spawn_blocking(|| crate::build::build_program(false)).await??;
    let names: Vec<&str> = workers.keys().copied().collect();
    match out {
        Some(out) => {
            if out.try_exists()? {
                return Err(Error::conflict(format!(
                    "{} already exists. Choose a new directory",
                    out.display()
                )));
            }
            for (path, bytes) in module.read_dir()? {
                let dest = out.join(path);
                std::fs::create_dir_all(dest.parent().unwrap())?;
                std::fs::write(dest, bytes)?;
            }
            eprintln!(
                "Built the module of {} into {}",
                names.join(", "),
                out.display()
            );
        }
        None => eprintln!(
            "Built the module of {} at {}",
            names.join(", "),
            module.path.display()
        ),
    }
    Ok(true)
}

fn state(root: &Path) -> LocalState {
    LocalState::new(root.join("dev/state"))
}

async fn prepare(app: &App, stage: &str, first: Option<&str>) -> Result<Vec<String>> {
    let keys = local_dir().join("dev");
    let root = std::env::var_os(RELOAD_DIR)
        .map_or_else(local_dir, |dir| std::path::PathBuf::from(dir).join("local"));
    let directory = root.join("dev");
    let live = crate::local::ROOT
        .scope(
            root.clone(),
            crate::build::LOCAL.scope(
                true,
                app.deploy_dev_cached_in(stage, Cloudflare::local(), &directory, &keys),
            ),
        )
        .await?;
    let workers = live.resources_of::<Worker<()>>()?;
    if workers.is_empty() {
        return Err(Error::invalid("the stack declares no Worker to run"));
    }
    if let Some(id) = first
        && !workers.contains_key(id)
    {
        return Err(Error::invalid(format!("the stack has no Worker {id:?}")));
    }
    // Wrangler serves the first configuration on the port and reaches the
    // others through their bindings.
    // https://developers.cloudflare.com/workers/local-development/multi-workers/#single-dev-command
    let mut ordered: Vec<_> = workers.into_iter().collect();
    ordered.sort_by_key(|(id, attrs)| (Some(*id) != first, !attrs.public, id.to_string()));
    let subscriptions = live.resources_of::<crate::workflows::Subscription>()?;
    crate::workflows::unheard(subscriptions.keys().map(|id| id.as_ref()))
        .iter()
        .for_each(|line| eprintln!("{line}"));
    let configs = ordered
        .into_iter()
        .map(|(id, attrs)| {
            attrs.config.ok_or_else(|| {
                Error::invalid(format!("the Worker {id} has no local configuration"))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    seed(&root, &configs).await?;
    seed_flags(&root, &configs).await?;
    Ok(configs)
}

/// Gives local Wrangler the declared flags. Rules someone gave them there
/// stay, and a flag that did not change is left alone.
// https://developers.cloudflare.com/flagship/configuration/#local-development
async fn seed_flags(root: &Path, configs: &[String]) -> Result<()> {
    let Some(dir) = configs.first().and_then(|first| Path::new(first).parent()) else {
        return Ok(());
    };
    let mut apps = std::collections::BTreeSet::new();
    for config in configs {
        let config: serde_json::Value = serde_json::from_slice(&std::fs::read(config)?)?;
        let bound = config["flagship"].as_array().into_iter().flatten();
        apps.extend(bound.filter_map(|app| Some(app["app_id"].as_str()?.to_owned())));
    }
    if apps.is_empty() {
        return Ok(());
    }
    let record = dir.join(".wrangler").join("spelter-flags.json");
    let mut given: BTreeMap<String, serde_json::Value> = (std::fs::read(&record)
        .ok())
    .and_then(|kept| serde_json::from_slice(&kept).ok())
    .unwrap_or_default();
    let home = tempfile::tempdir()?;
    for app in apps {
        for flag in crate::local::kept_flags(root, &app)? {
            let key = flag["key"].as_str().unwrap_or_default();
            let place = format!("{app}/{key}");
            if given.get(&place) == Some(&flag) {
                continue;
            }
            let run = async |verb: &str, value: &str| {
                let mut wrangler = wrangler_in(dir, home.path());
                wrangler
                    .args(["flagship", "flags", verb, &app, key, "--local"])
                    .args(["--type", flag["type"].as_str().unwrap_or_default()])
                    .args(["--default", flag["default"].as_str().unwrap_or_default()])
                    .stdin(Stdio::null());
                for named in flag["values"].as_array().into_iter().flatten() {
                    wrangler.arg(format!("{value}={}", named.as_str().unwrap_or_default()));
                }
                wrangler.output().await.map_err(wrangler_error)
            };
            let made = run("create", "--variation").await?;
            if !made.status.success() {
                let updated = run("update", "--set-variation").await?;
                if !updated.status.success() {
                    return Err(Error::msg(format!(
                        "local Wrangler did not take the flag {key}: {}",
                        String::from_utf8_lossy(&updated.stderr).trim()
                    )));
                }
            }
            given.insert(place, flag);
        }
    }
    std::fs::create_dir_all(dir.join(".wrangler"))?;
    std::fs::write(record, serde_json::to_vec(&given)?)?;
    Ok(())
}

fn migrated(root: &Path, configs: &[String]) -> Result<Vec<(String, String, Migrations)>> {
    let mut found = BTreeMap::new();
    for config in configs {
        let document: serde_json::Value = serde_json::from_slice(&std::fs::read(config)?)?;
        for database in document["d1_databases"].as_array().into_iter().flatten() {
            let id = database["database_id"].as_str().unwrap_or_default();
            if let Some(migrations) = crate::local::kept_migrations(root, id)? {
                found.insert(id.to_owned(), (config.clone(), migrations));
            }
        }
    }
    let found = found.into_iter();
    Ok(found
        .map(|(id, (config, files))| (config, id, files))
        .collect())
}

async fn migrate(
    root: &Path,
    configs: &[String],
    known: &mut BTreeMap<String, Migrations>,
) -> Result<()> {
    let first = configs
        .first()
        .and_then(|config| watch::worker_name(Path::new(config)));
    let session = crate::local::worker_config(
        &std::path::absolute(local_dir())?,
        first.unwrap_or_default(),
    );
    let kept = session.with_file_name(".wrangler").join("state");
    let scratch = tempfile::tempdir()?;
    for (config, id, migrations) in migrated(root, configs)? {
        if known.get(&id) == Some(&migrations) {
            continue;
        }
        let run = async |sql: String| -> Result<std::result::Result<Vec<u8>, String>> {
            let path = scratch.path().join("migrations.sql");
            std::fs::write(&path, sql)?;
            let done = wrangler_in(session.parent().unwrap(), scratch.path())
                .args(["d1", "execute", &id, "--local", "--yes", "--json"])
                .args(["--config", &config])
                .args(["--file".as_ref(), path.as_os_str()])
                .args(["--persist-to".as_ref(), kept.as_os_str()])
                .stdin(Stdio::null())
                .output()
                .await
                .map_err(wrangler_error)?;
            let said = [done.stderr, done.stdout.clone()].concat();
            let said = String::from_utf8_lossy(&said).trim().to_owned();
            Ok(done.status.success().then_some(done.stdout).ok_or(said))
        };
        let unread = |said: String| {
            Error::msg(format!(
                "local Wrangler did not say which migrations ran: {said}"
            ))
        };
        let asked =
            "SELECT name, digest FROM d1_migrations LEFT JOIN spelter_migrations USING (name);";
        let answer = run([NAMES, DIGESTS, asked].join("\n"))
            .await?
            .map_err(unread)?;
        let answer: Vec<serde_json::Value> = serde_json::from_slice(&answer)?;
        let rows = answer.last().and_then(|last| last["results"].as_array());
        let rows = rows.map_or(&[][..], Vec::as_slice);
        let ran = Ran::of(rows, rows);
        migrations.keep(&ran).map_err(|error| {
            let said = format!(
                "{error}. Or delete {}, all local data of this session, to begin anew",
                kept.display()
            );
            Error::invalid(said)
        })?;
        if let Some(taken) = migrations.take(&ran) {
            run(taken).await?.map_err(unread)?;
        }
        let mut files = migrations.read()?;
        files.retain(|file| !ran.names.contains(&file.name));
        let all: Vec<_> = files.iter().map(Migration::recorded).collect();
        let together = files.len() > 1 && run(all.join("\n;\n")).await?.is_ok();
        for file in files {
            let name = format!("{}/{}", migrations.directory, file.name);
            if !together && let Err(said) = run(file.recorded()).await? {
                return Err(Error::msg(format!(
                    "{name} failed on the local database and left nothing behind: {said}"
                )));
            }
            eprintln!("Ran {name} on the local database");
        }
        known.insert(id, migrations);
    }
    Ok(())
}

// Without --remote, Wrangler keeps the secret unencrypted in the project's local data directory.
// https://developers.cloudflare.com/workers/wrangler/commands/secrets-store/
async fn seed(root: &Path, configs: &[String]) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let Some(dir) = configs.first().and_then(|first| Path::new(first).parent()) else {
        return Ok(());
    };
    let home = tempfile::tempdir()?;
    for config in configs {
        let config: serde_json::Value = serde_json::from_slice(&std::fs::read(config)?)?;
        for secret in config["secrets_store_secrets"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let store = secret["store_id"].as_str().unwrap_or_default();
            let name = secret["secret_name"].as_str().unwrap_or_default();
            let Some(mut value) = crate::local::kept_secret(root, store, name)? else {
                continue;
            };
            value.push(b'\n');
            let kept = dir.join(".wrangler");
            std::fs::create_dir_all(&kept)?;
            let owner_only = std::os::unix::fs::PermissionsExt::from_mode(0o700);
            std::fs::set_permissions(&kept, owner_only)?;
            let mut wrangler = wrangler_in(dir, home.path());
            wrangler
                .args(["secrets-store", "secret", "create", store])
                .args(["--name", name, "--scopes", "workers"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            let mut child = wrangler.spawn().map_err(wrangler_error)?;
            let mut stdin = child.stdin.take().expect("piped");
            stdin.write_all(&value).await?;
            drop(stdin);
            let done = child.wait_with_output().await?;
            if !done.status.success() {
                return Err(Error::msg(format!(
                    "local Wrangler did not keep the Secrets Store secret {name}: {}",
                    String::from_utf8_lossy(&done.stderr).trim()
                )));
            }
        }
    }
    Ok(())
}

async fn serve(app: &App, dev: Dev) -> Result<()> {
    let first = match &dev.target {
        DevTarget::Stack { function, .. } | DevTarget::Prepare { function } => function.clone(),
        DevTarget::Command { .. } => None,
    };
    let configs = prepare(app, &dev.stage, first.as_deref()).await?;
    if !matches!(dev.target, DevTarget::Prepare { .. }) {
        for config in &configs {
            let config = serde_json::from_slice(&std::fs::read(config)?)?;
            unpresented(&config)
                .iter()
                .for_each(|line| eprintln!("{line}"));
        }
    }
    let mut known = BTreeMap::new();
    let (program, args) = match dev.target {
        DevTarget::Prepare { .. } => {
            println!("{}", serde_json::to_string(&configs)?);
            return Ok(());
        }
        DevTarget::Stack { function, port } => {
            migrate(&local_dir(), &configs, &mut known).await?;
            return watch::serve(configs, app.name(), &dev.stage, (function, port), known).await;
        }
        DevTarget::Command { program, args } => (program, args),
    };
    migrate(&local_dir(), &configs, &mut known).await?;
    let home = tempfile::tempdir()?;
    let mut server = local_server(&configs, 0, home.path())?;
    let ready = relay::relay(&mut server, relay::schedules(&configs));
    let result = tokio::select! {
        result = run_command(&mut server, ready, dev.stage, program, args) => result,
        signal = spelter::shutdown_signal() => signal,
    };
    stop(&mut server).await?;
    result
}

fn unpresented(config: &serde_json::Value) -> Vec<String> {
    let worker = config["vars"]["SPELTER_FUNCTION"]
        .as_str()
        .unwrap_or_default();
    let bindings = config["mtls_certificates"].as_array().into_iter().flatten();
    bindings
        .map(|binding| {
            let name = binding["binding"].as_str().unwrap_or_default();
            format!(
                "local Wrangler cannot present the client certificate of the mTLS binding {name} of the Worker {worker}, so a request through it fails here and works once deployed"
            )
        })
        .collect()
}

async fn run_command(
    server: &mut Child,
    ready: tokio::sync::oneshot::Receiver<u16>,
    stage: String,
    program: std::ffi::OsString,
    args: Vec<std::ffi::OsString>,
) -> Result<()> {
    let port = tokio::time::timeout(Duration::from_secs(60), ready)
        .await
        .map_err(|_| Error::msg("timed out waiting for Wrangler"))?
        .map_err(|_| Error::msg("Wrangler stopped before it was ready"))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env_remove("SPELTER_CARGO_LAUNCHER")
        .env("SPELTER_STAGE", stage)
        .env("SPELTER_URL", format!("http://127.0.0.1:{port}"))
        .kill_on_drop(true);
    tokio::select! {
        result = command.status() => result.map_err(Error::from).and_then(status),
        _ = server.wait() => Err(Error::msg("Wrangler stopped during the dev command")),
    }
}

fn status(result: std::process::ExitStatus) -> Result<()> {
    if !result.success() {
        return Err(Error::msg(format!("dev process exited with {result}")));
    }
    Ok(())
}

pub(crate) fn wrangler_error(error: std::io::Error) -> Error {
    Error::msg(format!(
        "Could not start wrangler ({error}). Run npm install -g wrangler@4"
    ))
}

// Wrangler takes an account, a login and its settings from the environment and from HOME.
// https://developers.cloudflare.com/workers/wrangler/system-environment-variables/
const ENVIRONMENT_WRANGLER_IS_GIVEN: [&str; 16] = [
    "PATH",
    "SYSTEMROOT",
    "TMP",
    "TEMP",
    "TMPDIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "NODE_EXTRA_CA_CERTS",
    "CHROME_DEVEL_SANDBOX",
    "DOCKER_HOST",
    DOCKER,
    DOCKER_SOCKET,
];

// Wrangler starts Chrome without its sandbox where CI is set, even to false.
// https://github.com/cloudflare/workers-sdk/blob/main/packages/miniflare/src/plugins/browser-rendering/launch.ts
fn means_yes(ci: &std::ffi::OsStr) -> bool {
    let ci = ci.to_string_lossy().trim().to_ascii_lowercase();
    !matches!(ci.as_str(), "" | "0" | "false" | "no" | "off")
}

const DOCKER: &str = "WRANGLER_DOCKER_BIN";
const DOCKER_SOCKET: &str = "WRANGLER_DOCKER_HOST";

// It names the engine `docker context use` chose, which Wrangler asks Docker for.
// https://docs.docker.com/engine/manage-contexts/
fn docker_config() -> Option<std::path::PathBuf> {
    std::env::var_os("DOCKER_CONFIG")
        .map(std::path::PathBuf::from)
        .or_else(|| Some(std::env::home_dir()?.join(".docker")))
        .filter(|dir| dir.is_dir())
}

/// Asks the engine Wrangler will use, whose address of its own comes first and
/// which is not given a context by name.
fn info(docker: &std::ffi::OsStr, socket: Option<std::ffi::OsString>) -> std::process::Command {
    let mut info = std::process::Command::new(docker);
    info.arg("info").stdin(Stdio::null());
    info.env_remove("DOCKER_CONTEXT");
    info.envs(socket.map(|socket| ("DOCKER_HOST", socket)));
    info
}

/// Why no container runs here, if a configuration has one and no engine
/// answers.
fn uncontained(configs: &[String]) -> Option<String> {
    let contains = |config: &String| {
        let config = std::fs::read(config).ok()?;
        let config: serde_json::Value = serde_json::from_slice(&config).ok()?;
        config.get("containers").map(drop)
    };
    configs.iter().find_map(contains)?;
    let docker = std::env::var_os(DOCKER).unwrap_or_else(|| "docker".into());
    let said = match info(&docker, std::env::var_os(DOCKER_SOCKET)).output() {
        Ok(output) if output.status.success() => return None,
        Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        Err(error) => error.to_string(),
    };
    Some(format!(
        "No container runs in this session, since `{} info` failed: {said}. Start Docker, or set DOCKER_HOST to the socket of another engine, and start again",
        docker.to_string_lossy()
    ))
}

// Wrangler keeps the Chrome of a browser binding here, and nothing of an account.
// https://github.com/cloudflare/workers-sdk/blob/main/packages/workers-utils/src/global-wrangler-config-path.ts
fn cache_home() -> Option<std::path::PathBuf> {
    let set = std::env::var_os("XDG_CACHE_HOME").map(std::path::PathBuf::from);
    let usual = match cfg!(target_os = "macos") {
        true => "Library/Caches",
        false => ".cache",
    };
    set.filter(|dir| dir.is_absolute())
        .or_else(|| Some(std::env::home_dir()?.join(usual)))
}

fn wrangler_in(dir: &Path, home: &Path) -> Command {
    let mut wrangler = Command::new("wrangler");
    let passed = ENVIRONMENT_WRANGLER_IS_GIVEN
        .iter()
        .filter_map(|key| Some((key, std::env::var_os(key)?)));
    wrangler
        .env_clear()
        .envs(passed)
        .envs(
            std::env::var_os("CI")
                .filter(|ci| means_yes(ci))
                .map(|ci| ("CI", ci)),
        )
        .envs(cache_home().map(|dir| ("XDG_CACHE_HOME", dir)))
        .envs(docker_config().map(|dir| ("DOCKER_CONFIG", dir)))
        .env("HOME", home)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("CLOUDFLARE_CF_FETCH_ENABLED", "false")
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_HIDE_BANNER", "true")
        .kill_on_drop(true);
    wrangler
}

fn local_server(configs: &[String], port: u16, home: &Path) -> Result<Child> {
    let mut wrangler = wrangler_in(Path::new(&configs[0]).parent().unwrap(), home);
    #[cfg(unix)]
    wrangler.process_group(0);
    wrangler
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    wrangler.args([
        "dev",
        "--local",
        "--ip",
        "127.0.0.1",
        "--port",
        &port.to_string(),
    ]);
    for config in configs {
        wrangler.arg("--config").arg(config);
    }
    if let Some(said) = uncontained(configs) {
        eprintln!("{said}");
        wrangler.arg("--enable-containers=false");
    }
    wrangler.spawn().map_err(wrangler_error)
}

// Wrangler's npm launcher spawns the actual server. Killing only the
// launcher can leave workerd listening after a test or during a restart.
// https://github.com/cloudflare/workers-sdk/blob/b1ced56e11378efe3742c6eb51f96e70d572f0a4/packages/wrangler/bin/wrangler.js#L20-L36
async fn stop(server: &mut Child) -> Result<()> {
    if server.try_wait()?.is_some() {
        return Ok(());
    }
    #[cfg(unix)]
    if let Some(group) = server
        .id()
        .and_then(|id| rustix::process::Pid::from_raw(id as i32))
    {
        use rustix::process::{Signal, kill_process_group};
        let _ = kill_process_group(group, Signal::TERM);
        if let Ok(status) = tokio::time::timeout(Duration::from_secs(5), server.wait()).await {
            status?;
            return Ok(());
        }
        let _ = kill_process_group(group, Signal::KILL);
    }
    #[cfg(windows)]
    if let Some(id) = server.id() {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &id.to_string()])
            .status()
            .await;
    }
    server.kill().await?;
    Ok(())
}

#[cfg(test)]
mod unpresented_tests {
    #[test]
    fn local_development_says_which_mtls_binding_it_cannot_present() {
        let config = serde_json::json!({
            "vars": {"SPELTER_FUNCTION": "Api"},
            "mtls_certificates": [{"binding": "ORIGIN", "certificate_id": "abc"}],
        });
        assert_eq!(
            super::unpresented(&config),
            [
                "local Wrangler cannot present the client certificate of the mTLS binding ORIGIN of the Worker Api, so a request through it fails here and works once deployed"
            ]
        );
        assert!(super::unpresented(&serde_json::json!({"vars": {}})).is_empty());
    }
}

#[cfg(test)]
mod tests {
    use spelter::testing::{Canary, SECRET_CANARY};
    use spelter::{Artifact, LocalState, Options, Stack};

    use crate::secrets_store::{ManagedSecret, Read, Store};
    use crate::worker::{Request, Response, Worker};

    spelter::declare! {
        Keys: Store = Store::new("Keys").name("default_secrets_store");
        Stripe: ManagedSecret = |cx: &Scope| {
            ManagedSecret::new("Stripe", cx.resolve::<Keys>().id.clone(), Canary)
        };
    }

    #[derive(spelter::Bindings)]
    struct Billing {
        stripe: Read<Stripe>,
    }

    async fn charge(billing: &Billing, _: Request) -> spelter::Result<Response> {
        let key = billing.stripe.get().await?;
        Ok(Response::ok(key.expose().clone()))
    }

    const READS_ITS_SECRET: &str =
        "export default { async fetch(_, env) { return new Response(await env.STRIPE.get()); } }";

    async fn deploy_locally(root: &std::path::Path, keep: bool) -> spelter::Deployment {
        use spelter::Bindings;
        let module = root.join("module");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("index.js"), READS_ITS_SECRET).unwrap();
        let evidence = crate::build::evidence(&<Billing as Bindings<Worker>>::CONTRACT);
        std::fs::write(module.join("index_bg.wasm"), evidence).unwrap();
        let module = Artifact::from_path(&module).unwrap();
        let store = LocalState::new(root.join("state"));
        let app = Stack::new("web").program(move |cx| async move {
            cx.lookup(Keys);
            if keep {
                cx.add(Worker::new("Billing").handler(charge));
            }
            Ok(())
        });
        let deploy = app.deploy_dev("dev", crate::Cloudflare::local(), &store);
        crate::local::ROOT
            .scope(
                root.to_path_buf(),
                crate::build::PREBUILT.scope(module, deploy),
            )
            .await
            .unwrap()
    }

    fn files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            match path.is_dir() {
                true => all.extend(files(&path)),
                false => all.push(path),
            }
        }
        all
    }

    #[tokio::test]
    async fn a_worker_bound_to_a_managed_secret_runs_locally_with_its_value_kept_apart() {
        let dir = tempfile::tempdir().unwrap();
        let deployed = deploy_locally(dir.path(), true).await;
        let workers = deployed.resources_of::<Worker<()>>().unwrap();
        let config = workers["Billing"].config.clone().unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        let secret = deployed.resources_of::<ManagedSecret>().unwrap()["Stripe"].clone();
        assert_eq!(
            config["secrets_store_secrets"],
            serde_json::json!([{"binding": "STRIPE", "store_id": secret.store_id, "secret_name": secret.name}])
        );
        let holding: Vec<_> = files(dir.path())
            .into_iter()
            .filter(|path| {
                std::fs::read(path)
                    .unwrap()
                    .windows(SECRET_CANARY.len())
                    .any(|w| w == SECRET_CANARY.as_bytes())
            })
            .collect();
        let kept = crate::local::kept_secret(dir.path(), &secret.store_id, &secret.name).unwrap();
        assert_eq!(kept.as_deref(), Some(SECRET_CANARY.as_bytes()));
        assert_eq!(holding.len(), 1, "{holding:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&holding[0]).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        deploy_locally(dir.path(), false).await;
        let kept = crate::local::kept_secret(dir.path(), &secret.store_id, &secret.name).unwrap();
        assert!(kept.is_none());
    }

    #[test]
    fn wrangler_keeps_its_chrome_between_sessions_and_is_told_of_ci_only_where_it_is() {
        let home = tempfile::tempdir().unwrap();
        let wrangler = super::wrangler_in(home.path(), home.path());
        let given = |name: &str| {
            let mut all = wrangler.as_std().get_envs();
            let (_, value) = all.find(|(key, _)| *key == name)?;
            value.map(std::ffi::OsStr::to_owned)
        };
        assert_eq!(given("HOME").as_deref(), Some(home.path().as_os_str()));
        let cache = std::path::PathBuf::from(given("XDG_CACHE_HOME").unwrap());
        assert!(cache.is_absolute() && !cache.starts_with(home.path()));
        let ci = std::env::var_os("CI").filter(|ci| super::means_yes(ci));
        assert_eq!(given("CI"), ci);
        for (value, yes) in [
            ("true", true),
            ("1", true),
            ("False", false),
            ("0", false),
            ("", false),
        ] {
            assert_eq!(super::means_yes(value.as_ref()), yes, "{value}");
        }
    }

    #[tokio::test]
    #[ignore = "runs local Wrangler. Use scripts/check edge"]
    async fn a_worker_reads_its_managed_secret_under_local_wrangler() {
        let dir = tempfile::tempdir().unwrap();
        let deployed = deploy_locally(dir.path(), true).await;
        let workers = deployed.resources_of::<Worker<()>>().unwrap();
        let configs = vec![workers["Billing"].config.clone().unwrap()];
        super::seed(dir.path(), &configs).await.unwrap();
        let kept = std::path::Path::new(&configs[0]);
        let kept = kept.parent().unwrap().join(".wrangler");
        let mode = std::fs::metadata(&kept).unwrap().permissions();
        let mode = std::os::unix::fs::PermissionsExt::mode(&mode);
        assert_eq!(mode & 0o777, 0o700);
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let home = tempfile::tempdir().unwrap();
        let mut server = super::local_server(&configs, port, home.path()).unwrap();
        let url = format!("http://127.0.0.1:{port}/");
        let mut read = None;
        for _ in 0..120 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if let Ok(answer) = reqwest::get(&url).await {
                read = Some(answer.text().await.unwrap());
                break;
            }
        }
        super::stop(&mut server).await.unwrap();
        assert_eq!(read.as_deref(), Some(SECRET_CANARY));
    }

    #[test]
    fn the_engine_asked_is_the_one_wrangler_uses() {
        let socket = |own: Option<&str>| {
            let info = super::info("docker".as_ref(), own.map(Into::into));
            assert!(
                info.get_envs()
                    .any(|set| set == ("DOCKER_CONTEXT".as_ref(), None))
            );
            let mut set = info.get_envs();
            set.find_map(|(name, socket)| socket.filter(|_| name == "DOCKER_HOST").map(Into::into))
        };
        let own = "unix:///run/podman.sock";
        assert_eq!(socket(Some(own)), Some(std::ffi::OsString::from(own)));
        assert_eq!(socket(None), None);
    }

    #[tokio::test]
    #[ignore = "runs local Wrangler. Use scripts/check edge"]
    async fn a_changed_flag_keeps_the_rules_local_wrangler_has_for_it() {
        const APP: &str = "bb11cffc74f555f9e36b226c723c41af";
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("worker");
        std::fs::create_dir(&dir).unwrap();
        let config = dir.join("wrangler.json");
        let bound =
            serde_json::json!({"name": "api", "flagship": [{"binding": "FLAGS", "app_id": APP}]});
        std::fs::write(&config, bound.to_string()).unwrap();
        let configs = vec![config.to_str().unwrap().to_owned()];
        let seed = async |colour: &str| {
            let flag = serde_json::json!({
                "key": "colour", "type": "string", "default": "default",
                "values": [format!("default={colour}"), "warm=red".to_owned()],
            });
            let kept = async { crate::local::keep_flag(APP, "colour", &flag) };
            let kept = crate::local::ROOT.scope(root.path().to_path_buf(), kept);
            kept.await.unwrap();
            super::seed_flags(root.path(), &configs).await.unwrap();
        };
        let home = tempfile::tempdir().unwrap();
        let wrangler = async |args: &[&str]| {
            let mut wrangler = super::wrangler_in(&dir, home.path());
            wrangler.args(["flagship", "flags"]).args(args);
            let ran = wrangler.args(["--local", "--json"]).output().await.unwrap();
            assert!(
                ran.status.success(),
                "{}",
                String::from_utf8_lossy(&ran.stderr)
            );
            serde_json::from_slice::<serde_json::Value>(&ran.stdout).unwrap()
        };
        seed("blue").await;
        let rule = "serve=warm; when=country equals SE";
        let ruled = wrangler(&["update", APP, "colour", "--add-rule", rule]).await;
        seed("green").await;
        let now = wrangler(&["get", APP, "colour"]).await;
        assert_eq!(
            now["variations"],
            serde_json::json!({"default": "green", "warm": "red"})
        );
        assert_eq!(now["rules"], ruled["rules"]);
        assert_eq!(now["rules"][0]["serve_variation"], "warm");
    }

    #[tokio::test]
    async fn a_stack_without_a_worker_has_nothing_to_build() {
        let out = tempfile::tempdir().unwrap();
        let app = Stack::new("stores")
            .key_source_with(|| -> spelter::LocalKey {
                panic!("constructed a deployment key source during build")
            })
            .program(|cx| async move {
                cx.add(crate::kv::Namespace::new("Notes"));
                Ok(())
            });
        let error = app
            .build(&Options::stage("prod"), Some(&out.path().join("release")))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("this stack has nothing to build"), "{error}");
        assert!(error.contains("the module of a stack's Workers"), "{error}");
        assert!(!out.path().join("release").exists());
    }
}
