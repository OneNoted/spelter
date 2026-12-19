"""Edit a disposable application while its original dev URL serves requests."""
import json
import os
import re
import shutil
import signal
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

from local_services import handle_cancellation

ROOT = Path(__file__).resolve().parents[1]
APP = """use spelter::prelude::*;
use spelter_cloudflare::{ai, cron, kv, worker::{Request, Response, Worker}};

vars! {
    pub Enabled: bool = false;
}

secret! {
    pub Token = "RELOAD_TOKEN";
}

spelter::declare! {
    pub Pages: kv::Namespace = kv::Namespace::new("Pages");
    pub Site: Worker<SiteDeps> = Worker::new("Site").handler(fetch).public().handler(tick).cron("0 5 * * *");
}

#[derive(Bindings)]
pub struct SiteDeps {
    pub enabled: Var<Enabled>,
    pub token: SecretValue<Token>,
    pub pages: kv::Store<Pages>,
    pub ai: ai::Run,
}

async fn fetch(deps: &SiteDeps, request: Request) -> Result<Response> {
    if request.path() == "/token" {
        return Ok(Response::ok(deps.token.expose().to_string()));
    }
    if request.path() == "/infer" {
        return Ok(Response::ok(deps.ai.model("fixture").prompt("test").await?));
    }
    if request.path() == "/store" {
        deps.pages.put("page", "local page").await?;
        return Ok(Response::ok("stored"));
    }
    if request.path() == "/read" {
        return Ok(Response::ok(deps.pages.get("page").await?.unwrap_or_default()));
    }
    Ok(Response::ok(deps.enabled.to_string()))
}

async fn tick(_deps: &SiteDeps, tick: cron::Tick) -> Result<()> {
    bail!("the {} tick failed", tick.cron)
}

pub async fn stack(cx: Scope) -> Result<Outputs> {
    let site = cx.add(Site);
    Ok(outputs! { worker: site.name })
}
"""
ENTRY = """use spelter::{App, Stack};

fn main() -> App {
    Stack::new("reload").program(reload::stack)
}
"""


