"""Exercise the actual cargo-spelter launcher in a disposable copy of Links."""
import json
import os
import re
import shutil
import signal
import subprocess
import tempfile
import time
import urllib.request
from pathlib import Path

from local_services import handle_cancellation

ROOT = Path(__file__).resolve().parents[1]
APP = ROOT / "examples/links"


def fixture(root):
    shutil.copytree(APP / "src", root / "src")
    shutil.copyfile(APP / "spelter.rs", root / "spelter.rs")
    shutil.copyfile(ROOT / "Cargo.lock", root / "Cargo.lock")
    manifest = (APP / "Cargo.toml").read_text()
    for key, value in (("edition", "2024"), ("rust-version", "1.94.1"), ("version", "0.1.0")):
        manifest = manifest.replace(f"{key}.workspace = true", f'{key} = "{value}"')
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
    """Build contract mismatches without a Kubernetes client or a registry."""
    offline = dict(env)
    offline.pop("SPELTER_KUBE_REPOSITORY", None)

    def rejected(source, old, new, diagnostic):
        path = root / "src" / source
        original = path.read_text()
        assert original.count(old) == 1
        path.write_text(original.replace(old, new))
        try:
            result = subprocess.run(
                ["cargo-spelter", "document", "--closed", "--stage", "review"],
                check=False, cwd=root, env=offline, text=True, capture_output=True, timeout=600,
            )
            assert result.returncode and not result.stdout and diagnostic in result.stderr, result.stderr[-2000:]
        finally:
            path.write_text(original)

    rejected("main.rs", "Migration, Cleanup)", "Migration)",
             "process cleanup is missing from the built binary")
    rejected("main.rs", "Migration, Cleanup)", "Migration, Cleanup, Gateway)",
             'duplicate Kubernetes process name "gateway"')
    rejected("gateway.rs", "const PORT: u16 = 8080;",
             'const PORT: u16 = if cfg!(feature = "deploy") { 8080 } else { 8090 };',
             "process gateway declares port 8080 but the binary uses 8090")
    rejected("gateway.rs", "pub struct Gateway {",
             'pub struct Gateway { #[cfg(not(feature = "deploy"))] unexpected: Service<Redirect>,',
             "process gateway has a different binding declaration")
    # The field is spelled ClickSender in both builds. A direct field
    # inventory cannot see which Redis client it aliases in the runtime.
    rejected("storage.rs", "pub type ClickSender = Connected<Redis<EventService, Publisher>>;",
             '#[cfg(feature = "deploy")] pub type ClickSender = Connected<Redis<EventService, Publisher>>;\n'
             '#[cfg(not(feature = "deploy"))] pub type ClickSender = Connected<Redis<EventService, Consumer>>;',
             "different binding declaration in the binary at redirect.events.password")
    # Keep even the leaf type unchanged and alter only its requested key.
    rejected("storage.rs", 'generated_key!(pub Publisher, "events-publisher", "publish");',
             '#[cfg(feature = "deploy")] generated_key!(pub Publisher, "events-publisher", "publish");\n'
             '#[cfg(not(feature = "deploy"))] generated_key!(pub Publisher, "events-publisher", "other");',
             "different binding declaration in the binary at redirect.events.password")
    assert not (root / "unused").exists()
    print("Planning rejected missing and duplicate processes, changed ports, fields, aliases and keys.", flush=True)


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
            edited = original.replace('.route(crate::READY, get(ready))',
                                      '.route(crate::READY, get(ready)).route("/revision", get(async || "two"))')
            edited = edited.replace("let router = Router::new()", 'println!("gateway revision two"); let router = Router::new()')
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
