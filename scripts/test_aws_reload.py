"""Compile an edit to a real Lambda through cargo spelter dev."""
import json
import os
import secrets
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
APP = ROOT / "examples/notes"


def exercise(root):
    shutil.copytree(APP / "src", root / "src")
    shutil.copyfile(ROOT / "Cargo.lock", root / "Cargo.lock")
    shutil.copyfile(ROOT / "rust-toolchain.toml", root / "rust-toolchain.toml")
    package = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]
    manifest = (APP / "Cargo.toml").read_text()
    for key in ("edition", "rust-version", "version", "license"):
        manifest = manifest.replace(f"{key}.workspace = true", f"{key} = {json.dumps(package[key])}")
    for crate in ["spelter", "spelter-aws"]:
        path = json.dumps(str(ROOT / "crates" / crate))
        manifest = manifest.replace(f"{crate}.workspace = true", f"{crate} = {{path = {path}}}")
        # A dependency that also names features, such as the testing forms.
        manifest = manifest.replace(f"{crate} = {{ workspace = true,", f"{crate} = {{ path = {path},")
    (root / "Cargo.toml").write_text("[workspace]\n" + manifest)
    env = dict(os.environ, STATE_PASSPHRASE=secrets.token_urlsafe(32), NOTES_WRITE_TOKEN="local-reload", AWS_PROFILE="unused",
               AWS_ENDPOINT_URL="invalid.invalid", SPELTER_DIR=str(root / "unused"))
    for name in ["SPELTER_DEV_BOOTSTRAP", "SPELTER_CARGO_LAUNCHER", "SPELTER_FUNCTION",
                 "CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"]:
        env.pop(name, None)
    subprocess.run(["cargo", "tree", "--offline", "--depth", "0"],
                   cwd=root, env=env, check=True, stdout=subprocess.DEVNULL)
    handler = root / "src/lib.rs"
    original = handler.read_text()
    log = root / "dev.log"
    http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with log.open("w") as stream:
        server = subprocess.Popen(
            ["cargo", "spelter", "dev", "Api", "--port", "0", "--stage", "reload"],
            cwd=root, env=env, start_new_session=True, stdout=stream, stderr=stream,
        )
        try:
            def wait(check, timeout=180):
                deadline = time.monotonic() + timeout
                while server.poll() is None and time.monotonic() < deadline:
                    if value := check():
                        return value
                    time.sleep(0.25)
                raise AssertionError(f"Notes dev failed.\n{log.read_text()[-3000:]}")

            ready = r"Api ready at (http://127\.0\.0\.1:[0-9]+) \(stage reload\)"
            url = wait(lambda: re.search(ready, log.read_text()), 900).group(1)
            note = url + "/key"
            data = b"\x00\xffpersistent note"
            req = urllib.request.Request(note, method="PUT", data=data,
                                         headers={"Authorization": "Bearer local-reload"})
            with http.open(req, timeout=10) as res:
                assert res.status == 200

            def read():
                with http.open(note, timeout=5) as res:
                    return res.read(), res.headers.get("x-revision")

            assert read() == (data, None)
            handler.write_text(original + '\ncompile_error!("broken-edit");\n')
            wait(lambda: "Keeping the previous handlers" in log.read_text())
            assert read() == (data, None)
            print("The last good Lambda served its original bytes during a broken edit.", flush=True)
            edited = original.replace('.status(status)', '.status(status).header("x-revision", "two")')
            assert edited != original
            handler.write_text(edited)
            wait(lambda: len(re.findall(ready, log.read_text())) >= 2)
            assert read() == (data, "two")
            assert set(re.findall(ready, log.read_text())) == {url}
            assert not (root / "unused").exists()
            print("Rebuilt Notes on the original URL with the same private emulator.", flush=True)
        finally:
            if server.poll() is None:
                server.send_signal(signal.SIGINT)
                try:
                    server.wait(timeout=45)
                except subprocess.TimeoutExpired:
                    os.killpg(server.pid, signal.SIGKILL)
                    server.wait()
                    raise
        assert server.returncode == 0, log.read_text()[-1000:]


if __name__ == "__main__":
    handle_cancellation()
    with tempfile.TemporaryDirectory(prefix="spelter-notes-dev-") as directory:
        exercise(Path(directory))
