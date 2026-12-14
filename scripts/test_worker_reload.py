"""Edit a disposable application while its original dev URL serves requests."""
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
APP = """#[derive(spelter_worker::Worker)]
pub struct Site {
    pub enabled: bool,
}

#[cfg(target_arch = "wasm32")]
impl spelter_worker::Fetch for Site {
    async fn fetch(&self, _: worker::Request, _: worker::Context) -> worker::Result<worker::Response> {
        worker::Response::ok(self.enabled.to_string())
    }
}
"""
ENTRY = """use spelter_cloudflare::Website;

fn main() -> Website {
    Website::new("reload", "example.org", reload::Site { enabled: false })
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
    for key in ["SPELTER_CARGO_LAUNCHER", "SPELTER_FUNCTION", "CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"]:
        env.pop(key, None)
    subprocess.run(["cargo", "build", "--quiet", "--offline", "--bin", "spelter"],
                   env=env, cwd=root, check=True)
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

            def get():
                try:
                    with http.open(url, timeout=2) as res:
                        return res.read()
                except (OSError, urllib.error.URLError):
                    return None

            wait(lambda: get() == b"false")
            stack.write_text(ENTRY.replace("enabled: false", "enabled: true"))
            wait(lambda: get() == b"true")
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
            wait(lambda: get() == b"edited true")
            handler.write_text(APP)
            stack.write_text(ENTRY)
            wait(lambda: get() == b"false")
            server.terminate()
            if server.wait(15) or get() is not None:
                raise SystemExit("The dev listener did not shut down cleanly.")
            print("Verified native edits, cross-target refusal, recovery and shutdown on one URL.")
        finally:
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(15)
                except subprocess.TimeoutExpired:
                    os.killpg(server.pid, signal.SIGKILL)
                    server.wait()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="spelter-reload-") as directory:
        exercise(Path(directory))
