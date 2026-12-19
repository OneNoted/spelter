"""Exercise the actual cargo-spelter launcher in a disposable copy of Links."""
import json
import os
import re
import shutil
import signal
import subprocess
import tempfile
import time
import tomllib
import urllib.request
from pathlib import Path

from local_services import handle_cancellation

ROOT = Path(__file__).resolve().parents[1]
APP = ROOT / "examples/links"


def fixture(root):
    shutil.copytree(APP / "src", root / "src")
    shutil.copyfile(ROOT / "Cargo.lock", root / "Cargo.lock")
    shutil.copyfile(ROOT / "rust-toolchain.toml", root / "rust-toolchain.toml")
    package = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]
    manifest = (APP / "Cargo.toml").read_text()
    for key in ("edition", "rust-version", "version", "license"):
        manifest = manifest.replace(f"{key}.workspace = true", f"{key} = {json.dumps(package[key])}")
    sdk = json.dumps(str(ROOT / "crates/spelter"))
    provider = json.dumps(str(ROOT / "crates/spelter-kubernetes"))
    manifest = manifest.replace('spelter.workspace = true', f'spelter = {{path = {sdk}}}')
    manifest = manifest.replace('"../../crates/spelter-kubernetes"', provider)
    (root / "Cargo.toml").write_text("[workspace]\n" + manifest)
    env = dict(os.environ, SPELTER_DIR=str(root / ".spelter"),
               SPELTER_KUBE_CONTEXT="not-a-context", KUBECONFIG=str(root / "unused"),
               SPELTER_KUBE_REPOSITORY="invalid.invalid/must-not-publish")
    for key in ["SPELTER_CARGO_LAUNCHER", "SPELTER_FUNCTION", "CARGO_TARGET_DIR",
                "CARGO_BUILD_BUILD_DIR", "SPELTER_KIND_ARCHIVE"]:
        env.pop(key, None)
    subprocess.run(["cargo", "tree", "--offline", "--depth", "0"],
                   cwd=root, env=env, check=True, stdout=subprocess.DEVNULL)
    return env


def contracts(root, env):
    """The pod's binary is this program without the deployer. A project whose
    cargo config keeps the runtime flag from the compiler is refused while
    planning, before anything is deployed, and without a Kubernetes client."""
    offline = dict(env)
    offline.pop("SPELTER_KUBE_REPOSITORY", None)
    config = root / ".cargo/config.toml"
    config.parent.mkdir()
    # cargo takes target flags instead of the build flags Spelter adds to.
    config.write_text("[target.'cfg(target_env = \"musl\")']\nrustflags = [\"-Cdebuginfo=0\"]\n")
    try:
        result = subprocess.run(
            ["cargo-spelter", "document", "--closed", "--stage", "review"],
            check=False, cwd=root, env=offline, text=True, capture_output=True, timeout=900,
        )
        assert result.returncode and not result.stdout, result.stderr[-2000:]
        # Links' deployer compiles C, so that is where such a build stops.
        # Either way the refusal names the flag and where cargo reads it.
        assert "`--cfg spelter_function` may not reach the compiler" in result.stderr, result.stderr[-2000:]
    finally:
        shutil.rmtree(config.parent)
    assert not (root / "unused").exists()
    print("Planning refused an image built without the runtime flag, and said why.", flush=True)


def exercise(root):
    env = fixture(root)
    contracts(root, env)
    handler = root / "src/gateway.rs"
    original = handler.read_text()
    log = root / "dev.log"
    http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with log.open("w") as stream:
        server = subprocess.Popen(
            ["cargo-spelter", "dev", "gateway", "--port", "0", "--stage", "reload"],
            cwd=root, env=env, start_new_session=True, stdout=stream, stderr=stream,
        )
        try:
            def wait(check, timeout=180):
                deadline = time.monotonic() + timeout
                while server.poll() is None and time.monotonic() < deadline:
                    if value := check():
                        return value
                    time.sleep(0.25)
                raise AssertionError(f"Links dev failed.\n{log.read_text()[-3000:]}")

            ready = r"gateway at (http://127\.0\.0\.1:[0-9]+)"
            url = wait(lambda: re.search(ready, log.read_text()), 600).group(1)

            def get(path):
                try:
                    with http.open(url + path, timeout=2) as res:
                        return res.read()
                except OSError:
                    return None

            wait(lambda: get("/ready") == b"")
            wait(lambda: "Starting gateway" in log.read_text(), 30)
            print("Dev served Links and streamed Kubernetes pod logs", flush=True)
            handler.write_text(original + '\ncompile_error!("broken-edit");\n')
            wait(lambda: "Keeping the last successful deployment" in log.read_text())
            assert "broken-edit" in log.read_text(), "lost the compiler's diagnostic"
            assert get("/ready") == b""
            edited = original.replace('.route("/ready", get(ready))',
                                      '.route("/ready", get(ready)).route("/revision", get(async || "two"))')
            edited = edited.replace("    Ok(Router::new()", '    println!("gateway revision two");\n    Ok(Router::new()')
            assert edited != original
            handler.write_text(edited)
            wait(lambda: get("/revision") == b"two")
            wait(lambda: "gateway revision two" in log.read_text(), 45)
            assert set(re.findall(ready, log.read_text())) == {url}
            assert not (root / "unused").exists()
            print("The last good rollout survived a broken edit. Its URL served the corrected code.", flush=True)
        finally:
            if server.poll() is None:
                server.send_signal(signal.SIGINT)
                try:
                    server.wait(timeout=120)
                except subprocess.TimeoutExpired:
                    os.killpg(server.pid, signal.SIGKILL)
                    server.wait()
                    raise
        assert server.returncode == 0, log.read_text()[-1000:]
        assert "Deleted nodes" in log.read_text() or "Deleting cluster" in log.read_text()


if __name__ == "__main__":
    handle_cancellation()
    with tempfile.TemporaryDirectory(prefix="spelter-links-dev-") as directory:
        exercise(Path(directory))