def exercise(root):
    (root / "src").mkdir()
    handler = root / "src/lib.rs"
    stack = root / "src/main.rs"
    handler.write_text(APP)
    stack.write_text(ENTRY)
    (root / ".dev.vars").write_text("ENABLED=true\n")
    # One crate, one main: no library type, no target tables, no worker.
    (root / "Cargo.toml").write_text(f"""
[workspace]
[package]
name = "reload"
version = "0.0.0"
edition = "2024"
[dependencies]
spelter = {{path = {json.dumps(str(ROOT / "crates/spelter"))}}}
spelter-cloudflare = {{path = {json.dumps(str(ROOT / "crates/spelter-cloudflare"))}}}
""")
    # Use the same already-fetched dependency versions as Edge Notes.
    shutil.copyfile(ROOT / "Cargo.lock", root / "Cargo.lock")
    env = dict(os.environ, SPELTER_DIR=str(root / ".spelter"), CARGO_PROFILE_DEV_DEBUG="0")
    fixture = root / "data/replies"
    fixture.parent.mkdir()
    env["SPELTER_AI_FIXTURES"] = str(fixture)
    env["RELOAD_TOKEN"] = "exported"

    def reply(value):
        trial = fixture.with_suffix(".tmp")
        trial.write_text(json.dumps({"calls": [
            {"model": "fixture", "input": {"prompt": "test"}, "output": {"response": value}},
        ]}))
        trial.replace(fixture)

    reply("original")
    for key in ["SPELTER_CARGO_LAUNCHER", "SPELTER_FUNCTION", "CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"]:
        env.pop(key, None)
    subprocess.run(["cargo", "build", "--quiet", "--offline", "--bin", "reload"],
                   env=env, cwd=root, check=True)
    binary = root / "target/debug/reload"

    def prepare():
        config, = json.loads(subprocess.check_output(
            [binary, "dev", "--prepare"], cwd=root, env=env))
        return Path(config)

    prepared = prepare()
    initial_config = prepared.read_bytes()
    assert Path(json.loads(initial_config)["main"]).is_file()
    log = root / "dev.log"
    http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with log.open("w") as stream:
        server = subprocess.Popen(
            [binary, "dev", "--port", "0"],
            env=env, cwd=root, start_new_session=True, stdout=stream, stderr=stream,
        )
        try:
            def wait(check, timeout=60):
                deadline = time.monotonic() + timeout
                while server.poll() is None and time.monotonic() < deadline:
                    if value := check():
                        return value
                    time.sleep(0.2)
                raise SystemExit(f"Worker did not reload.\n{log.read_text()[-6000:]}")

            ready = r"Ready on (http://127\.0\.0\.1:[0-9]+)"
            url = wait(lambda: re.search(ready, log.read_text()), 300).group(1)

            failures = []

            def get(path=""):
                try:
                    with http.open(url + path, timeout=15) as res:
                        return res.read()
                except (OSError, urllib.error.URLError) as error:
                    failures.append(repr(error))
                    return None

            def transition(old, new, path=""):
                deadline = time.monotonic() + 60
                while time.monotonic() < deadline:
                    body = get(path)
                    if body == new:
                        return
                    if body != old:
                        raise SystemExit(
                            f"Worker stopped serving during reload from {old!r} to {new!r}. "
                            f"Received {body!r} ({failures[-1] if body is None else 'an answer'}).\n"
                            f"{log.read_text()[-1500:]}"
                        )
                    time.sleep(0.025)
                raise SystemExit(f"Worker did not switch to {new!r}.\n{log.read_text()[-1500:]}")

            wait(lambda: get() == b"false")
            # A failing schedule fails: `dev` says how to run it, and the
            # run reports the handler's error rather than a success.
            advice = wait(lambda: re.search(r"curl -X POST '([^']+)'.*-d '([^']+)'", log.read_text()))
            run = urllib.request.Request(advice.group(1), data=advice.group(2).encode(),
                                         headers={"content-type": "application/json"}, method="POST")
            with http.open(run, timeout=10) as response:
                outcome = json.load(response)["result"]["outcome"]
            if outcome == "ok":
                raise SystemExit("A failed scheduled handler was reported as a success.")
            wait(lambda: "the scheduled handler failed: the 0 5 * * * tick failed" in log.read_text())
            builds = root / "target/spelter/workers"
            dev_key = root / ".spelter/dev/dev.key"
            key = dev_key.read_bytes()
            assert not list(builds.rglob("dev.key")), "a reload copied the dev key"
            initial = set(builds.rglob("index_bg.wasm"))
            assert len(initial) == 1
            assert get("/infer") == b"original"
            reply("changed")
            transition(b"original", b"changed", "/infer")
            assert prepared.read_bytes() == initial_config, "a live edit replaced a prepared Worker"
            fixture.write_text("{")
            wait(lambda: "invalid SPELTER_AI_FIXTURES" in log.read_text())
            assert get("/infer") == b"changed"
            reply("original")
            transition(b"changed", b"original", "/infer")
            assert get("/read") == b"" and get("/store") == b"stored"
            wait(lambda: get("/read") == b"local page")
            handler.write_text(APP.replace("Enabled: bool = false", "Enabled: bool = true"))
            transition(b"false", b"true")
            assert get("/token") == b"exported", "a reload lost a secret exported in the environment"
            # This compiles on each target, but the two builds declare
            # different bindings. The module is refused before Wrangler sees it.
            handler.write_text(APP.replace("Enabled: bool = false", "Enabled: bool = true").replace(
                "    pub ai: ai::Run,\n", "    pub ai: ai::Run,\n    #[cfg(target_arch = \"wasm32\")]\n    pub other: Var<Enabled>,\n"))
            wait(lambda: "Worker bindings differ" in log.read_text())
            if get() != b"true":
                raise SystemExit("A rejected edit disturbed the previous handler.")
            handler.write_text(APP.replace("Enabled: bool = false", "Enabled: bool = true")
                               .replace("Ok(Response::ok(deps.enabled.to_string()))",
                                        'Ok(Response::ok(format!("edited {}", *deps.enabled)))'))
            transition(b"true", b"edited true")
            said = len(log.read_text())
            answer = "Ok(Response::ok(deps.enabled.to_string()))"
            assert answer in APP, "the program this test edits no longer has the line it replaces"
            handler.write_text(APP.replace("Enabled: bool = false", "Enabled: bool = true")
                               .replace(answer,
                                        'let pages = core::arch::wasm32::memory_size(0);\n'
                                        '    Ok(Response::ok(format!("pages {pages}")))'))
            wait(lambda: "Local build failed" in log.read_text()[said:])
            for _ in range(20):
                if get() != b"edited true":
                    raise SystemExit("An edit whose program does not build is being served.\n"
                                     + log.read_text()[-1500:])
                time.sleep(0.05)
            # Switch only the handler, then return to a previously served digest.
            handler.write_text(APP.replace("Enabled: bool = false", "Enabled: bool = true"))
            transition(b"edited true", b"true")
            handler.write_text(APP.replace("Enabled: bool = false", "Enabled: bool = true")
                               .replace("Ok(Response::ok(deps.enabled.to_string()))", 'Ok(Response::ok("body"))'))
            transition(b"true", b"body")
            handler.write_text(APP)
            transition(b"body", b"false")
            assert get("/read") == b"local page", "the local KV namespace changed on reload"
            assert not list(builds.rglob("dev.key")), "a rebuild copied the dev key"
            server.terminate()
            if server.wait(15) or get() is not None:
                raise SystemExit("The dev listener did not shut down cleanly.")
            assert set(builds.rglob("index_bg.wasm")) == initial, "reloading left intermediate bundles behind"
            assert not list(builds.rglob("dev.key")), "shutdown left a dev key behind"
            assert dev_key.read_bytes() == key
            main = Path(json.loads(prepared.read_bytes())["main"])
            assert main.is_file(), f"shutdown invalidated a prepared Worker: {main}"
            assert prepared.read_bytes() == initial_config, "a reload replaced the durable configuration"
            assert prepare() == prepared and Path(json.loads(prepared.read_bytes())["main"]).is_file()
            print("Verified prepared config isolation, KV persistence, native edits, cross-target refusal, recovery and shutdown on one URL.")
        finally:
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(15)
                except subprocess.TimeoutExpired:
                    os.killpg(server.pid, signal.SIGKILL)
                    server.wait()


if __name__ == "__main__":
    handle_cancellation()
    # A whole project builds here: keep it on disk, beside the other builds.
    scratch = ROOT / "target" / "spelter-tests"
    scratch.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="spelter-reload-", dir=scratch) as directory:
        exercise(Path(directory))
