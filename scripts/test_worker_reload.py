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
APP = """#[derive(spelter_worker::Worker)]
pub struct Site {
    pub enabled: bool,
    pub pages: spelter_worker::Kv,
    pub ai: spelter_worker::Ai,
}

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Fetch for Site {
    async fn fetch(&self, request: worker::Request, _: worker::Context) -> worker::Result<worker::Response> {
        if request.path() == "/infer" {
            return worker::Response::ok(self.ai.model("fixture").prompt("test").await?);
        }
        if request.path() == "/store" {
            self.pages.put("page", "local page")?.execute().await?;
            return worker::Response::ok("stored");
        }
        if request.path() == "/read" {
            return worker::Response::ok(self.pages.get("page").text().await?.unwrap_or_default());
        }
        worker::Response::ok(self.enabled.to_string())
    }
}
"""
ENTRY = """use spelter_cloudflare::Website;

fn main() -> Website {
    Website::new("reload", "example.org", reload::Site { enabled: false, pages: spelter_worker::Kv::new("remote-pages-must-never-be-used"), ai: spelter_worker::Ai })
}
"""


def exercise(root):
    (root / "src").mkdir()
    handler = root / "src/lib.rs"
    stack = root / "spelter.rs"
    handler.write_text(APP)
    stack.write_text(ENTRY)
    (root / ".dev.vars").write_text("ENABLED=true\n")
    (root / "Cargo.toml").write_text(f"""
[workspace]
[package]
name = "reload"
version = "0.0.0"
edition = "2024"
[lib]
crate-type = ["cdylib", "rlib"]
[[bin]]
name = "spelter"
path = "spelter.rs"
[dependencies]
spelter-worker = {{path = {json.dumps(str(ROOT / "crates/spelter-worker"))}}}
[target.'cfg(target_arch = "wasm32")'.dependencies]
worker = "0.9"
[target.'cfg(not(target_arch = "wasm32"))'.dependencies]
spelter-cloudflare = {{path = {json.dumps(str(ROOT / "crates/spelter-cloudflare"))}}}
""")
    # Use the same already-fetched dependency versions as Edge Notes.
    shutil.copyfile(ROOT / "Cargo.lock", root / "Cargo.lock")
    env = dict(os.environ, SPELTER_DIR=str(root / ".spelter"), CARGO_PROFILE_DEV_DEBUG="0")
    fixture = root / "data/replies"
    fixture.parent.mkdir()
    env["SPELTER_AI_FIXTURES"] = str(fixture)

    def reply(value):
        trial = fixture.with_suffix(".tmp")
        trial.write_text(json.dumps({"calls": [
            {"model": "fixture", "input": {"prompt": "test"}, "output": {"response": value}},
        ]}))
        trial.replace(fixture)

    reply("original")
    for key in ["SPELTER_CARGO_LAUNCHER", "SPELTER_FUNCTION", "CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"]:
        env.pop(key, None)
    subprocess.run(["cargo", "build", "--quiet", "--offline", "--bin", "spelter"],
                   env=env, cwd=root, check=True)

    def prepare():
        config, = json.loads(subprocess.check_output(
            [root / "target/debug/spelter", "dev", "--prepare"], cwd=root, env=env))
        return Path(config)

    prepared = prepare()
    initial_config = prepared.read_bytes()
    assert Path(json.loads(initial_config)["main"]).is_file()
    log = root / "dev.log"
    http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with log.open("w") as stream:
        server = subprocess.Popen(
            [root / "target/debug/spelter", "dev", "--port", "0"],
            env=env, cwd=root, start_new_session=True, stdout=stream, stderr=stream,
        )
        try:
            def wait(check, timeout=60):
                deadline = time.monotonic() + timeout
                while server.poll() is None and time.monotonic() < deadline:
                    if value := check():
                        return value
                    time.sleep(0.2)
                raise SystemExit(f"Worker did not reload.\n{log.read_text()[-2000:]}")

            ready = r"Ready on (http://127\.0\.0\.1:[0-9]+)"
            url = wait(lambda: re.search(ready, log.read_text()), 300).group(1)

            def get(path=""):
                try:
                    with http.open(url + path, timeout=2) as res:
                        return res.read()
                except (OSError, urllib.error.URLError):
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
                            f"Received {body!r}.\n{log.read_text()[-1500:]}"
                        )
                    time.sleep(0.025)
                raise SystemExit(f"Worker did not switch to {new!r}.\n{log.read_text()[-1500:]}")

            wait(lambda: get() == b"false")
            builds = root / "target/spelter/workers"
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
            stack.write_text(ENTRY.replace("enabled: false", "enabled: true"))
            transition(b"false", b"true")
            # This compiles on each target, but they describe different bindings.
            handler.write_text(APP.replace("    pub enabled:", """
    #[cfg_attr(target_arch = "wasm32", binding(name = "OTHER"))]
    pub enabled:"""))
            wait(lambda: "Worker bindings differ" in log.read_text())
            if get() != b"true":
                raise SystemExit("A rejected edit disturbed the previous handler.")
            handler.write_text(APP.replace("    pub enabled:", """
    #[binding(name = "CHANGED")]
    pub enabled:""").replace("self.enabled.to_string()", 'format!("edited {}", self.enabled)'))
            transition(b"true", b"edited true")
            # Switch only the handler, then return to a previously served digest.
            handler.write_text(APP)
            transition(b"edited true", b"true")
            handler.write_text(APP.replace("self.enabled.to_string()", '"body".to_owned()'))
            transition(b"true", b"body")
            handler.write_text(APP)
            stack.write_text(ENTRY)
            transition(b"body", b"false")
            assert get("/read") == b"local page", "the local KV namespace changed on reload"
            server.terminate()
            if server.wait(15) or get() is not None:
                raise SystemExit("The dev listener did not shut down cleanly.")
            assert set(builds.rglob("index_bg.wasm")) == initial, "reloading left intermediate bundles behind"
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
    with tempfile.TemporaryDirectory(prefix="spelter-reload-") as directory:
        exercise(Path(directory))
