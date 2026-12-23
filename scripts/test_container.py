#!/usr/bin/env python3
"""Run a container beside a Durable Object in local Wrangler, with Docker or with a Podman service of its own."""
import contextlib
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request

from local_services import handle_cancellation, run_suite

ROOT = Path(__file__).resolve().parents[1]
KEY = "local-key with 'quotes' and = signs"


def answers(env):
    return bool(shutil.which("docker")) and subprocess.run(
        ["docker", "info"], env=env, stdin=subprocess.DEVNULL, capture_output=True).returncode == 0


@contextlib.contextmanager
def engine(scratch):
    """The environment in which `docker` answers, or None."""
    env = dict(os.environ)
    if answers(env):
        yield env
        return
    if not shutil.which("podman") or not shutil.which("docker"):
        yield None
        return
    env.update(DOCKER_HOST=f"unix://{scratch}/podman.sock", DOCKER_CONFIG=f"{scratch}/docker",
               BUILDX_CONFIG=f"{scratch}/buildx")
    storage = Path(scratch) / "podman"
    podman = ["podman", "--root", str(storage / "root"), "--runroot", str(storage / "run")]
    # crun refuses the memory swappiness workerd asks for, which cgroup v2 does not have.
    # https://github.com/containers/crun/blob/main/src/libcrun/cgroup-resources.c
    podman += ["--runtime", "runc"] if shutil.which("runc") else []
    # Otherwise Podman cleans up after a container five minutes later, and makes the storage anew.
    # https://github.com/containers/common/blob/main/docs/containers.conf.5.md#engine-table
    settings = Path(scratch) / "containers.conf"
    settings.write_text("[engine]\nexit_command_delay = 0\n")
    service = subprocess.Popen([*podman, "system", "service", "--time=0", env["DOCKER_HOST"]],
                               env=dict(os.environ, CONTAINERS_CONF_OVERRIDE=str(settings)))
    try:
        deadline = time.monotonic() + 20
        while not (ready := answers(env)) and service.poll() is None and time.monotonic() < deadline:
            time.sleep(0.2)
        yield env if ready else None
    finally:
        service.terminate()
        service.wait(timeout=20)
        subprocess.run([*podman, "rm", "--all", "--force", "--time=0"], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(["podman", "unshare", "rm", "-rf", str(storage)], check=True)


def probe():
    def get(path):
        with urllib.request.urlopen(os.environ["SPELTER_URL"] + path, timeout=90) as response:
            return response.read().decode()

    for path in ["/first?a=1", "/second"]:
        said = get(path)
        if said != f"GET {path} HTTP/1.1, hello, {KEY}":
            raise SystemExit(f"The container was not given its request, variable and secret: {said}")
    ended = get("/kill")
    if "137" not in ended:
        raise SystemExit(f"The killed container did not say how it ended: {ended}")
    broken = get("/broken")
    print(broken)
    if not broken.startswith("the container of the class Echo ended before it answered on port 8080: "):
        raise SystemExit(f"A container that cannot start did not say why: {broken}")
    if not get("/again").startswith("GET /again "):
        raise SystemExit("The container did not start again.")
    page = get("/index.html")
    if page != "a page from a Dockerfile\n":
        raise SystemExit(f"The container of a Dockerfile did not answer: {page}")
    print("A container answered with its secret, said why it ended and started again.")


def main():
    if "--probe" in sys.argv:
        return probe()
    handle_cancellation()
    with tempfile.TemporaryDirectory(prefix="container-") as scratch, engine(scratch) as env:
        if env is None:
            said = "No container ran: neither Docker nor Podman with the docker command answers here"
            if os.environ.get("CI") == "true":
                raise SystemExit(said)
            print(f"{said}. Skipping the container check.")
            return
        env.update(SPELTER_DIR=str(Path(scratch) / "state"), SPELTER_STAGE="local", CONTAINER_API_KEY=KEY,
                   STATE_PASSPHRASE=secrets.token_urlsafe(32))
        env.pop("SPELTER_FUNCTION", None)
        run_suite(["cargo", "test", "--locked", "-p", "spelter-cloudflare", "--lib",
                   "remote::container_tests::an_image_of_a_real_engine_reaches_the_registry_whole",
                   "--", "--ignored", "--exact"], cwd=ROOT, env=env)
        env["CARGO_BUILD_WARNINGS"] = "deny"
        run_suite(["cargo", "run", "--quiet", "--locked", "-p", "worker-container", "--bin", "worker-container",
                   "--", "dev", "--", sys.executable, __file__, "--probe"], cwd=ROOT, env=env)


main()
